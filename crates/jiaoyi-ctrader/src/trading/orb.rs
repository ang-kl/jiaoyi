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
    for &(id, min) in contracts {
        if min <= 0 {
            continue;
        }
        if let Ok(estimate) = session.expected_margin(id, vec![min]).await {
            estimates.insert(id, estimate);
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

/// Cumulative offsets from actor admission. The scope follows only this
/// order's future, including its nested broker calls.
pub fn stage(name: &'static str) {
    let _ = STAGES.try_with(|(start, times)| {
        times
            .borrow_mut()
            .insert(name, start.elapsed().as_millis() as u64);
    });
}

pub async fn timed<T, E>(
    account: i64,
    symbol: &str,
    remaining: Duration,
    work: impl std::future::Future<Output = Result<Result<T, String>, E>>,
) -> Result<Result<T, String>, E> {
    STAGES
        .scope((Instant::now(), Default::default()), async {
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
