//! The opening-range model shares S3's account-wide execution and ownership
//! ledger. Its key and policy fingerprint keep its fills out of pullback samples.
mod feed;
use super::*;
pub(super) use feed::{feed_symbols, run_feed, Detector, Evidence, FeedEvent, FeedSymbols};
use jiaoyi_core::opening_range::{self as orb, OpeningRange, Quote, RangeLength, Setup};

pub(super) const SYMBOLS: [&str; 8] = [
    "AUS200", "BTCUSD", "ETHUSD", "JPN225", "NAS100", "USDJPY", "XAGUSD", "XAUUSD",
];

#[derive(Default, Debug)]
pub(super) struct Activity {
    setups: u64,
    admission_refusals: u64,
    submissions: u64,
    broker_responses: u64,
    filled_or_partly_filled: u64,
    rejected: u64,
}

pub(crate) fn is_breakout(open_key: Option<&str>) -> bool {
    open_key.is_some_and(|k| k.starts_with("s3:orb1:"))
}

/// The detector and read-only assessment share the same cash session identity.
pub(crate) fn cash_session(name: &str, at: DateTime<Utc>) -> Option<Session> {
    fast_observations::cash_window(name, at)
        .map(|(_, s)| s)
        .or_else(|| orb::window(name, at, RangeLength::Five))
}

pub(crate) fn orb_entry_key(account: i64, id: i64, open: DateTime<Utc>) -> String {
    format!("s3:orb1:{account}:{id}:{}", open.timestamp())
}

pub(super) fn profile_hash(open_key: Option<&str>, fallback: &str) -> String {
    if is_breakout(open_key) {
        format!("{:x}", Sha256::digest(orb::POLICY.as_bytes()))
    } else {
        fallback.to_owned()
    }
}

pub(super) async fn next_event(
    receiver: &mut Option<tokio::sync::mpsc::Receiver<FeedEvent>>,
) -> anyhow::Result<FeedEvent> {
    match receiver {
        Some(rx) => rx
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("ORB feed ended")),
        None => std::future::pending().await,
    }
}

impl Trader<'_, '_> {
    /// Receive the short-lived inputs collected on this account's broker connection.
    pub fn attach_orb_preparation(
        &mut self,
        snapshots: tokio::sync::watch::Receiver<Option<Arc<gate::orb::PreparedOrb>>>,
    ) {
        self.orb_prepared = Some(snapshots);
    }

    /// Cheap connection-local evidence. The durable ledger remains authoritative
    /// for acknowledgements that arrive after the normal order-wait period.
    pub(super) fn report_breakout_activity(&self, since: DateTime<Utc>) {
        let now = Utc::now();
        let mut side_age_ms = std::collections::BTreeMap::new();
        for sym in self
            .syms
            .values()
            .filter(|s| SYMBOLS.contains(&s.name.as_str()))
        {
            let time = self
                .session
                .connection()
                .quote_snapshot(self.account_id(), sym.id)
                .and_then(|q| Some(q.bid?.1.min(q.ask?.1)));
            side_age_ms.insert(&sym.name, time.map(|at| (now - at).num_milliseconds()));
        }
        tracing::info!(account=self.account_id(),%since, ?side_age_ms, counters=?self.breakout_activity,"fast breakout activity");
    }

    async fn orb_note(
        &self,
        event: &FeedEvent,
        reason: &str,
        mut detail: Value,
    ) -> anyhow::Result<()> {
        let name = event.name.as_str();
        // Preserve the exact cost cohort on the two outcomes that reached
        // pricing. A failed read is unknown, distinct from zero matching fills.
        if matches!(reason, "cost_ge_r" | "sent") {
            let session = orb::execution_session(name, event.session.open);
            let sample = self.breakout_profiles.as_ref().map(|profiles| {
                profiles
                    .get(&(name.to_string(), session))
                    .copied()
                    .unwrap_or_default()
            });
            let measured = sample.and_then(|s| s.measured_bps);
            detail["slippage"] = json!({
                "session":session, "sample":sample, "lookback_days":90, "required_days":30,
                "entry_bps":measured.unwrap_or(mp::LIVE_SLIPPAGE_BPS_PER_SIDE),
                "exit_bps":mp::LIVE_SLIPPAGE_BPS_PER_SIDE,
                "source":match (sample, measured) {
                    (None,_)=>"fallback_read_unavailable",
                    (Some(_),None)=>"fallback_insufficient_days",
                    (_,Some(_))=>"measured_p95",
                }
            });
        }
        if reason.contains("conversion quote") || reason.contains("FX market") {
            detail["conversion_at_refusal"] = self
                .session
                .connection()
                .conversion_status(self.account_id());
        }
        if let Some(original) = &event.recross_of {
            detail["recross_of"] = json!(original);
        }
        let signal_id = event.signal_id(self.account_id());
        if let Some(id) = &signal_id {
            detail["signal_id"] = json!(id);
        }
        tracing::info!(
            account = self.account_id(),
            symbol = name,
            signal_id = signal_id.as_deref(),
            recross_of = event.recross_of.as_deref(),
            broker_outcome = detail["outcome"]["outcome"].as_str(),
            reason,
            slippage = ?detail.get("slippage"),
            pricing = ?detail.get("pricing"),
            policy = orb::POLICY,
            "opening range decision"
        );
        ts::record_decision(
            self.pool,
            self.account_id(),
            Some(name),
            "opening_range_decision",
            reason,
            &detail,
            self.d.version,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn observe_opening_range(
        &mut self,
        id: i64,
        now: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let sym = &self.syms[&id];
        let (Some(bid), Some(ask), Some(bt), Some(at), Some(limits)) =
            (sym.bid, sym.ask, sym.bid_at, sym.ask_at, sym.limits)
        else {
            return Ok(());
        };
        let q = Quote {
            bid: (bid * 100_000.).round() as i64,
            ask: (ask * 100_000.).round() as i64,
            bid_ms: bt.timestamp_millis(),
            ask_ms: at.timestamp_millis(),
        };
        let checked = if self.protect_during_reads {
            Utc::now() + self.event_offset
        } else {
            now
        };
        if let Some(event) = self.orb_detector.observe(
            id,
            &sym.name,
            limits.digits,
            q,
            checked,
            self.entry_policy
                .rolling_crypto_enabled(self.env, self.account_id()),
        ) {
            self.handle_orb_event(event).await?;
        }
        Ok(())
    }

    pub(super) async fn handle_orb_event(&mut self, event: FeedEvent) -> anyhow::Result<()> {
        let FeedEvent {
            id,
            ref name,
            session,
            signal,
            received,
            trigger_at,
            detected,
            side,
            revision: source_revision,
            recross_of: _,
        } = event;
        let (setup, quote, deadline) = match signal {
            Ok(s) => s,
            Err(reason) => {
                return self
                    .orb_note(
                        &event,
                        reason,
                        json!({"session_open":session.open,"trigger_at":trigger_at,"side":side,"stage":"detector"}),
                    )
                    .await
            }
        };
        self.breakout_activity.setups += 1;
        let Some(mut sym) = self
            .syms
            .get(&id)
            .filter(|s| &s.name == name && s.limits.is_some())
            .cloned()
        else {
            return self
                .orb_note(
                    &event,
                    "symbol_metadata_changed",
                    json!({"setup":setup,"trigger_at":trigger_at,"stage":"admission"}),
                )
                .await;
        };
        sym.bid = Some(quote.bid as f64 / 100_000.);
        sym.ask = Some(quote.ask as f64 / 100_000.);
        sym.bid_at = DateTime::from_timestamp_millis(quote.bid_ms);
        sym.ask_at = DateTime::from_timestamp_millis(quote.ask_ms);
        let now = DateTime::from_timestamp_millis(quote.at()).expect("valid quote");
        let revision = self.session.connection().entry_revision(self.account_id());
        let mut priced = None;
        let result = if tokio::time::Instant::now() >= deadline {
            tracing::info!(account=self.account_id(),symbol=%name,stage="actor_queue",quote_age_ms=(Utc::now()+self.event_offset-now).num_milliseconds(),"ORB dispatch deadline elapsed");
            Err("trigger_expired_before_admission".to_owned())
        } else if source_revision.is_some_and(|r| r != revision) {
            Err("ENTRY_ACCOUNT_CHANGED: account changed after ORB trigger".into())
        } else if self.pending.iter().any(|p| p.symbol_id == id)
            || self.own.values().any(|p| p.symbol_id == id)
        {
            Err("symbol_occupied_or_unresolved_open".to_owned())
        } else {
            gate::orb::timed(
                self.account_id(),
                name,
                detected,
                received,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                Box::pin(self.send_opening_range(
                    sym,
                    setup,
                    now,
                    deadline,
                    (revision, received.is_some()),
                    &mut priced,
                )),
            )
            .await?
        };
        match result {
            Ok(outcome) => {
                self.orb_note(
                    &event,
                    "sent",
                    json!({"setup":setup,"trigger_at":trigger_at,"outcome":outcome,"pricing":priced,
                        "entry_key":orb_entry_key(self.account_id(), id, session.open)}),
                )
                .await
            }
            Err(why) => {
                self.breakout_activity.admission_refusals += 1;
                self.orb_note(
                    &event,
                    &why,
                    json!({"setup":setup,"trigger_at":trigger_at,"stage":"admission","pricing":priced}),
                )
                .await
            }
        }
    }

    async fn send_opening_range(
        &mut self,
        sym: Sym,
        setup: Setup,
        now: DateTime<Utc>,
        deadline: tokio::time::Instant,
        (revision, reader_clock): (u64, bool),
        priced: &mut Option<Value>,
    ) -> anyhow::Result<Result<Outcome, String>> {
        let account = self.account_id();
        let id = sym.id;
        // The writer reads the account type and full broker book again. Only a
        // verified hedging account can separate manual and automated positions.
        if self.other_program_symbols.contains(&id) && self.book_is_current() {
            return Ok(Err(OTHER_OCCUPANCY.into()));
        }
        let peer_id = self.peer_id(id);
        if mp::peer(&sym.name).is_some() && peer_id.is_none() {
            return Ok(Err("peer_symbol_unresolved".into()));
        }
        if self.funding_retry_at.is_some_and(|t| now < t) {
            return Ok(Err("funding_retry_cooldown".into()));
        }
        let entry = setup.entry as f64 / 100_000.;
        let risk_distance = setup.stop_distance as f64 / 100_000.;
        let (_, spread, commission, rate) = match self.entry_cost(&sym, entry).await {
            Ok(c) => c,
            Err(why) => return Ok(Err(why)),
        };
        let cost_session = orb::execution_session(&sym.name, setup.session.open);
        let measured = self
            .breakout_profiles
            .as_ref()
            .and_then(|p| p.get(&(sym.name.clone(), cost_session)))
            .and_then(|p| p.measured_bps);
        let exit_bps = mp::LIVE_SLIPPAGE_BPS_PER_SIDE;
        let entry_bps = measured.unwrap_or(mp::LIVE_SLIPPAGE_BPS_PER_SIDE);
        let per_side = (entry_bps + exit_bps) / 2.;
        let cost = match cost_reserve(spread, commission, per_side, entry) {
            Ok(cost) => cost,
            Err(why) => return Ok(Err(why)),
        };
        // A negative ceiling means even a perfect entry cannot clear the
        // round-trip cost guard. Keep the same strict C < R comparison.
        *priced = Some(json!({"cost":cost,"risk_distance":risk_distance,
            "entry_slippage_ceiling_bps":(risk_distance-spread-commission)*10_000./entry-exit_bps,
            "entry_bps":entry_bps,"exit_bps":exit_bps}));
        if cost.total >= risk_distance {
            return Ok(Err("cost_ge_r".into()));
        }
        gate::orb::stage("cost");
        let _admission =
            match tokio::time::timeout_at(deadline, crate::admission::lock(account)).await {
                Ok(lock) => lock,
                Err(_) => {
                    gate::orb::stage("account_lock_expired");
                    return Ok(Err("trigger_expired_during_admission".into()));
                }
            };
        gate::orb::stage("account_lock");
        let rules = rules(self.pool, account, self.env).await?;
        gate::orb::stage("settings");
        if rules.paused {
            return Ok(Err("owner_pause_active".into()));
        }
        let namespace = PgLedger {
            pool: self.pool,
            settings_version: Some(rules.version),
        }
        .admission_namespace();
        let mut warm = self
            .orb_prepared
            .as_ref()
            .and_then(|rx| rx.borrow().clone())
            .filter(|s| s.usable_at_crossing(self.session, &namespace, id));
        // The exposure reader still reads durable intents before the broker book.
        // Independent equity reads can overlap it while the account lock is held.
        let exposure_read =
            crate::admission::live_s3_exposure(self.pool, self.session, LIVE_MAX_S3_POSITIONS);
        let equity_read = async {
            if let Some((trader, pnl)) = warm.as_ref().and_then(|s| s.flat_account_values()) {
                return crate::trading::equity_from_broker(trader, pnl);
            }
            if let Some(prepared) = warm.as_mut() {
                let (trader, pnl) = Arc::make_mut(prepared)
                    .mark_at_crossing(self.session, &namespace, deadline)
                    .await?;
                return crate::trading::equity_from_broker(trader, pnl);
            }
            let (trader, pnl) =
                tokio::try_join!(self.session.trader(), self.session.unrealized_pnl())
                    .map_err(|e| e.to_string())?;
            crate::trading::equity_from_broker(&trader, &pnl)
        };
        let (exposure, equity) = tokio::join!(
            async {
                let value = exposure_read.await;
                gate::orb::stage("exposure");
                value
            },
            async {
                let value = equity_read.await;
                gate::orb::stage("equity");
                value
            },
        );
        let exposure = match exposure {
            Ok(book) => book,
            Err(why) => return Ok(Err(why)),
        };
        if exposure.holds_symbol(id)
            || !exposure.unresolved.is_empty()
            || exposure.other_unresolved
            || !exposure.orders.is_empty()
        {
            return Ok(Err("symbol_occupied_or_unresolved_open".into()));
        }
        let held = match self.broker_open_risk(&exposure) {
            Ok(held) => held,
            Err(why) => return Ok(Err(why)),
        };
        let equity = match equity {
            Ok(equity) => equity,
            Err(why) => return Ok(Err(why)),
        };
        let limits = sym.limits.expect("setup requires broker digits");
        let sized = match size(
            &rules,
            equity,
            setup.stop_distance,
            rate,
            &limits,
            exposure.slots,
        ) {
            Ok(sized) => sized,
            Err(why) => return Ok(Err(why)),
        };
        let risk_pct = rules.open_risk_pct.min(if rules.live { 5.0 } else { 3.0 });
        if let Err(why) = within_budget(held, sized.risk, equity, risk_pct) {
            return Ok(Err(why));
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(Err("trigger_expired_during_admission".into()));
        }
        let key = orb_entry_key(account, id, setup.session.open);
        let side = dir_side(setup.side);
        let ledger = S3Ledger {
            inner: PgLedger {
                pool: self.pool,
                settings_version: Some(rules.version),
            },
            order: s3s::OrderRow {
                account_id: account,
                entry_key: key.clone(),
                label: LABEL.into(),
                prereg_hash: profile_hash(Some(&key), &self.hash),
                kind: "open".into(),
                symbol: sym.name.clone(),
                symbol_id: id,
                position_id: None,
                side: Some(side.as_str().into()),
                session_date: Some(setup.session.date),
                decided_at: now,
                bid: sym.bid,
                ask: sym.ask,
                volume: Some(sized.volume),
                detail: json!({"production_policy":orb::POLICY,"execution_revision":18629,"setup":setup,"decided_at":now,
                    "exit_deadline":setup.exit_at,"session_date":setup.session.date,"sizing":sized,
                    "cost":cost,"quote_to_deposit":rate,"orb_admission_prepared":warm.is_some(),
                    "trigger_bid_received_at":sym.bid_at,"trigger_ask_received_at":sym.ask_at,
                    "cost_session":cost_session,"entry_slippage_bps":entry_bps,"entry_slippage_measured":measured.is_some(),"exit_slippage_bps":exit_bps}),
            },
            recorded_at: Mutex::new(None),
        };
        let cmd = Command::Open {
            symbol_id: id,
            side,
            volume: sized.volume,
            relative_stop: setup.stop_distance,
            relative_take_profit: Some(setup.target_distance),
            limits,
            quote_to_deposit: Some(rate),
            label: LABEL.into(),
        };
        let guard = jiaoyi_ctrader::entry_guard::EntryGuard {
            connection_generation: self.session.connection().entry_generation(),
            account_revision: revision,
            account_id: account,
            symbol_id: id,
            side,
            expires: deadline,
            signal: jiaoyi_ctrader::entry_guard::Signal::OpeningRange {
                setup,
                peer_id,
                book: gate::S3BookProof::new(&exposure.positions, &exposure.orders),
                calendar: None,
                margin: None,
            },
            cost: Some(jiaoyi_ctrader::entry_guard::Cost {
                prepared_spread: spread,
                commission_round_trip: commission,
                slippage_bps_per_side: per_side,
                original_r: risk_distance,
            }),
        };
        let policy = Policy {
            edge: Ok(()),
            max_risk: sized.max_risk.min(equity * risk_pct / 100. - held),
        };
        let sent = match gate::send_entry_with_orb_inputs(
            self.session,
            self.allowlist,
            &ledger,
            &policy,
            cmd,
            &key,
            Duration::from_secs(rules.order_wait_secs),
            &guard,
            warm.as_deref(),
        )
        .await
        {
            Ok(sent) => sent,
            Err(SendError::Refused(refusal)) => {
                notify_broker_refusal(self.env, account, &sym.name, &refusal.reason);
                return Ok(Err(refusal.reason));
            }
            Err(e) => return Err(e.into()),
        };
        self.breakout_activity.submissions += 1;
        let received = sent.events.iter().any(|e| e.payload_type != 0);
        let filled = matches!(&sent.outcome, Outcome::Filled { .. }) || partly_filled(&sent);
        self.breakout_activity.broker_responses += u64::from(received);
        self.breakout_activity.filled_or_partly_filled += u64::from(filled);
        self.breakout_activity.rejected +=
            u64::from(matches!(&sent.outcome, Outcome::Rejected { .. }));
        tracing::info!(account,symbol=%sym.name,broker_response=received,filled,side=?side,"fast breakout submission");
        let deal = gate::orb::deal_execution(&sent);
        let fill_price = deal.map(|(price, _)| price);
        let timing = json!({
            "origin": if reader_clock { "quote_receipt" } else { "detection" },
            "offsets_ms": gate::orb::offsets(),
            "arrival_price": entry, "fill_price": fill_price, "broker_first_fill_unix_ms": deal.and_then(|(_, at)| at),
            "adverse_slippage_bps": crate::fills::slippage(side, fill_price, Some(entry)).map(|s| s * 10000. / entry),
            "prepared": warm.is_some(),
        });
        tracing::info!(account, symbol=%sym.name, side=side.as_str(), entry_key=%key, %timing, "ORB execution timing");
        self.record_fill(
            &ledger,
            &key,
            "open",
            &sym.name,
            None,
            side,
            Some(entry),
            sym.bid,
            sym.ask,
            sized.volume,
            &sent,
            Some(timing),
        )
        .await?;
        if matches!(&sent.outcome, Outcome::Rejected{code:Some(c),..} if c=="NOT_ENOUGH_MONEY") {
            self.funding_retry_at = Some(now + chrono::Duration::from_std(ENTRY_RETRY)?);
        }
        if matches!(sent.outcome, Outcome::Filled { .. }) || partly_filled(&sent) {
            if self.orb_symbols.is_some() {
                let fill_at = sent
                    .events
                    .iter()
                    .filter(|e| matches!(e.kind.as_str(), "ORDER_FILLED" | "ORDER_PARTIAL_FILL"))
                    .map(|e| e.received_at + self.event_offset)
                    .min()
                    .unwrap_or(now)
                    .max(now);
                self.protected_through
                    .entry(id)
                    .and_modify(|t| *t = (*t).max(fill_at))
                    .or_insert(fill_at);
            }
            self.reconcile(Utc::now()).await?;
        } else if matches!(sent.outcome, Outcome::Unconfirmed) {
            self.pending.push(Pending {
                entry_key: key,
                symbol_id: id,
                risk: sized.risk,
                at: now,
            });
        }
        Ok(Ok(sent.outcome))
    }
}

pub(super) struct Costs {
    pub(super) commission: Result<costs::CommissionBook, String>,
    pub(super) profiles: Option<ts::EntryProfiles>,
    pub(super) at: std::time::Instant,
}

pub(super) async fn read_costs(pool: &PgPool, account: i64, breakouts: bool) -> Costs {
    let commission = async {
        match jiaoyi_store::research::commission_per_unit(pool, account).await {
            Ok(samples) => costs::commission_book(&samples),
            Err(e) => Err(format!("deals unreadable: {e}")),
        }
    };
    let profiles = async {
        if breakouts {
            match tokio::time::timeout(
                Duration::from_millis(500),
                ts::breakout_entry_profiles(pool, account),
            )
            .await
            {
                Ok(Ok(profiles)) => return Some(profiles),
                _ => tracing::warn!(account, "breakout cost samples unavailable; using fallback"),
            }
        }
        Default::default()
    };
    let (commission, profiles) = tokio::join!(commission, profiles);
    Costs {
        commission,
        profiles,
        at: std::time::Instant::now(),
    }
}

/// Prepare bounded exact margin reads. Every trigger independently repeats
/// sizing, slot, account-book, margin and time checks before an order can pass.
pub async fn prepare_breakout_margin(
    session: &AccountSession<'_>,
    ledger: &PgLedger<'_>,
    rules: &Rules,
    candidates: &[(i64, i64)],
    stop_hints: &HashMap<i64, i64>,
    previous: Option<&gate::orb::PreparedOrb>,
) -> Result<gate::orb::PreparedOrb, String> {
    gate::orb::prepare_orb_with_book(
        session,
        ledger,
        candidates,
        previous,
        |prep, id, minimum| {
            let stop = *stop_hints.get(&id)?;
            // Live uses the minimum even when the contract needs a currency conversion.
            if rules.live {
                return Some(minimum);
            }
            let (trader, pnl, limits, conversion) = prep.sizing_inputs(session, id)?;
            let equity = crate::trading::equity_from_broker(trader, pnl).ok()?;
            size(rules, equity, stop, conversion, &limits, 0)
                .ok()
                .map(|s| s.volume)
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn warm_account(
    pool: &PgPool,
    session: &AccountSession<'_>,
    symbols: tokio::sync::watch::Receiver<FeedSymbols>,
    rules: &Rules,
    stops: tokio::sync::watch::Receiver<HashMap<i64, (i64, i64)>>,
    out: tokio::sync::watch::Sender<Option<Arc<gate::orb::PreparedOrb>>>,
    crypto: bool,
    offset: chrono::Duration,
) -> anyhow::Result<()> {
    use chrono::Timelike;
    let ledger = PgLedger {
        pool,
        settings_version: None,
    };
    let mut cadence = tokio::time::interval(Duration::from_secs(2));
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        cadence.tick().await;
        let now = Utc::now() + offset;
        let mut candidates: Vec<_> = symbols
            .borrow()
            .iter()
            .filter_map(|(&id, (name, _, min))| {
                let needs_inputs = if matches!(name.as_str(), "BTCUSD" | "ETHUSD") {
                    // A cold seven-position book can require three batches. Leave
                    // a second preparation cycle before the minute boundary.
                    crypto && (now.second() >= 52 || now.second() <= 1)
                } else {
                    cash_session(name, now)
                        .is_some_and(|s| now >= s.open + chrono::Duration::minutes(5))
                };
                needs_inputs.then_some((id, *min))
            })
            .collect();
        if candidates.is_empty() {
            continue;
        }
        candidates.sort_unstable();
        let hints = stops
            .borrow()
            .iter()
            .filter_map(|(&id, &(at, stop))| {
                (0..=orb::MAX_AGE_MS)
                    .contains(&(now.timestamp_millis() - at))
                    .then_some((id, stop))
            })
            .collect();
        let previous = out.borrow().clone();
        match prepare_breakout_margin(
            session,
            &ledger,
            rules,
            &candidates,
            &hints,
            previous.as_deref(),
        )
        .await
        {
            Ok(snapshot) => {
                out.send_replace(Some(Arc::new(snapshot)));
            }
            Err(_) => tracing::debug!(
                account = session.account().id(),
                candidates = candidates.len(),
                "ORB preparation unavailable, previous snapshot subject to original expiry"
            ),
        }
    }
}
