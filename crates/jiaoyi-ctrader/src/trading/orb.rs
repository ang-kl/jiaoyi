//! Short-lived inputs for an opening-range order whose side, size and stop are
//! only known at the crossing. No order is authorized by warming these reads.
use super::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tokio::time::Instant;

#[derive(Clone)]
pub struct PreparedOrb {
    account: i64,
    namespace: String,
    epoch: u64,
    generation: u64,
    pub(super) revision: u64,
    book_completed_at: Instant,
    crossing_deadline: Option<Instant>,
    pub(crate) trader: pb::ProtoOaTrader,
    pub(crate) book: pb::ProtoOaReconcileRes,
    pub(crate) pnl: pb::ProtoOaGetPositionUnrealizedPnLRes,
    pub(crate) calls: pb::ProtoOaMarginCallListRes,
    pub(crate) symbols: pb::ProtoOaSymbolsListRes,
    pub(super) contracts: pb::ProtoOaSymbolByIdRes,
    estimates: HashMap<i64, (Instant, pb::ProtoOaExpectedMarginRes)>,
}

impl PreparedOrb {
    pub fn book_expires(&self) -> Instant {
        let book = self.book_completed_at + PREPARED_ENTRY_MAX_AGE;
        self.crossing_deadline
            .map_or(book, |deadline| book.min(deadline))
    }
    pub fn current(&self, session: &AccountSession<'_>, namespace: &str) -> bool {
        self.account == session.account().id()
            && namespace == self.namespace
            && Instant::now() < self.book_expires()
            && self.generation == session.connection().entry_generation()
            && self.revision == session.connection().entry_revision(self.account)
            && self.epoch == entry_epoch(namespace, self.account, false)
    }
    /// Check the book at crossing. The writer independently caps its deadline
    /// at book expiry. Record why the actor discarded a receipt.
    pub fn usable_at_crossing(
        &self,
        session: &AccountSession<'_>,
        namespace: &str,
        id: i64,
    ) -> bool {
        let reason = if Instant::now() >= self.book_expires() {
            "receipt_expired"
        } else if self.account != session.account().id() || self.namespace != namespace {
            "receipt_identity_mismatch"
        } else if !self.current(session, namespace) {
            "revision_stale"
        } else if !self.covers(id) {
            "candidate_unwarmed"
        } else {
            // A current book can contain expired individual estimates. Report
            // both counts before lookup so the two lifetimes are observable.
            margin_diag(|d| {
                let now = Instant::now();
                d.prepared_symbols = self.estimates.len();
                d.expired_at_crossing = self
                    .estimates
                    .values()
                    .filter(|(end, _)| *end <= now)
                    .count();
            });
            return true;
        };
        margin_diag(|d| d.receipt = Some(reason));
        false
    }
    pub fn covers(&self, id: i64) -> bool {
        self.contracts.symbol.iter().any(|s| s.symbol_id == id)
    }
    /// Advisory sizing only. Use a fresh direct or inverse conversion if the
    /// contract settles in a different currency. The actor sizes again at entry.
    pub fn sizing_inputs(
        &self,
        session: &AccountSession<'_>,
        id: i64,
    ) -> Option<(
        &pb::ProtoOaTrader,
        &pb::ProtoOaGetPositionUnrealizedPnLRes,
        VolumeLimits,
        f64,
    )> {
        let mut assets = self.symbols.symbol.iter().filter(|s| s.symbol_id == id);
        let quote = assets.next()?.quote_asset_id?;
        if assets.next().is_some() {
            return None;
        }
        let deposit = self.trader.deposit_asset_id;
        let fresh_mid = |base, counter| {
            let mut pairs = self
                .symbols
                .symbol
                .iter()
                .filter(|s| s.base_asset_id == Some(base) && s.quote_asset_id == Some(counter));
            let pair = pairs.next()?;
            if pairs.next().is_some() {
                return None;
            }
            let q = session
                .connection()
                .quote_snapshot(self.account, pair.symbol_id)?;
            let (bid, bid_at) = q.bid?;
            let (ask, ask_at) = q.ask?;
            let now = Utc::now();
            let fresh =
                |at| (0..=2_000).contains(&now.signed_duration_since(at).num_milliseconds());
            (fresh(bid_at) && fresh(ask_at) && bid > 0.0 && ask >= bid && ask.is_finite())
                .then_some((bid + ask) * 0.5)
        };
        let conversion = if quote == deposit {
            1.0
        } else {
            fresh_mid(quote, deposit).or_else(|| fresh_mid(deposit, quote).map(|m| 1.0 / m))?
        };
        let mut contracts = self.contracts.symbol.iter().filter(|s| s.symbol_id == id);
        let s = contracts.next()?;
        if contracts.next().is_some() {
            return None;
        }
        Some((
            &self.trader,
            &self.pnl,
            VolumeLimits {
                min: s.min_volume?,
                max: s.max_volume,
                step: s.step_volume?,
                digits: s.digits,
            },
            conversion,
        ))
    }

    pub(crate) fn estimate(&self, id: i64) -> Option<&pb::ProtoOaExpectedMarginRes> {
        let (expires, response) = self.estimates.get(&id)?;
        (Instant::now() < *expires).then_some(response)
    }

    fn reuse_estimates(&mut self, previous: &Self, requests: &[(i64, Vec<i64>)]) {
        if self.account != previous.account
            || self.namespace != previous.namespace
            || self.generation != previous.generation
            || self.revision != previous.revision
            || self.epoch != previous.epoch
            || self.trader != previous.trader
            || self.symbols != previous.symbols
        {
            return;
        }
        for (id, volumes) in requests {
            let same_contract = self.contracts.symbol.iter().find(|s| s.symbol_id == *id)
                == previous
                    .contracts
                    .symbol
                    .iter()
                    .find(|s| s.symbol_id == *id);
            // Near the minute boundary a receipt can be valid now and
            // expire before the new book does. Refresh it without extending
            // the broker estimate's original 60-second lifetime.
            if same_contract
                && previous
                    .estimates
                    .get(id)
                    .is_some_and(|(expires, _)| *expires >= self.book_expires())
                && previous.estimate(*id).is_some_and(|r| {
                    volumes
                        .iter()
                        .all(|v| r.margin.iter().any(|m| m.volume == *v))
                })
            {
                self.estimates.insert(*id, previous.estimates[id].clone());
            }
        }
    }

    async fn prefetch(
        &mut self,
        session: &AccountSession<'_>,
        requests: &[(i64, Vec<i64>)],
        width: usize,
    ) -> Result<(), String> {
        let fetch = async |item: Option<&(i64, Vec<i64>)>| {
            let (id, volumes) = item?;
            let reply = match session.expected_margin(*id, volumes.clone()).await {
                Ok(r) => r,
                Err(_) => {
                    tracing::warn!(
                        account = session.account().id(),
                        symbol_id = *id,
                        "ORB margin prefetch unavailable"
                    );
                    return None;
                }
            };
            Some((*id, (Instant::now() + Duration::from_secs(60), reply)))
        };
        for batch in requests.chunks(width) {
            // Avoid queuing new broker reads beyond the original receipt TTL.
            if !self.current(session, &self.namespace) {
                return Err("ORB account changed or preparation expired".into());
            }
            let responses = tokio::time::timeout_at(self.book_expires(), async {
                tokio::join!(
                    fetch(batch.first()),
                    fetch(batch.get(1)),
                    fetch(batch.get(2))
                )
            })
            .await
            .map_err(|_| "ORB preparation expired")?;
            self.estimates.extend(
                [responses.0, responses.1, responses.2]
                    .into_iter()
                    .flatten(),
            );
        }
        if !self.current(session, &self.namespace) {
            return Err("ORB account changed or preparation expired".into());
        }
        Ok(())
    }

    /// Simulate a cache entry approaching its deadline without a 60s sleep.
    #[cfg(feature = "testkit")]
    pub fn age_replay_estimates(&mut self, remaining: Duration) {
        for (expiry, _) in self.estimates.values_mut() {
            *expiry = (*expiry).min(Instant::now() + remaining);
        }
    }

    #[cfg(feature = "testkit")]
    pub async fn warm_replay_book(
        &mut self,
        session: &AccountSession<'_>,
        id: i64,
        min: i64,
        size: i64,
        width: usize,
    ) -> Result<(), String> {
        if !(2..=3).contains(&width) {
            return Err("unsupported replay batch width".into());
        }
        let requests = estimate_requests(&self.book, &[(id, min, Some(size))])?;
        self.prefetch(session, &requests, width).await
    }

    /// Capture a fresh mark for this crossing under the account lock. Only
    /// the actor's private copy changes. Never share it with the next signal.
    pub async fn mark_at_crossing(
        &mut self,
        session: &AccountSession<'_>,
        namespace: &str,
        deadline: Instant,
    ) -> Result<(&pb::ProtoOaTrader, &pb::ProtoOaGetPositionUnrealizedPnLRes), String> {
        let end = deadline.min(self.book_expires()).min(
            Instant::now() + Duration::from_millis(jiaoyi_core::opening_range::MAX_AGE_MS as u64),
        );
        let (trader, pnl) = tokio::time::timeout_at(end, async {
            tokio::try_join!(session.trader(), session.unrealized_pnl())
        })
        .await
        .map_err(|_| "ORB crossing marks expired")?
        .map_err(|e| e.to_string())?;
        if !self.current(session, namespace)
            || self.trader != trader
            || self.crossing_deadline.is_some()
            || pnl.ctid_trader_account_id != self.account
        {
            return Err("ORB account changed during crossing mark".into());
        }
        self.pnl = pnl;
        self.crossing_deadline = Some(end);
        Ok((&self.trader, &self.pnl))
    }

    pub(crate) fn has_crossing_mark(&self) -> bool {
        self.crossing_deadline
            .is_some_and(|end| Instant::now() < end)
    }

    pub fn flat_account_values(
        &self,
    ) -> Option<(&pb::ProtoOaTrader, &pb::ProtoOaGetPositionUnrealizedPnLRes)> {
        (self.book.position.is_empty() && self.pnl.position_unrealized_pn_l.is_empty())
            .then_some((&self.trader, &self.pnl))
    }
}

// At most three simultaneous reads and nine symbol RPCs per account refresh.
// Price a signalled candidate and the occupied book before idle candidates.
// Unrequested or incomplete estimates use the
// normal writer RPC. Each response is keyed by symbol and exact broker volume.
const PREFETCH_WIDTH: usize = 3;
const PREFETCH_SYMBOL_BUDGET: usize = 9;

fn estimate_requests(
    book: &pb::ProtoOaReconcileRes,
    candidates: &[(i64, i64, Option<i64>)],
) -> Result<Vec<(i64, Vec<i64>)>, String> {
    let mut held = BTreeMap::<(i64, i32), i64>::new();
    let add = |book: &mut BTreeMap<(i64, i32), i64>, id, side, volume: i64| -> Result<(), String> {
        if id <= 0 || !(1..=2).contains(&side) || volume <= 0 {
            return Err("invalid volume for ORB prewarming".into());
        }
        let v = book.entry((id, side)).or_default();
        *v = v.checked_add(volume).ok_or("ORB prewarm volume overflow")?;
        Ok(())
    };
    for p in &book.position {
        add(
            &mut held,
            p.trade_data.symbol_id,
            p.trade_data.trade_side,
            p.trade_data.volume,
        )?;
    }
    let mut totals = held.clone();
    for order in pending_entry_orders(book) {
        let volume = crate::margin::pending_volume(order)?;
        if volume > 0 {
            add(
                &mut totals,
                order.trade_data.symbol_id,
                order.trade_data.trade_side,
                volume,
            )?;
        }
    }
    let mut volumes = BTreeMap::<i64, BTreeSet<i64>>::new();
    for (&(id, _), &v) in held.iter().chain(&totals) {
        volumes.entry(id).or_default().insert(v);
    }
    let occupied: BTreeSet<_> = volumes.keys().copied().collect();
    let mut predicted = BTreeSet::new();
    for &(id, min, hint) in candidates {
        if hint.is_some() {
            predicted.insert(id);
        }
        for side in [1, 2] {
            let before = totals.get(&(id, side)).copied().unwrap_or_default();
            for increment in [Some(min), hint].into_iter().flatten().filter(|v| *v > 0) {
                volumes.entry(id).or_default().insert(
                    before
                        .checked_add(increment)
                        .ok_or("ORB prewarm volume overflow")?,
                );
            }
        }
    }
    let mut requests: Vec<_> = volumes
        .into_iter()
        .map(|(id, v)| (id, v.into_iter().collect()))
        .collect();
    requests.sort_by_key(|(id, _)| (!predicted.contains(id), !occupied.contains(id), *id));

    Ok(requests)
}

async fn read_inputs<L: Ledger>(
    session: &AccountSession<'_>,
    ledger: &L,
    contracts: &[(i64, i64)],
) -> Result<PreparedOrb, String> {
    let account = session.account().id();
    let namespace = ledger.admission_namespace();
    let epoch = entry_epoch(&namespace, account, false);
    let generation = session.connection().entry_generation();
    let revision = session.connection().entry_revision(account);

    let ids = contracts.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    let (trader, book, pnl, calls, symbols, calendars) =
        tokio::time::timeout(PREPARED_ENTRY_MAX_AGE, async {
            tokio::try_join!(
                session.trader(),
                session.margin_book(),
                session.unrealized_pnl(),
                session.margin_calls(),
                session.cached_symbols_list(),
                session.symbols_by_id(&ids)
            )
        })
        .await
        .map_err(|_| "ORB book reads expired")?
        .map_err(|e| e.to_string())?;
    let prep = PreparedOrb {
        account,
        namespace,
        epoch,
        generation,
        revision,
        book_completed_at: Instant::now(),
        crossing_deadline: None,
        trader,
        book,
        pnl,
        calls,
        symbols,
        contracts: calendars,
        estimates: HashMap::new(),
    };
    if !prep.current(session, &prep.namespace) {
        return Err("ORB account changed or preparation expired".into());
    }
    Ok(prep)
}

/// Prepare minimum-volume receipts for callers without a book warming policy.
pub async fn prepare_orb<L: Ledger>(
    session: &AccountSession<'_>,
    ledger: &L,
    contracts: &[(i64, i64)],
) -> Result<PreparedOrb, String> {
    let mut prep = read_inputs(session, ledger, contracts).await?;
    let requests: Vec<_> = contracts
        .iter()
        .filter(|(_, min)| *min > 0)
        .map(|&(id, min)| (id, vec![min]))
        .collect();
    prep.prefetch(session, &requests, 2).await?;
    Ok(prep)
}

fn adjacent_sizes(grid: VolumeLimits, size: i64) -> impl Iterator<Item = i64> {
    [-2_i64, -1, 1, 2].into_iter().filter_map(move |offset| {
        let v = size.checked_add(grid.step.checked_mul(offset)?)?;
        (grid.step > 0 && v > grid.min && v % grid.step == 0 && grid.max.is_none_or(|max| v <= max))
            .then_some(v)
    })
}

pub async fn prepare_orb_with_book<L: Ledger>(
    session: &AccountSession<'_>,
    ledger: &L,
    contracts: &[(i64, i64)],
    previous: Option<&PreparedOrb>,
    hint: impl Fn(&PreparedOrb, i64, i64) -> Option<i64>,
) -> Result<PreparedOrb, String> {
    let mut prep = read_inputs(session, ledger, contracts).await?;
    // A small equity or spread move can change the rounded Demo size.
    // Ask for adjacent legal steps in the SAME per-symbol broker request.
    // The writer still selects only the exact recomputed volume.
    let mut candidates = Vec::new();
    for &(id, min) in contracts {
        let predicted = hint(&prep, id, min);
        candidates.push((id, min, predicted));
        if let Some(size) = predicted.filter(|size| *size > min) {
            if let Some((_, _, grid, _)) = prep.sizing_inputs(session, id) {
                for v in adjacent_sizes(grid, size) {
                    candidates.push((id, min, Some(v)));
                }
            }
        }
    }
    let mut requests = estimate_requests(&prep.book, &candidates)?;
    if let Some(previous) = previous {
        prep.reuse_estimates(previous, &requests);
    }
    requests.retain(|(id, _)| !prep.estimates.contains_key(id));
    requests.truncate(PREFETCH_SYMBOL_BUDGET);
    prep.prefetch(session, &requests, PREFETCH_WIDTH).await?;
    Ok(prep)
}

tokio::task_local! {
    static MARGIN: std::cell::RefCell<MarginDiag>;
    static STAGES: (Instant, std::cell::RefCell<BTreeMap<&'static str,u64>>);
}

/// Scoped to one admission. Each actual RPC batch emits its own duration so
/// arbitrarily large books need no growing buffer on the quote path.
#[derive(Default)]
pub(crate) struct MarginDiag {
    pub book_validate_ms: Option<u64>,
    pub hits: usize,
    pub misses: usize,
    prepared_symbols: usize,
    expired_at_crossing: usize,
    pub volume_mismatch: usize,
    pub occupied_symbol_unwarmed: usize,
    pub receipt_expired: usize,
    pub revision_stale: usize,
    pub other_unwarmed: usize,
    pub batches: usize,
    pub durations_ms: [u64; 16],
    receipt: Option<&'static str>,
}
pub(crate) fn margin_diag(f: impl FnOnce(&mut MarginDiag)) {
    let _ = MARGIN.try_with(|m| f(&mut m.borrow_mut()));
}
/// Record book validation even when an invalid position returns early.
pub(crate) struct BookValidationTimer(Option<Instant>);
impl BookValidationTimer {
    pub(crate) fn start() -> Self {
        Self(MARGIN.try_with(|_| Instant::now()).ok())
    }
}
impl Drop for BookValidationTimer {
    fn drop(&mut self) {
        if let Some(start) = self.0 {
            margin_diag(|d| d.book_validate_ms = Some(start.elapsed().as_millis() as u64));
        }
    }
}
pub(crate) fn margin_lookup(hit: bool, has_symbol: bool, held: bool) {
    margin_diag(|d| {
        if hit {
            d.hits += 1;
            return;
        }
        d.misses += 1;
        match d.receipt {
            Some("receipt_expired") => d.receipt_expired += 1,
            Some("revision_stale") => d.revision_stale += 1,
            Some(_) => d.other_unwarmed += 1,
            _ if has_symbol => d.volume_mismatch += 1,
            _ if held => d.occupied_symbol_unwarmed += 1,
            _ => d.other_unwarmed += 1,
        }
    });
}
fn emit_margin(account: i64, symbol: &str) {
    margin_diag(|d| {
        tracing::info!(
            account,
            symbol,
            book_validate_ms = d.book_validate_ms,
            margin_cache_hits = d.hits,
            margin_cache_misses = d.misses,
            volume_mismatch = d.volume_mismatch,
            occupied_symbol_unwarmed = d.occupied_symbol_unwarmed,
            receipt_expired = d.receipt_expired,
            revision_stale = d.revision_stale,
            other_unwarmed = d.other_unwarmed,
            receipt_state = ?d.receipt,
            prepared_symbols = d.prepared_symbols,
            estimates_expired_at_crossing = d.expired_at_crossing,
            expected_margin_rpc_batches = d.batches,
            expected_margin_rpc_symbols = d.misses,
            rpc_durations_ms = ?&d.durations_ms[..d.batches.min(d.durations_ms.len())],
            additional_batches_logged = d.batches.saturating_sub(d.durations_ms.len()),
            "ORB margin diagnostics"
        );
    });
}

/// Cumulative offsets from triggering quote receipt (or detection during replay). The scope follows only this
/// order's future, including its nested broker calls.
pub fn stage(name: &'static str) {
    let _ = STAGES.try_with(|(start, times)| {
        times
            .borrow_mut()
            .insert(name, start.elapsed().as_millis() as u64);
    });
}

// One local monotonic clock covers transport, queues and admission. Broker time
// is never subtracted from a local timestamp.
pub fn receipt(stage: &'static str, at: Instant) {
    let _ = STAGES.try_with(|(start, times)| {
        if let Some(elapsed) = at.checked_duration_since(*start) {
            times
                .borrow_mut()
                .entry(stage)
                .or_insert(elapsed.as_millis() as u64);
        }
    });
}

/// Time from the triggering spot receipt (detection in replay) to this writer check.
pub(crate) fn elapsed_ms_at(at: Instant) -> Option<u64> {
    STAGES
        .try_with(|(start, _)| at.checked_duration_since(*start))
        .ok()
        .flatten()
        .map(|elapsed| elapsed.as_millis() as u64)
}

pub fn offsets() -> Option<BTreeMap<&'static str, u64>> {
    STAGES.try_with(|(_, times)| times.borrow().clone()).ok()
}

pub async fn timed<T, E>(
    account: i64,
    symbol: &str,
    detected: Instant,
    received: Option<Instant>,
    remaining: Duration,
    work: impl std::future::Future<Output = Result<Result<T, String>, E>>,
) -> Result<Result<T, String>, E> {
    STAGES
        .scope((received.unwrap_or(detected), Default::default()), async {
            receipt("detected", detected);
            stage("actor_admission");
            let result = MARGIN
                .scope(Default::default(), async {
                    let result = work.await;
                    emit_margin(account, symbol);
                    result
                })
                .await;
            if let Ok(Err(reason)) = &result {
                if reason.contains("EXPIRED") || reason.contains("expired") {
                    STAGES.with(|(start, times)| {
                        tracing::warn!(
                            account, symbol, reason,
                            initial_remaining_ms = remaining.as_millis() as u64,
                            elapsed_ms = start.elapsed().as_millis() as u64,
                            stage_offsets_ms = ?times.borrow(),
                            "ORB admission expired"
                        );
                    });
                }
            }
            result
        })
        .await
}

/// Opening deal VWAP and first broker execution timestamp. An adopted position
/// price is never substituted for a missing deal price. Duplicate deliveries
/// of the same broker deal contribute at most once.
pub fn deal_execution(sent: &Sent) -> Option<(f64, Option<i64>)> {
    let mut deals = BTreeMap::new();
    for event in sent
        .events
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "ORDER_FILLED" | "ORDER_PARTIAL_FILL"))
    {
        let deal = pb::ProtoOaExecutionEvent::decode(event.raw.as_slice())
            .ok()?
            .deal?;
        let price = deal.execution_price.filter(|p| p.is_finite() && *p > 0.)?;
        if deal.filled_volume <= 0 || deal.close_position_detail.is_some() {
            return None;
        }
        let record = (price, deal.filled_volume, deal.execution_timestamp);
        if deals
            .insert(deal.deal_id, record)
            .is_some_and(|old| old != record)
        {
            return None;
        }
    }
    let quantity: f64 = deals.values().map(|(_, v, _)| *v as f64).sum();
    if quantity == 0. {
        return None;
    }
    let vwap = deals.values().map(|(p, v, _)| *p * *v as f64).sum::<f64>() / quantity;
    let first = deals.values().map(|(_, _, t)| *t).min().filter(|t| *t > 0);
    Some((vwap, first))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slippage_uses_distinct_broker_deals_and_requires_execution_prices() {
        let fill = |id, volume, price| {
            let raw = pb::ProtoOaExecutionEvent {
                ctid_trader_account_id: 123,
                execution_type: pb::ProtoOaExecutionType::OrderPartialFill as i32,
                deal: Some(pb::ProtoOaDeal {
                    deal_id: id,
                    filled_volume: volume,
                    execution_price: price,
                    execution_timestamp: 800 + id,
                    ..Default::default()
                }),
                ..Default::default()
            }
            .encode_to_vec();
            decode_execution(
                123,
                &ReceivedExecution {
                    received_at: Utc::now(),
                    received_instant: None,
                    client_msg_id: None,
                    payload_type: Oa::ProtoOaExecutionEvent as u32,
                    payload: raw,
                },
            )
            .unwrap()
        };
        let mut sent = Sent {
            client_msg_id: "test".into(),
            outcome: Outcome::Unconfirmed,
            events: vec![
                fill(2, 3, Some(110.)),
                fill(1, 1, Some(100.)),
                fill(2, 3, Some(110.)),
            ],
        };
        assert_eq!(deal_execution(&sent), Some((107.5, Some(801))));
        sent.events.push(fill(3, 1, None));
        assert_eq!(deal_execution(&sent), None);
    }
}

#[cfg(test)]
mod margin_diagnostic_tests {
    use super::*;

    #[test]
    fn adjacent_estimates_are_exact_legal_grid_steps_only() {
        let grid = VolumeLimits {
            min: 10,
            step: 5,
            max: Some(30),
            digits: 2,
        };
        assert_eq!(adjacent_sizes(grid, 20).collect::<Vec<_>>(), [15, 25, 30]);
        assert_eq!(adjacent_sizes(grid, 30).collect::<Vec<_>>(), [20, 25]);
        assert_eq!(adjacent_sizes(grid, 17).count(), 0);
        assert_eq!(adjacent_sizes(grid, i64::MAX).count(), 0);
    }

    #[test]
    fn warm_plan_bounds_requests_and_covers_each_gross_side_at_exact_volumes() {
        let position = |id, side, volume| pb::ProtoOaPosition {
            trade_data: pb::ProtoOaTradeData {
                symbol_id: id,
                trade_side: side,
                volume,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut book = pb::ProtoOaReconcileRes::default();
        book.position
            .extend([position(99, 1, 10), position(99, 1, 5), position(99, 2, 8)]);
        book.order.push(pb::ProtoOaOrder {
            order_type: 2,
            order_status: 1,
            executed_volume: Some(1),
            trade_data: pb::ProtoOaTradeData {
                symbol_id: 99,
                trade_side: 1,
                volume: 4,
                ..Default::default()
            },
            ..Default::default()
        });
        for id in 1..=12 {
            book.position.push(position(id, 1, 20))
        }
        let plan = estimate_requests(&book, &[(99, 2, Some(6))]).unwrap();
        assert_eq!(plan.len(), 13);
        assert_eq!(plan[0], (99, vec![8, 10, 14, 15, 18, 20, 24]));
        assert_eq!(plan[1], (1, vec![20]));
        let mut busy: Vec<_> = (200..220).map(|id| (id, 2, None)).collect();
        busy.push((400, 2, Some(8)));
        let limited = estimate_requests(&book, &busy).unwrap();
        assert_eq!(limited[0], (400, vec![2, 8]));
        assert!(limited[1..=13].iter().all(|(id, _)| *id < 200));
        book.position.push(position(99, 1, i64::MAX));
        assert!(estimate_requests(&book, &[(99, 2, None)]).is_err());
    }

    #[tokio::test]
    async fn cache_miss_reasons_are_exclusive_per_symbol_lookup() {
        MARGIN
            .scope(Default::default(), async {
                margin_lookup(true, true, false);
                margin_lookup(false, true, false);
                margin_lookup(false, false, true);
                margin_lookup(false, false, false);
                margin_diag(|d| d.receipt = Some("receipt_expired"));
                margin_lookup(false, false, true);
                margin_diag(|d| d.receipt = Some("revision_stale"));
                margin_lookup(false, false, true);
                margin_diag(|d| {
                    assert_eq!((d.hits, d.misses), (1, 5));
                    assert_eq!((d.volume_mismatch, d.occupied_symbol_unwarmed), (1, 1));
                    assert_eq!(
                        (d.receipt_expired, d.revision_stale, d.other_unwarmed),
                        (1, 1, 1)
                    );
                });
            })
            .await;
    }
}
