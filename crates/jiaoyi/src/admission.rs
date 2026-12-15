//! One admission per account, shared by every strategy loop (Codex P1 on
//! #15). Strategy 1's live minimum rule is account-wide. Strategy 3 has its
//! own two-slot limit (No. 18541).
//!
//! Live broker-minimum entries read the broker and ledger under the account's
//! lock. The lock is held through the send so another loop sees the entry as
//! a position or an unresolved intent.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use jiaoyi_ctrader::messages::{ProtoOaOrder, ProtoOaPosition, ProtoOaReconcileRes};
use jiaoyi_ctrader::trading::PROGRAM_LABELS;
use jiaoyi_ctrader::AccountSession;
use jiaoyi_store::sqlx::PgPool;
use jiaoyi_store::trading as ts;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

type Locks = Mutex<HashMap<i64, Arc<AsyncMutex<()>>>>;

static LOCKS: OnceLock<Locks> = OnceLock::new();

/// The account's admission lock, held from the admission check through the
/// send.
pub async fn lock(account_id: i64) -> OwnedMutexGuard<()> {
    let m = {
        let mut g = LOCKS.get_or_init(Default::default).lock().unwrap();
        g.entry(account_id).or_default().clone()
    };
    m.lock_owned().await
}

/// The entry keys of this program's strategies' opens.
pub fn program_intent(entry_key: &str) -> bool {
    entry_key.starts_with("s1:") || entry_key.starts_with("s3:")
}

/// Whether a live broker-minimum entry may go now. The positions and
/// pending orders are read fresh from the broker; the unresolved opens come
/// from the ledger. Call with the account's lock held.
pub async fn live_minimum(pool: &PgPool, session: &AccountSession<'_>) -> Result<(), String> {
    let account_id = session.account().id();
    let rec = session
        .reconcile()
        .await
        .map_err(|e| format!("the open positions are unreadable ({e}): no entry"))?;
    let ours = |l: &Option<String>| l.as_deref().is_some_and(|l| PROGRAM_LABELS.contains(&l));
    let positions = rec
        .position
        .iter()
        .filter(|p| ours(&p.trade_data.label))
        .count();
    let orders = rec
        .order
        .iter()
        .filter(|o| ours(&o.trade_data.label))
        .count();
    let unresolved = ts::open_intents_unresolved(pool, account_id)
        .await
        .map_err(|e| format!("the unresolved opens are unreadable ({e}): no entry"))?
        .into_iter()
        .filter(|u| program_intent(&u.entry_key))
        .count();
    if positions + orders + unresolved > 0 {
        return Err(format!(
            "one minimum trade at a time, account-wide: {positions} position(s), {orders} pending order(s) and {unresolved} unresolved open(s) of this program on the account"
        ));
    }
    Ok(())
}

/// The broker positions and durable reservations used for S3 admission.
#[derive(Debug)]
pub struct S3Exposure {
    pub slots: usize,
    pub positions: Vec<ProtoOaPosition>,
    pub orders: Vec<ProtoOaOrder>,
    pub other_unresolved: bool,
    pub unresolved: Vec<ts::UnresolvedIntent>,
}

impl S3Exposure {
    pub fn holds_symbol(&self, id: i64) -> bool {
        self.positions.iter().any(|p| p.trade_data.symbol_id == id)
            || self.orders.iter().any(|o| o.trade_data.symbol_id == id)
            || self.unresolved.iter().any(|u| u.symbol_id == Some(id))
    }
}

pub type LiveS3Exposure = S3Exposure;

/// Read and check Live S3 exposure under the account's dispatch lock.
pub async fn live_s3_exposure(
    pool: &PgPool,
    session: &AccountSession<'_>,
    max_s3_positions: usize,
) -> Result<LiveS3Exposure, String> {
    s3_exposure(pool, session, Some(max_s3_positions)).await
}

/// Read the same account book for Demo metals risk without applying the Live slot cap.
pub(crate) async fn s3_exposure(
    pool: &PgPool,
    session: &AccountSession<'_>,
    live_slot_cap: Option<usize>,
) -> Result<S3Exposure, String> {
    // Read reservations first so a fill between reads cannot disappear from
    // both the broker sample and the unresolved ledger sample.
    let unresolved = ts::open_intents_unresolved(pool, session.account().id())
        .await
        .map_err(|e| format!("the unresolved opens are unreadable ({e}): no entry"))?;
    jiaoyi_ctrader::trading::orb::stage("unresolved_intents");
    let book = session
        .reconcile()
        .await
        .map_err(|e| format!("the open positions are unreadable ({e}): no entry"))?;
    check_s3_concurrency(book, unresolved, live_slot_cap)
}

pub(crate) fn check_s3_concurrency(
    book: ProtoOaReconcileRes,
    mut unresolved: Vec<ts::UnresolvedIntent>,
    live_slot_cap: Option<usize>,
) -> Result<S3Exposure, String> {
    let orders = jiaoyi_ctrader::trading::pending_entry_orders(&book)
        .filter(|o| o.trade_data.label.as_deref() == Some(crate::strategy3::LABEL))
        .cloned()
        .collect();
    let mut positions = book.position;
    positions.retain(|p| p.trade_data.label.as_deref() == Some(crate::strategy3::LABEL));
    let other_unresolved = unresolved.iter().any(|u| !u.entry_key.starts_with("s3:"));
    unresolved.retain(|u| u.entry_key.starts_with("s3:"));
    let open_positions: HashSet<_> = positions.iter().map(|p| p.position_id).collect();
    if open_positions.len() != positions.len() {
        return Err("duplicate Strategy 3 position ID in the broker book: no entry".into());
    }
    // The query excludes terminal intents. A partial fill and its unresolved
    // remainder occupy the same slot when the position is already open.
    let unresolved_opens = unresolved
        .iter()
        .filter(|u| u.position_id.is_none_or(|id| !open_positions.contains(&id)))
        .count();
    let active_s3 = open_positions.len() + unresolved_opens;
    if let Some(max_s3_positions) = live_slot_cap.filter(|cap| active_s3 >= *cap) {
        return Err(format!(
            "S3 slot limit: at most {max_s3_positions} Strategy 3 trades at a time, and {active_s3} Strategy 3 position(s)/unresolved open(s) are active on the account"
        ));
    }
    Ok(S3Exposure {
        slots: active_s3,
        positions,
        orders,
        other_unresolved,
        unresolved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_ctrader::messages::ProtoOaTradeData;

    #[test]
    fn live_s3_counts_only_exact_labels_and_unmatched_s3_intents() {
        let position = |id, label: Option<&str>| ProtoOaPosition {
            position_id: id,
            trade_data: ProtoOaTradeData {
                label: label.map(str::to_owned),
                ..Default::default()
            },
            ..Default::default()
        };
        let intent = |key: &str, position_id: Option<i64>| ts::UnresolvedIntent {
            entry_key: key.into(),
            client_msg_id: key.into(),
            symbol_id: None,
            volume: Some(100),
            filled: if position_id.is_some() { 50 } else { 0 },
            position_id,
            risk: Some(10.0),
            created_at: chrono::DateTime::UNIX_EPOCH,
        };
        let mut positions = vec![
            position(1, Some("jiaoyi-s1")),
            position(2, Some("")),
            position(3, None),
            position(4, Some("jiaoyi-s3-other")),
        ];
        let mut unresolved = vec![intent("s1:pending", None)];
        let max = crate::strategy3::LIVE_MAX_S3_POSITIONS;
        let check = |positions: &[_], unresolved: &[_]| {
            check_s3_concurrency(
                ProtoOaReconcileRes {
                    position: positions.to_vec(),
                    ..Default::default()
                },
                unresolved.to_vec(),
                Some(max),
            )
        };
        let exposure = check(&positions, &unresolved).unwrap();
        assert_eq!(exposure.slots, 0);
        assert!(exposure.positions.is_empty());
        assert!(exposure.unresolved.is_empty());

        positions.push(position(5, Some(crate::strategy3::LABEL)));
        unresolved.push(intent("s3:partial", Some(5)));
        let exposure = check(&positions, &unresolved).unwrap();
        assert_eq!(exposure.slots, 1);
        assert_eq!(exposure.positions[0].position_id, 5);
        assert_eq!(exposure.unresolved, vec![intent("s3:partial", Some(5))]);

        unresolved.push(intent("s3:pending", None));
        assert!(check(&positions, &unresolved)
            .unwrap_err()
            .contains("2 Strategy 3 position(s)/unresolved open(s) are active"));

        unresolved.pop();
        positions.push(position(6, Some(crate::strategy3::LABEL)));
        assert!(check(&positions, &unresolved).is_err());

        positions.truncate(4);
        assert_eq!(check(&positions, &unresolved).unwrap().slots, 1);
    }
}
