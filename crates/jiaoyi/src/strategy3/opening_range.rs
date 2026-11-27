//! The opening-range model shares S3's account-wide execution and ownership
//! ledger. Its key and policy fingerprint keep its fills out of pullback samples.
use super::*;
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

pub(super) fn is_breakout(open_key: Option<&str>) -> bool {
    open_key.is_some_and(|k| k.starts_with("s3:orb1:"))
}

pub(super) fn profile_hash(open_key: Option<&str>, fallback: &str) -> String {
    if is_breakout(open_key) {
        format!("{:x}", Sha256::digest(orb::POLICY.as_bytes()))
    } else {
        fallback.to_owned()
    }
}

impl Trader<'_, '_> {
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

    async fn orb_note(&self, name: &str, reason: &str, detail: Value) -> anyhow::Result<()> {
        tracing::info!(
            account = self.account_id(),
            symbol = name,
            reason,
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

    pub(super) async fn opening_range_feed_gap(&mut self) -> anyhow::Result<()> {
        self.rolling_breakouts.clear();
        for (id, range) in &mut self.opening_ranges {
            if !range.finished {
                range.finished = true;
                let sym = &self.syms[id];
                ts::record_decision(
                    self.pool,
                    self.session.account().id(),
                    Some(&sym.name),
                    "opening_range_decision",
                    "quote_stream_lagged",
                    &json!({"session_open":range.session.open}),
                    self.d.version,
                )
                .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn expire_opening_ranges(&mut self, now: DateTime<Utc>) -> anyhow::Result<()> {
        let mut expired = Vec::new();
        for (&id, range) in &mut self.opening_ranges {
            if !range.finished && now.timestamp_millis() >= range.expires_ms() {
                range.finished = true;
                expired.push((id, range.session.open));
            }
        }
        for (id, open) in expired {
            if let Some(sym) = self.syms.get(&id) {
                self.orb_note(
                    &sym.name,
                    "window_expired_without_cross",
                    json!({"session_open":open}),
                )
                .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn observe_opening_range(
        &mut self,
        id: i64,
        now: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let sym = &self.syms[&id];

        let (Some(bid), Some(ask), Some(bid_at), Some(ask_at), Some(limits)) =
            (sym.bid, sym.ask, sym.bid_at, sym.ask_at, sym.limits)
        else {
            return Ok(());
        };
        if !bid.is_finite() || !ask.is_finite() {
            return Ok(());
        }
        let quote = Quote {
            bid: (bid * 100_000.).round() as i64,
            ask: (ask * 100_000.).round() as i64,
            bid_ms: bid_at.timestamp_millis(),
            ask_ms: ask_at.timestamp_millis(),
        };
        let checked = if self.protect_during_reads {
            Utc::now() + self.event_offset
        } else {
            now
        };
        let (session, expires, result) = if matches!(sym.name.as_str(), "BTCUSD" | "ETHUSD") {
            if !self.entry_policy.rolling_crypto_breakouts
                || !quote.valid(checked.timestamp_millis())
            {
                return Ok(());
            }
            let Some((side, low, high)) =
                self.rolling_breakouts.entry(id).or_default().observe(quote)
            else {
                return Ok(());
            };
            let open = DateTime::from_timestamp(quote.at().div_euclid(60_000) * 60, 0)
                .expect("valid quote timestamp");
            let session = sessions::Session {
                date: open.date_naive(),
                open,
                close: open + chrono::Duration::hours(1),
                lunch: None,
            };
            (
                session,
                quote.at() + orb::MAX_AGE_MS,
                orb::breakout_setup(side, low, high, quote, limits.digits, session),
            )
        } else {
            let Some(session) = fast_observations::cash_window(&sym.name, now)
                .map(|(_, s)| s)
                .or_else(|| orb::window(&sym.name, now, RangeLength::Five))
            else {
                return Ok(());
            };
            let range = self
                .opening_ranges
                .entry(id)
                .or_insert_with(|| OpeningRange::new(session, RangeLength::Five));
            if session.open < range.session.open {
                return Ok(());
            }
            if session.open > range.session.open {
                *range = OpeningRange::new(session, RangeLength::Five);
            }
            let Some(result) = range.observe(checked.timestamp_millis(), quote, limits.digits)
            else {
                return Ok(());
            };
            (session, range.expires_ms(), result)
        };
        let name = sym.name.clone();
        match result {
            Err(why) => {
                self.orb_note(&name, why, json!({"session_open":session.open}))
                    .await
            }
            Ok(setup) => {
                self.breakout_activity.setups += 1;
                let remaining_ms = (orb::MAX_AGE_MS
                    - (checked.timestamp_millis() - quote.ask_ms.min(quote.bid_ms)))
                .min(expires - checked.timestamp_millis())
                .max(0);
                let deadline =
                    tokio::time::Instant::now() + Duration::from_millis(remaining_ms as u64);
                let revision = self.session.connection().entry_revision(self.account_id());
                // The broker-admission and recovery future is large and is only
                // needed on a crossing. Keep it off the quote loop's stack.
                match Box::pin(self.send_opening_range(id, setup, now, deadline, revision)).await? {
                    Ok(outcome) => {
                        self.orb_note(&name, "sent", json!({"setup":setup,"outcome":outcome}))
                            .await
                    }
                    Err(why) => {
                        self.breakout_activity.admission_refusals += 1;
                        self.orb_note(&name, &why, json!({"setup":setup})).await
                    }
                }
            }
        }
    }

    async fn send_opening_range(
        &mut self,
        id: i64,
        setup: Setup,
        now: DateTime<Utc>,
        deadline: tokio::time::Instant,
        revision: u64,
    ) -> anyhow::Result<Result<Outcome, String>> {
        let account = self.account_id();
        let sym = self.syms[&id].clone();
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
            .breakout_entry_bps
            .get(&(sym.name.clone(), cost_session))
            .copied();
        let exit_bps = mp::LIVE_SLIPPAGE_BPS_PER_SIDE;
        let entry_bps = measured.unwrap_or(mp::LIVE_SLIPPAGE_BPS_PER_SIDE);
        let per_side = (entry_bps + exit_bps) / 2.;
        let cost = match cost_reserve(spread, commission, per_side, entry) {
            Ok(cost) => cost,
            Err(why) => return Ok(Err(why)),
        };
        if cost.total >= risk_distance {
            return Ok(Err("cost_ge_r".into()));
        }
        let _admission = crate::admission::lock(account).await;
        let rules = rules(self.pool, account, self.env).await?;
        if rules.paused {
            return Ok(Err("owner_pause_active".into()));
        }
        let exposure = match crate::admission::live_s3_exposure(
            self.pool,
            self.session,
            LIVE_MAX_S3_POSITIONS,
        )
        .await
        {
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
        let equity = match fresh_equity(self.session).await {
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
        let key = format!("s3:orb1:{account}:{id}:{}", setup.session.open.timestamp());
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
                detail: json!({"production_policy":orb::POLICY,"execution_revision":18622,"setup":setup,"decided_at":now,
                    "exit_deadline":setup.exit_at,"session_date":setup.session.date,"sizing":sized,
                    "cost":cost,"quote_to_deposit":rate,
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
        let sent = match gate::send_entry(
            self.session,
            self.allowlist,
            &ledger,
            &policy,
            cmd,
            &key,
            Duration::from_secs(rules.order_wait_secs),
            &guard,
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
        )
        .await?;
        if matches!(&sent.outcome, Outcome::Rejected{code:Some(c),..} if c=="NOT_ENOUGH_MONEY") {
            self.funding_retry_at = Some(now + chrono::Duration::from_std(ENTRY_RETRY)?);
        }
        if matches!(sent.outcome, Outcome::Filled { .. }) || partly_filled(&sent) {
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
