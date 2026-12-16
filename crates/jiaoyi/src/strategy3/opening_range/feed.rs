mod markouts;
mod recross;
use super::*;
use tokio::{
    sync::{broadcast, mpsc, watch},
    time::Instant,
};

pub(in crate::strategy3) type FeedSymbols = HashMap<i64, (String, i32, i64)>;

pub(in crate::strategy3) fn feed_symbols(syms: &HashMap<i64, Sym>) -> FeedSymbols {
    syms.values()
        .filter(|s| SYMBOLS.contains(&s.name.as_str()))
        .filter_map(|s| Some((s.id, (s.name.clone(), s.limits?.digits, s.limits?.min))))
        .collect()
}

pub(in crate::strategy3) struct FeedEvent {
    pub(super) id: i64,
    pub(super) name: String,
    pub(super) session: Session,
    pub(super) received: Option<Instant>,
    pub(super) trigger_at: Option<DateTime<Utc>>,
    pub(super) detected: Instant,
    pub(super) side: Option<Dir>,
    pub(super) revision: Option<u64>,
    pub(super) recross_of: Option<String>,
    pub(super) signal: Result<(Setup, Quote, Instant), &'static str>,
}

impl FeedEvent {
    // Only directional crossings have a signal. The session key alone could
    // conflate a refusal with a subsequent crossing after a reconnect.
    pub(super) fn signal_id(&self, account: i64) -> Option<String> {
        let ms = self.trigger_at?.timestamp_millis();
        Some(format!(
            "orb:{account}:{}:{}:{ms}",
            self.id,
            self.session.open.timestamp()
        ))
    }
}

/// Bounded diagnostics have their own writer. A full diagnostics channel must
/// never hold up a quote or an admission.
pub(in crate::strategy3) struct Evidence {
    at: DateTime<Utc>,
    symbol: Option<String>,
    kind: &'static str,
    detail: Value,
}

impl Evidence {
    fn publish(self, tx: &mpsc::Sender<Self>, account: i64) {
        if let Err(err) = tx.try_send(self) {
            let sample = err.into_inner();
            tracing::warn!(
                account,
                kind = sample.kind,
                symbol = sample.symbol.as_deref(),
                signal_id = sample.detail["signal_id"].as_str(),
                horizon_s = sample.detail["horizon_s"].as_i64(),
                "opening range evidence channel unavailable"
            );
        }
    }

    pub(in crate::strategy3) async fn persist(
        pool: &PgPool,
        account: i64,
        mut rx: mpsc::Receiver<Self>,
    ) {
        while let Some(sample) = rx.recv().await {
            if let Some(symbol) = &sample.symbol {
                tracing::info!(account, symbol, kind=sample.kind, detail=%sample.detail,
                    "opening range quote evidence");
            }
            // Use observation time so a delayed insert cannot move a crossing to the next SGT day.
            let reason = sample.detail["status"].as_str().unwrap_or("observed");
            if let Err(error) = sqlx::query("INSERT INTO trading_decisions (account_id,symbol,kind,reason,at,detail) VALUES ($1,$2,$3,$4,$5,$6)")
                .bind(account).bind(sample.symbol).bind(sample.kind).bind(reason).bind(sample.at).bind(&sample.detail)
                .execute(pool).await {
                tracing::warn!(account, kind=sample.kind, signal_id=sample.detail["signal_id"].as_str(),
                    horizon_s=sample.detail["horizon_s"].as_i64(), %error, "opening range evidence write failed");
            }
        }
    }
}

#[derive(Default)]
pub(in crate::strategy3) struct Detector {
    cash: HashMap<i64, OpeningRange>,
    rolling: HashMap<i64, fast_observations::Rolling>,
}

impl Detector {
    fn readiness(
        &self,
        now: DateTime<Utc>,
        symbols: &FeedSymbols,
        quotes: &HashMap<i64, Quote>,
        crypto: bool,
    ) -> Value {
        let mut markets = serde_json::Map::new();
        for (id, (name, _, _)) in symbols {
            let quote = quotes.get(id);
            let now_ms = now.timestamp_millis();
            let mut sample = json!({"fresh": quote.is_some_and(|q| q.valid(now_ms)),
                "bid_age_ms": quote.filter(|q| q.bid>0).map(|q| now_ms-q.bid_ms),
                "ask_age_ms": quote.filter(|q| q.ask>0).map(|q| now_ms-q.ask_ms)});
            if matches!(name.as_str(), "BTCUSD" | "ETHUSD") {
                let (bars, last, next) = self
                    .rolling
                    .get(id)
                    .map(|r| r.progress())
                    .unwrap_or_default();
                sample["state"] = json!(if !crypto {
                    "disabled"
                } else if bars < 62 {
                    "warming"
                } else if now_ms / 60_000 < next {
                    "cooldown"
                } else {
                    "awaiting_minute_boundary"
                });
                sample["observed_minute_bars"] = json!(bars);
                sample["last_valid_evaluation_ms"] = json!(last);
            } else {
                let window = cash_session(name, now);
                let r = self
                    .cash
                    .get(id)
                    .filter(|r| window.is_some_and(|s| s.open == r.session.open));
                sample["session_open"] = json!(window.map(|s| s.open));
                sample["state"] = json!(match (window, r) {
                    (None, _) => "outside_session",
                    (_, Some(r)) => r.observed_stage(),
                    _ => "awaiting_quote",
                });
                sample["last_valid_evaluation_ms"] = json!(r.and_then(|r| r.last_observed_ms()));
            }
            markets.insert(name.clone(), sample);
        }
        json!({"sampled_at":now,"symbols":markets})
    }

    pub(super) fn observe(
        &mut self,
        id: i64,
        name: &str,
        digits: i32,
        q: Quote,
        checked: DateTime<Utc>,
        crypto_enabled: bool,
    ) -> Option<FeedEvent> {
        let now = checked.timestamp_millis();
        let at = DateTime::from_timestamp_millis(q.at())?;
        let (session, end, side, result) = if matches!(name, "BTCUSD" | "ETHUSD") {
            if !crypto_enabled || !q.valid(now) {
                return None;
            }
            let (side, low, high) = self.rolling.entry(id).or_default().observe(q)?;
            let open = DateTime::from_timestamp(q.at().div_euclid(60_000) * 60, 0)?;
            let session = Session {
                date: open.date_naive(),
                open,
                close: open + chrono::Duration::hours(1),
                lunch: None,
            };
            (
                session,
                q.at() + orb::MAX_AGE_MS,
                Some(side),
                orb::breakout_setup(side, low, high, q, digits, session),
            )
        } else {
            let session = cash_session(name, at)?;
            let r = self
                .cash
                .entry(id)
                .or_insert_with(|| OpeningRange::new(session, RangeLength::Five));
            if session.open < r.session.open {
                return None;
            }
            if session.open > r.session.open {
                *r = OpeningRange::new(session, RangeLength::Five)
            }
            let result = r.observe(now, q, digits)?;
            (session, r.expires_ms(), r.crossed_side(), result)
        };
        let age_limit = q.bid_ms.min(q.ask_ms) + orb::MAX_AGE_MS;
        let remaining = (end.min(age_limit) - now).max(0) as u64;
        Some(FeedEvent {
            id,
            name: name.to_owned(),
            session,
            received: None,
            trigger_at: side.map(|_| at),
            detected: Instant::now(),
            side,
            revision: None,
            recross_of: None,
            signal: result.map(|s| (s, q, Instant::now() + Duration::from_millis(remaining))),
        })
    }

    /// Advisory stop in broker price units. In a cash range use a one-tick
    /// crossing and the observed spread. Rolling markets can already be past
    /// the edge during the last seconds of the evaluating minute.
    pub(super) fn preview_stop(
        &self,
        id: i64,
        name: &str,
        digits: i32,
        q: Quote,
        now: DateTime<Utc>,
    ) -> Option<i64> {
        if !q.valid(now.timestamp_millis()) || !(0..=5).contains(&digits) {
            return None;
        }
        let (side, low, high, obs, session) = if matches!(name, "BTCUSD" | "ETHUSD") {
            let minute = q.at().div_euclid(60_000);
            let rolling = self.rolling.get(&id)?;
            let (low, high) = rolling.sizing_range(minute + 1)?;
            let (side, obs) = match rolling.preview(minute + 1) {
                Some((Dir::Buy, _, _)) if q.bid > high => (Dir::Buy, q),
                Some((Dir::Sell, _, _)) if q.ask < low => (Dir::Sell, q),
                _ => {
                    // The buy and sell edge have symmetric stop distances.
                    // This hypothetical quote stays inside this sizing function.
                    let tick = 10_i64.pow((5 - digits) as u32);
                    let bid = high.checked_div(tick)?.checked_add(1)?.checked_mul(tick)?;
                    let ask = bid.checked_add(q.ask - q.bid)?;
                    (Dir::Buy, Quote { bid, ask, ..q })
                }
            };
            let open = DateTime::from_timestamp((minute + 1) * 60, 0)?;
            (
                side,
                low,
                high,
                obs,
                Session {
                    date: open.date_naive(),
                    open,
                    close: open + chrono::Duration::hours(1),
                    lunch: None,
                },
            )
        } else {
            let range = self.cash.get(&id)?;
            let (low, high) = range.observed_bounds()?;
            let bid = high.checked_add(10_i64.pow((5 - digits) as u32))?;
            let ask = bid.checked_add(q.ask - q.bid)?;
            (Dir::Buy, low, high, Quote { bid, ask, ..q }, range.session)
        };
        orb::breakout_setup(side, low, high, obs, digits, session)
            .ok()
            .map(|s| s.stop_distance)
    }

    fn finish(&mut self, symbols: &FeedSymbols, now: i64, gap: bool) -> Vec<FeedEvent> {
        if gap {
            self.rolling.clear()
        }
        let mut events = Vec::new();
        for (&id, range) in &mut self.cash {
            if !range.finished && (gap || now >= range.expires_ms()) {
                range.finished = true;
                if let Some((name, _, _)) = symbols.get(&id) {
                    events.push(FeedEvent {
                        id,
                        name: name.clone(),
                        session: range.session,
                        received: None,
                        trigger_at: None,
                        detected: Instant::now(),
                        side: None,
                        revision: None,
                        recross_of: None,
                        signal: Err(if gap {
                            "quote_stream_lagged"
                        } else {
                            "window_expired_without_cross"
                        }),
                    });
                }
            }
        }
        events
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::strategy3) async fn run_feed(
    revision: impl Fn() -> u64,
    mut spots: broadcast::Receiver<jiaoyi_ctrader::ReceivedSpot>,
    account: i64,
    symbols: watch::Receiver<FeedSymbols>,
    stops: watch::Sender<HashMap<i64, (i64, i64)>>,
    events: mpsc::Sender<FeedEvent>,
    evidence: mpsc::Sender<Evidence>,
    crypto: bool,
    cash_recross: bool,
    offset: chrono::Duration,
    wall_now: impl Fn() -> DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut detector = Detector::default();
    let mut pending = HashMap::<i64, recross::Candidate>::new();
    let mut quotes = HashMap::<i64, Quote>::new();
    let mut markouts = markouts::Markouts::new(account, &evidence);
    let mut expiry = tokio::time::interval(Duration::from_secs(1));
    expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sample = tokio::time::interval_at(
        Instant::now() + Duration::from_secs(15),
        Duration::from_secs(300),
    );
    sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let item = tokio::select! { q=spots.recv()=>Some(q), _=expiry.tick()=>None,
            _=sample.tick()=>{
                let at = wall_now()+offset;
                Evidence {at,symbol:None,kind:"opening_range_readiness",
                    detail:detector.readiness(at, &symbols.borrow(), &quotes, crypto)}.publish(&evidence, account);
                continue;
            }
        };
        let checked = Instant::now();
        let now = wall_now() + offset;
        let decisions = match item {
            Some(Ok(receipt)) => {
                let ev = receipt.event;
                if ev.ctid_trader_account_id != account || (ev.bid.is_none() && ev.ask.is_none()) {
                    continue;
                }
                let symbols = symbols.borrow();
                let Some(metadata @ (name, digits, _)) = symbols.get(&ev.symbol_id) else {
                    pending.remove(&ev.symbol_id);
                    continue;
                };
                let ms = (receipt.received_at + offset).timestamp_millis();
                let q = quotes.entry(ev.symbol_id).or_insert(Quote {
                    bid: 0,
                    ask: 0,
                    bid_ms: 0,
                    ask_ms: 0,
                });
                if ms < q.at() {
                    pending.remove(&ev.symbol_id);
                    continue;
                }
                if let Some(b) = ev.bid {
                    q.bid = i64::try_from(b).unwrap_or(0);
                    q.bid_ms = ms;
                }
                if let Some(a) = ev.ask {
                    q.ask = i64::try_from(a).unwrap_or(0);
                    q.ask_ms = ms;
                }
                markouts.observe(ev.symbol_id, name, *digits, *q, now);
                // Only the original detector can establish a pre-admission spread veto.
                // Markouts observe that first crossing and never supply order data.
                let bounds = detector
                    .cash
                    .get(&ev.symbol_id)
                    .and_then(OpeningRange::observed_bounds);
                let id = ev.symbol_id;
                let event = if let Some(mut first) =
                    detector.observe(id, name, *digits, *q, now, crypto)
                {
                    first.received = Some(receipt.received_instant);
                    first.revision = Some(revision());
                    markouts.start(&first, *q, *digits, bounds);
                    pending.remove(&id);
                    if cash_recross {
                        if let Some(c) =
                            recross::Candidate::after_veto(account, &first, metadata, bounds, *q)
                        {
                            pending.insert(id, c);
                        }
                    }
                    first
                } else if let Some(candidate) = pending.get_mut(&id) {
                    let Some(outcome) = candidate.observe(metadata, *q, now, checked, revision())
                    else {
                        continue;
                    };
                    // Consume before queueing. Even a refusal in admission or at
                    // the writer cannot rearm this session.
                    pending.remove(&id);
                    match outcome {
                        Ok(mut event) => {
                            event.received = Some(receipt.received_instant);
                            event
                        }
                        Err(reason) => {
                            tracing::info!(account, symbol=%name, reason, "cash ORB recross ended");
                            continue;
                        }
                    }
                } else {
                    continue;
                };
                vec![event]
            }
            Some(Err(broadcast::error::RecvError::Closed)) => anyhow::bail!("ORB spot feed closed"),
            Some(Err(broadcast::error::RecvError::Lagged(_))) => {
                markouts.advance(now, Some("quote_stream_lagged"));
                pending.clear();
                quotes.clear();
                stops.send_replace(HashMap::new());
                detector.finish(&symbols.borrow(), now.timestamp_millis(), true)
            }
            None => {
                markouts.advance(now, None);
                pending.retain(|_, c| !c.expired(now));
                // Do this on the existing one-second timer, never per quote.
                let symbols = symbols.borrow();
                let previews = symbols
                    .iter()
                    .filter_map(|(&id, (name, digits, _))| {
                        let q = *quotes.get(&id)?;
                        Some((
                            id,
                            (q.at(), detector.preview_stop(id, name, *digits, q, now)?),
                        ))
                    })
                    .collect();
                stops.send_replace(previews);
                detector.finish(&symbols, now.timestamp_millis(), false)
            }
        };
        for event in decisions {
            events
                .send(event)
                .await
                .map_err(|_| anyhow::anyhow!("ORB event receiver closed"))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_ctrader::{messages::ProtoOaSpotEvent, ReceivedSpot};
    use std::sync::atomic::{AtomicI64, Ordering};

    #[tokio::test]
    async fn markouts_follow_both_sides_of_a_detector_veto_while_actor_waits() {
        play_crossings(false).await;
    }

    #[tokio::test]
    async fn cash_recross_emits_one_new_candidate_only_for_a_detector_spread_veto() {
        play_crossings(true).await;
    }

    async fn play_crossings(enabled: bool) {
        let open: DateTime<Utc> = "2026-11-05T14:30:00Z".parse().unwrap();
        let clock = AtomicI64::new(open.timestamp_millis());
        let (spots, reader) = broadcast::channel(16);
        let (_, symbols) = watch::channel(HashMap::from([
            (1, ("XAUUSD".to_owned(), 2, 1)),
            (2, ("XAGUSD".to_owned(), 3, 1)),
        ]));
        let (sender, mut events) = mpsc::channel(if enabled { 3 } else { 2 });
        let (tx, mut evidence) = mpsc::channel(8);
        let reader = run_feed(
            || 42,
            reader,
            9,
            symbols,
            watch::channel(HashMap::new()).0,
            sender,
            tx,
            false,
            enabled,
            chrono::Duration::zero(),
            || DateTime::from_timestamp_millis(clock.load(Ordering::SeqCst)).unwrap(),
        );
        let exercise = async {
            let inject = async |ms, account, symbol, bid, ask| {
                let at = open + chrono::Duration::milliseconds(ms);
                clock.store(at.timestamp_millis(), Ordering::SeqCst);
                spots
                    .send(ReceivedSpot {
                        received_instant: Instant::now(),
                        received_at: at,
                        event: ProtoOaSpotEvent {
                            ctid_trader_account_id: account,
                            symbol_id: symbol,
                            bid,
                            ask,
                            ..Default::default()
                        },
                    })
                    .unwrap();
                while !spots.is_empty() {
                    tokio::task::yield_now().await
                }
            };
            for ms in (0..300_000).step_by(10_000).chain([299_000]) {
                let bid = if ms == 0 { 100_000_000 } else { 101_000_000 };
                for id in [1, 2] {
                    inject(ms, 9, id, Some(bid), Some(bid + 1_000)).await;
                }
            }
            inject(300_000, 9, 1, Some(101_002_000), Some(101_003_000)).await;
            inject(300_000, 9, 2, Some(99_800_000), Some(99_999_000)).await;
            // Neither the actor nor the evidence writer is polled.
            // Tightening outside is not a recross. Require an inside book,
            // then one new crossing. In observation mode the order channel stays untouched.
            inject(300_100, 9, 2, Some(99_998_000), Some(99_999_000)).await;
            inject(300_200, 9, 2, Some(100_001_000), Some(100_002_000)).await;
            inject(300_300, 9, 2, Some(99_997_000), Some(99_998_000)).await;
            // A further round trip cannot create an additional attempt.
            inject(300_400, 9, 2, Some(100_001_000), Some(100_002_000)).await;
            inject(300_500, 9, 2, Some(99_997_000), Some(99_998_000)).await;
            inject(304_999, 9, 1, Some(90_000_000), Some(91_000_000)).await;
            inject(305_000, 8, 1, Some(70_000_000), Some(71_000_000)).await;
            inject(305_000, 9, 2, Some(99_000_000), None).await; // stale ask
            inject(305_100, 9, 1, Some(102_000_000), Some(102_001_000)).await;
            inject(305_200, 9, 2, None, Some(99_100_000)).await;
            for ms in [330_000, 360_000] {
                inject(ms, 9, 1, Some(101_002_000), Some(101_003_000)).await;
                inject(ms, 9, 2, Some(99_800_000), Some(99_999_000)).await;
            }
            let buy = events.try_recv().unwrap();
            let sell = events.try_recv().unwrap();
            assert!(buy.signal.is_ok());
            assert_eq!(sell.signal.unwrap_err(), "spread_over_quarter_r");
            assert_eq!(buy.revision, Some(42));
            assert!(buy.recross_of.is_none() && sell.recross_of.is_none());
            if enabled {
                let retry = events.try_recv().unwrap();
                assert_eq!(retry.recross_of, sell.signal_id(9));
                assert_ne!(retry.signal_id(9), sell.signal_id(9));
                assert_eq!(retry.revision, Some(42));
                assert_eq!(retry.id, sell.id);
                assert_eq!(retry.session, sell.session);
                let (s, q, deadline) = retry.signal.unwrap();
                assert_eq!(s.side, Dir::Sell);
                assert_eq!(q.at(), open.timestamp_millis() + 300_300);
                assert_eq!(s.entry, 99_997_000);
                assert_eq!((s.low, s.high), (100_000_000, 101_001_000));
                assert_eq!(deadline - retry.detected, Duration::from_millis(2_000));
                assert_eq!(s.execution_price(q.bid, q.ask), Ok(q.bid));
                assert_eq!(
                    s.execution_price(q.bid - 100, q.ask),
                    Err("price_beyond_entry_bound")
                );
            }
            for event in [&buy, &sell] {
                let x = evidence.try_recv().unwrap();
                assert_eq!(x.kind, "opening_range_crossing");
                assert_eq!(x.detail["signal_id"], event.signal_id(9).unwrap());
                assert_eq!(x.detail["has_setup"], event.signal.is_ok());
            }
            for h in [5, 30, 60] {
                for event in [&buy, &sell] {
                    let row = evidence.try_recv().unwrap();
                    assert_eq!(row.kind, "opening_range_markout");
                    let d = row.detail;
                    assert_eq!(d["signal_id"], event.signal_id(9).unwrap());
                    assert_eq!(d["horizon_s"], h);
                    if event.id == 2 {
                        assert_eq!(d["shadow_recross"]["status"], "geometry_pass");
                        assert_eq!(d["shadow_recross"]["delay_ms"], 300);
                        assert_eq!(d["shadow_recross"]["entry_e5"], 99_997_000);
                    } else {
                        assert!(d["shadow_recross"].is_null());
                    }
                    if h == 5 {
                        let (entry, exit, sign) = if event.id == 1 {
                            assert_eq!(d["delay_ms"], 100);
                            (101_003_000., 102_000_000., 1.)
                        } else {
                            assert_eq!(d["quote"]["bid_age_ms"], 200);
                            (99_800_000., 99_100_000., -1.)
                        };
                        assert!(
                            (d["executable_move_bps"].as_f64().unwrap()
                                - sign * 10_000. * (exit - entry) / entry)
                                .abs()
                                < 1e-9
                        );
                        assert!(d["signed_mid_move_bps"].as_f64().unwrap() > 0.);
                    } else {
                        assert_eq!(d["signed_mid_move_bps"], 0.);
                        assert!(d["executable_move_bps"].as_f64().unwrap() < 0.);
                    }
                }
            }
            assert!(events.try_recv().is_err());
            assert!(evidence.try_recv().is_err());
        };
        tokio::select! {
            res = reader => panic!("reader exited: {res:?}"),
            res = tokio::time::timeout(Duration::from_secs(3),exercise) => res.unwrap(),
        }
    }

    #[test]
    fn readiness_distinguishes_quote_freshness_and_rolling_evaluation() {
        let now: DateTime<Utc> = "2026-11-05T14:30:00Z".parse().unwrap();
        let symbols = HashMap::from([
            (1, ("BTCUSD".to_owned(), 2, 1)),
            (2, ("NAS100".to_owned(), 2, 1)),
        ]);
        let mut detector = Detector::default();
        let mut quotes = HashMap::new();
        assert_eq!(
            detector.readiness(now, &symbols, &quotes, false)["symbols"]["BTCUSD"]["state"],
            "disabled"
        );
        for second in (0..=62 * 60).step_by(5) {
            let at = now + chrono::Duration::seconds(second);
            let q = Quote {
                bid: 100,
                ask: 101,
                bid_ms: at.timestamp_millis(),
                ask_ms: at.timestamp_millis(),
            };
            detector.observe(1, "BTCUSD", 2, q, at, true);
            quotes.insert(1, q);
        }
        let end = now + chrono::Duration::minutes(62);
        let snapshot = detector.readiness(end, &symbols, &quotes, true);
        let btc = &snapshot["symbols"]["BTCUSD"];
        assert_eq!(btc["observed_minute_bars"], 62);
        assert_eq!(btc["last_valid_evaluation_ms"], end.timestamp_millis());
        assert_eq!(btc["fresh"], true);
        assert_eq!(snapshot["symbols"]["NAS100"]["fresh"], false);
        let after_gap = end + chrono::Duration::seconds(11);
        let mut q = quotes[&1];
        q.bid_ms = after_gap.timestamp_millis();
        q.ask_ms = q.bid_ms;
        detector.observe(1, "BTCUSD", 2, q, after_gap, true);
        assert_eq!(
            detector.readiness(after_gap, &symbols, &HashMap::from([(1, q)]), true)["symbols"]
                ["BTCUSD"]["observed_minute_bars"],
            1
        );
    }

    #[test]
    fn reading_margin_hint_leaves_minute_boundary_signal_intact() {
        let open: DateTime<Utc> = "2026-11-27T00:00:00Z".parse().unwrap();
        let mut d = Detector::default();
        let quote = |sec, bid| {
            let now = open + chrono::Duration::seconds(sec);
            let ms = now.timestamp_millis();
            (
                now,
                Quote {
                    bid,
                    ask: bid + 500_000,
                    bid_ms: ms,
                    ask_ms: ms,
                },
            )
        };
        for sec in (0..62 * 60).step_by(10) {
            let bid = match sec / 60 {
                30 => 63_000,
                61 => 60_456,
                _ if sec % 20 == 0 => 60_000,
                _ => 60_450,
            };
            let (now, q) = quote(sec, bid * 100_000);
            assert!(d.observe(1, "BTCUSD", 2, q, now, true).is_none());
            assert!(d.observe(2, "BTCUSD", 2, q, now, true).is_none());
        }
        let (now, q) = quote(62 * 60 - 1, 6_045_600_000);
        assert!(d.observe(1, "BTCUSD", 2, q, now, true).is_none());
        let (_, iq) = quote(62 * 60 - 1, 6_020_000_000);
        assert!(d.observe(2, "BTCUSD", 2, iq, now, true).is_none());
        assert!(d.rolling[&2].preview(iq.at() / 60_000 + 1).is_none());
        assert!(d.preview_stop(2, "BTCUSD", 2, iq, now).is_some());
        let stop = d.preview_stop(1, "BTCUSD", 2, q, now).unwrap();
        assert_eq!(
            d.preview_stop(1, "BTCUSD", 2, q, now + chrono::Duration::seconds(3)),
            None
        );
        let (now, q) = quote(62 * 60, 6_045_600_000);
        assert!(d.observe(2, "BTCUSD", 2, q, now, true).is_none());
        let event = d.observe(1, "BTCUSD", 2, q, now, true).unwrap();
        assert_eq!(event.signal.unwrap().0.stop_distance, stop);
    }

    #[tokio::test]
    async fn independent_reader_freezes_range_while_actor_waits_and_preserves_real_gaps() {
        let open: DateTime<Utc> = "2026-11-05T14:30:00Z".parse().unwrap();
        let clock_ms = AtomicI64::new(open.timestamp_millis());
        let (spots, reader) = broadcast::channel(16);
        let (_, symbols) = watch::channel(HashMap::from([
            (1, ("XAUUSD".to_owned(), 2, 1)),
            (2, ("XAGUSD".to_owned(), 2, 1)),
            (3, ("NAS100".to_owned(), 2, 1)),
        ]));
        let (sender, mut decisions) = mpsc::channel(8);
        let (evidence, mut observations) = mpsc::channel(8);
        let reader = run_feed(
            || 7,
            reader,
            9,
            symbols,
            watch::channel(HashMap::new()).0,
            sender,
            evidence,
            false,
            false,
            chrono::Duration::zero(),
            || DateTime::from_timestamp_millis(clock_ms.load(Ordering::SeqCst)).unwrap(),
        );
        let delayed_actor = async {
            // The management actor does not poll decisions during the entire formation.
            for second in 0..=301 {
                let at = open + chrono::Duration::seconds(second);
                clock_ms.store(at.timestamp_millis(), Ordering::SeqCst);
                let bid = match second {
                    300.. => 6_046_000_000,
                    0 => 6_000_000_000,
                    _ => 6_045_000_000,
                };
                for symbol in 1..=3 {
                    if symbol == 2 && (1..=10).contains(&second) {
                        continue; // 11 s wire gap
                    }
                    let ask = if symbol == 3 && (1..=15).contains(&second) {
                        None // Only the bid refreshes; ask ages out after 2 s
                    } else {
                        Some(bid + 100_000)
                    };
                    spots
                        .send(ReceivedSpot {
                            received_instant: tokio::time::Instant::now(),
                            received_at: at,
                            event: ProtoOaSpotEvent {
                                ctid_trader_account_id: 9,
                                symbol_id: symbol,
                                bid: Some(bid),
                                ask,
                                ..Default::default()
                            },
                        })
                        .unwrap();
                }
                while !spots.is_empty() {
                    tokio::task::yield_now().await;
                }
            }
            let mut seen = HashMap::new();
            for _ in 0..3 {
                let event = decisions.recv().await.unwrap();
                assert!(seen.insert(event.id, event).is_none());
            }
            let crossing = observations.try_recv().unwrap();
            assert_eq!(crossing.kind, "opening_range_crossing");
            assert_eq!(crossing.symbol.as_deref(), Some("XAUUSD"));
            assert_eq!(crossing.detail["side"], "buy");
            let positive = seen.remove(&1).unwrap();
            assert_eq!(positive.revision, Some(7));
            assert!(positive.received.is_some_and(|t| t <= positive.detected));
            let (setup, quote, _) = positive.signal.unwrap();
            assert_eq!(setup.side, Dir::Buy);
            assert_eq!(
                quote.at(),
                (open + chrono::Duration::minutes(5)).timestamp_millis()
            );
            for id in [2, 3] {
                assert_eq!(
                    seen.remove(&id).unwrap().signal.unwrap_err(),
                    "incomplete_opening_range"
                );
            }
            assert!(decisions.try_recv().is_err());
        };
        tokio::select! {
            res = reader => panic!("reader exited: {res:?}"),
            result = tokio::time::timeout(Duration::from_secs(3), delayed_actor) => result.expect("reader stalled"),
        }
    }
}
