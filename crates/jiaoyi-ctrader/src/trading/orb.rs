//! Short-lived inputs for an opening-range order whose side, size and stop are
//! only known at the crossing. No order is authorized by warming these reads.
use super::*;
use std::collections::{BTreeMap, HashMap};
use tokio::time::Instant;

pub struct PreparedOrb {
    account: i64,
    namespace: String,
    epoch: u64,
    generation: u64,
    pub(super) revision: u64,
    started: Instant,
    pub(crate) trader: pb::ProtoOaTrader,
    pub(crate) book: pb::ProtoOaReconcileRes,
    pub(crate) pnl: pb::ProtoOaGetPositionUnrealizedPnLRes,
    pub(crate) calls: pb::ProtoOaMarginCallListRes,
    pub(crate) symbols: pb::ProtoOaSymbolsListRes,
    pub(super) contracts: pb::ProtoOaSymbolByIdRes,
    pub(crate) estimates: HashMap<i64, pb::ProtoOaExpectedMarginRes>,
}

impl PreparedOrb {
    pub fn expires(&self) -> Instant {
        self.started + PREPARED_ENTRY_MAX_AGE
    }
    pub fn current(&self, session: &AccountSession<'_>, namespace: &str) -> bool {
        self.account == session.account().id()
            && namespace == self.namespace
            && Instant::now() < self.expires()
            && self.generation == session.connection().entry_generation()
            && self.revision == session.connection().entry_revision(self.account)
            && self.epoch == entry_epoch(namespace, self.account, false)
    }
    pub fn covers(&self, id: i64) -> bool {
        self.contracts.symbol.iter().any(|s| s.symbol_id == id)
    }
    pub fn flat_account_values(
        &self,
    ) -> Option<(&pb::ProtoOaTrader, &pb::ProtoOaGetPositionUnrealizedPnLRes)> {
        (self.book.position.is_empty() && self.pnl.position_unrealized_pn_l.is_empty())
            .then_some((&self.trader, &self.pnl))
    }
}

/// Inputs are shared across candidate directions. The margin calculator only
/// uses an estimate when the broker returned every exact requested volume.
pub async fn prepare_orb<L: Ledger>(
    session: &AccountSession<'_>,
    ledger: &L,
    contracts: &[(i64, i64)],
) -> Result<PreparedOrb, String> {
    let account = session.account().id();
    let namespace = ledger.admission_namespace();
    let epoch = entry_epoch(&namespace, account, false);
    let generation = session.connection().entry_generation();
    let revision = session.connection().entry_revision(account);
    let started = Instant::now();
    let ids = contracts.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    let (trader, book, pnl, calls, symbols, calendars) = tokio::try_join!(
        session.trader(),
        session.margin_book(),
        session.unrealized_pnl(),
        session.margin_calls(),
        session.cached_symbols_list(),
        session.symbols_by_id(&ids)
    )
    .map_err(|e| e.to_string())?;
    let mut estimates = HashMap::new();
    // Bound the prefetch fan-out. Independent instruments need no ordering;
    // one failed estimate still falls back to the exact writer-side RPC.
    let fetch = |&(id, min): &(i64, i64)| async move {
        let estimate = session.expected_margin(id, vec![min]).await.ok()?;
        Some((id, estimate))
    };
    let mut remaining = contracts.iter().filter(|(_, min)| *min > 0);
    while let Some(first) = remaining.next() {
        if started.elapsed() >= PREPARED_ENTRY_MAX_AGE {
            return Err("ORB preparation expired".into());
        }
        if let Some(second) = remaining.next() {
            let (a, b) = tokio::join!(fetch(first), fetch(second));
            estimates.extend(a);
            estimates.extend(b);
        } else {
            estimates.extend(fetch(first).await);
        }
    }
    let prep = PreparedOrb {
        account,
        namespace,
        epoch,
        generation,
        revision,
        started,
        trader,
        book,
        pnl,
        calls,
        symbols,
        contracts: calendars,
        estimates,
    };
    if !prep.current(session, &prep.namespace) {
        return Err("ORB account changed or preparation expired".into());
    }
    Ok(prep)
}

tokio::task_local! {
    static STAGES: (Instant, std::cell::RefCell<BTreeMap<&'static str,u64>>);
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
            let result = work.await;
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
