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
    pub(super) revision: Option<u64>,
    pub(super) signal: Result<(Setup, Quote, Instant), &'static str>,
}

#[derive(Default)]
pub(in crate::strategy3) struct Detector {
    cash: HashMap<i64, OpeningRange>,
    rolling: HashMap<i64, fast_observations::Rolling>,
}

impl Detector {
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
        let (session, end, result) = if matches!(name, "BTCUSD" | "ETHUSD") {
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
                orb::breakout_setup(side, low, high, q, digits, session),
            )
        } else {
            let session = fast_observations::cash_window(name, at)
                .map(|(_, s)| s)
                .or_else(|| orb::window(name, at, RangeLength::Five))?;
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
            (session, r.expires_ms(), r.observe(now, q, digits)?)
        };
        let age_limit = q.bid_ms.min(q.ask_ms) + orb::MAX_AGE_MS;
        let remaining = (end.min(age_limit) - now).max(0) as u64;
        Some(FeedEvent {
            id,
            name: name.to_owned(),
            session,
            revision: None,
            signal: result.map(|s| (s, q, Instant::now() + Duration::from_millis(remaining))),
        })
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
                        revision: None,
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
    events: mpsc::Sender<FeedEvent>,
    crypto: bool,
    offset: chrono::Duration,
    wall_now: impl Fn() -> DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut detector = Detector::default();
    let mut quotes = HashMap::<i64, Quote>::new();
    let mut expiry = tokio::time::interval(Duration::from_secs(1));
    expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let item = tokio::select! { q=spots.recv()=>Some(q), _=expiry.tick()=>None };
        let now = wall_now() + offset;
        let decisions = match item {
            Some(Ok(receipt)) => {
                let ev = receipt.event;
                if ev.ctid_trader_account_id != account || (ev.bid.is_none() && ev.ask.is_none()) {
                    continue;
                }
                let symbols = symbols.borrow();
                let Some((name, digits, _)) = symbols.get(&ev.symbol_id) else {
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
                let Some(mut event) =
                    detector.observe(ev.symbol_id, name, *digits, *q, now, crypto)
                else {
                    continue;
                };
                event.revision = Some(revision());
                vec![event]
            }
            Some(Err(broadcast::error::RecvError::Closed)) => anyhow::bail!("ORB spot feed closed"),
            Some(Err(broadcast::error::RecvError::Lagged(_))) => {
                quotes.clear();
                detector.finish(&symbols.borrow(), now.timestamp_millis(), true)
            }
            None => detector.finish(&symbols.borrow(), now.timestamp_millis(), false),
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
        let reader = run_feed(
            || 7,
            reader,
            9,
            symbols,
            sender,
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
            let positive = seen.remove(&1).unwrap();
            assert_eq!(positive.revision, Some(7));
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
