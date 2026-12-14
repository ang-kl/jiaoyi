//! Correlate demo batch opens with the broker's account book. These orders
//! remain external to the strategy ledgers and confer no management authority.
use std::collections::HashSet;

use chrono::{DateTime, TimeDelta, Utc};
use jiaoyi_ctrader::messages::{
    ProtoOaExecutionEvent, ProtoOaExecutionType, ProtoOaPosition, ProtoOaReconcileRes,
};
use jiaoyi_ctrader::trading::demo::{DemoLedger, Pending};
use jiaoyi_ctrader::trading::{pending_entry_orders, Side};
use jiaoyi_store::{sqlx, sqlx::PgPool, trading as ts};
use prost::Message;
use serde_json::Value;

use super::{reconciled_row, PgLedger};

pub(super) const ACCOUNT: i64 = 46_130_058;
const LABEL: &str = "jiaoyi-demo-batch";

struct Accepted {
    plan: Pending,
    order: i64,
    position: Option<i64>,
}

fn units(price: f64) -> Option<i64> {
    let n = (price * 100_000.).round() as i64;
    (n > 0 && n as f64 / 100_000. == price).then_some(n)
}

/// Require a correlated broker acknowledgement of this intent. Re-reading
/// the raw acceptance also recovers the future position ID sometimes present
/// only inside its embedded order.
async fn accepted(pool: &PgPool, u: &ts::UnresolvedIntent) -> anyhow::Result<Option<Accepted>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT i.side, i.stop_price, i.take_profit, i.day_budget_proof,
                e.order_id, e.raw, (e.payload_type=2126 AND e.label IS NOT DISTINCT FROM $3
                  AND e.client_msg_id IS NOT DISTINCT FROM i.client_msg_id) AS correlated
         FROM trading_intents i JOIN trading_events e
           ON e.entry_key=i.entry_key AND e.account_id=i.account_id
         WHERE i.account_id=$1 AND i.entry_key=$2 AND i.kind='open' AND e.kind='ORDER_ACCEPTED'",
    )
    .bind(ACCOUNT)
    .bind(&u.entry_key)
    .bind(LABEL)
    .fetch_all(pool)
    .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let proof: Option<Value> = row.get("day_budget_proof");
    let Some((symbol_id, volume, side, sl, tp, entry, expires_at)) = (|| {
        let proof = proof.as_ref()?;
        let volume = u
            .volume
            .filter(|&v| v > 0 && Some(v) == proof["demo_min_volume"].as_i64())?;
        let side = match row.get::<Option<&str>, _>("side")? {
            "buy" => Side::Buy,
            "sell" => Side::Sell,
            _ => return None,
        };
        Some((
            u.symbol_id?,
            volume,
            side,
            units(row.get::<Option<f64>, _>("stop_price")?)?,
            units(row.get::<Option<f64>, _>("take_profit")?)?,
            proof["demo_entry"].as_i64()?,
            DateTime::from_timestamp_millis(proof["demo_expiration_ms"].as_i64()?)?,
        ))
    })() else {
        return Ok(None);
    };
    let plan = Pending {
        symbol_id,
        volume,
        side,
        sl,
        tp,
        entry,
        expires_at,
        key: u.entry_key.clone(),
    };
    let Some(order_id) = row.get::<Option<i64>, _>("order_id").filter(|&id| id > 0) else {
        return Ok(None);
    };
    let mut position = None;
    for r in rows {
        if !r.get::<bool, _>("correlated") || r.get::<Option<i64>, _>("order_id") != Some(order_id)
        {
            return Ok(None);
        }
        let raw: &[u8] = r.get("raw");
        let Ok(event) = ProtoOaExecutionEvent::decode(raw) else {
            return Ok(None);
        };
        let Some(order) = event.order else {
            return Ok(None);
        };
        if event.ctid_trader_account_id != ACCOUNT
            || event.execution_type != ProtoOaExecutionType::OrderAccepted as i32
            || order.order_id != order_id
            || order.trade_data.symbol_id != plan.symbol_id
            || order.trade_data.volume != volume
            || Side::from_proto(order.trade_data.trade_side) != Some(side)
            || order.trade_data.label.as_deref() != Some(LABEL)
            || order
                .client_order_id
                .as_deref()
                .is_some_and(|key| key != u.entry_key)
        {
            return Ok(None);
        }
        for id in [order.position_id, event.position.map(|p| p.position_id)]
            .into_iter()
            .flatten()
        {
            if id <= 0 || position.is_some_and(|previous| previous != id) {
                return Ok(None);
            }
            position = Some(id);
        }
    }
    Ok(Some(Accepted {
        plan,
        order: order_id,
        position,
    }))
}

impl DemoLedger for PgLedger<'_> {
    async fn verify_open_intents(&self, book: &ProtoOaReconcileRes) -> Result<(), String> {
        if book.ctid_trader_account_id != ACCOUNT {
            return Err("demo ledger account mismatch".into());
        }
        let unresolved = ts::open_intents_unresolved(self.pool, ACCOUNT)
            .await
            .map_err(|e| e.to_string())?;
        let mut verified = HashSet::new();
        for u in &unresolved {
            let refuse = || format!("unverified unresolved demo reservation {}", u.entry_key);
            if !u.entry_key.starts_with("demo:") || u.filled != 0 || u.position_id.is_some() {
                return Err(refuse());
            }
            let ack = accepted(self.pool, u)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(refuse)?;
            let mut candidates = pending_entry_orders(book).filter(|o| {
                o.order_id == ack.order
                    || o.client_order_id.as_deref() == Some(u.entry_key.as_str())
            });
            let Some(order) = candidates.next() else {
                return Err(refuse());
            };
            if candidates.next().is_some()
                || order.order_id != ack.order
                || !verified.insert(ack.order)
                || !ack.plan.matches_order(order)
                || ack
                    .position
                    .zip(order.position_id)
                    .is_some_and(|(a, b)| a != b)
                || book.position.iter().any(|p| {
                    Some(p.position_id) == order.position_id || Some(p.position_id) == ack.position
                })
            {
                return Err(refuse());
            }
        }
        // A demo-labelled order without a matching durable reservation is an
        // ambiguous exposure, including an order left by another client.
        if pending_entry_orders(book).any(|o| {
            o.trade_data.label.as_deref() == Some(LABEL) && !verified.contains(&o.order_id)
        }) {
            return Err("demo order lacks an exact unresolved opening intent".into());
        }
        Ok(())
    }
}

fn full_position(ack: &Accepted, p: &ProtoOaPosition) -> bool {
    ack.position == Some(p.position_id)
        && p.position_status == 1
        && p.trade_data.symbol_id == ack.plan.symbol_id
        && p.trade_data.volume == ack.plan.volume
        && Side::from_proto(p.trade_data.trade_side) == Some(ack.plan.side)
        && p.trade_data.label.as_deref() == Some(LABEL)
        && p.stop_loss.and_then(units) == Some(ack.plan.sl)
        && p.take_profit.and_then(units) == Some(ack.plan.tp)
}

/// Also available to the standalone demo process when no S1 service is running.
/// Pass the timestamp immediately preceding the broker reconciliation request.
pub(crate) async fn refresh(
    pool: &PgPool,
    book: &ProtoOaReconcileRes,
    requested_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        book.ctid_trader_account_id == ACCOUNT,
        "demo reconciliation account mismatch"
    );
    let unresolved = ts::open_intents_unresolved(pool, ACCOUNT).await?;
    if unresolved.iter().any(|u| u.entry_key.starts_with("demo:")) {
        let rules = super::rules(pool, ACCOUNT, jiaoyi_core::allowlist::Environment::Demo).await?;
        reconcile(
            pool,
            book,
            &unresolved,
            requested_at,
            super::grace_of(&rules),
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn reconcile(
    pool: &PgPool,
    book: &ProtoOaReconcileRes,
    unresolved: &[ts::UnresolvedIntent],
    requested_at: DateTime<Utc>,
    grace: TimeDelta,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        book.ctid_trader_account_id == ACCOUNT,
        "demo reconciliation account mismatch"
    );
    for u in unresolved
        .iter()
        .filter(|u| u.entry_key.starts_with("demo:") && requested_at - u.created_at >= grace)
    {
        let ack = accepted(pool, u).await?;
        let id = ack.as_ref().map(|a| a.order);
        if pending_entry_orders(book).any(|o| {
            Some(o.order_id) == id
                || o.client_order_id.as_deref() == Some(u.entry_key.as_str())
                || (Some(o.trade_data.symbol_id) == u.symbol_id
                    && o.trade_data.label.as_deref() == Some(LABEL)
                    && o.client_order_id.is_none())
        }) {
            continue;
        }
        let related: Vec<_> = book
            .position
            .iter()
            .filter(|p| {
                Some(p.position_id) == u.position_id
                    || Some(p.position_id) == ack.as_ref().and_then(|a| a.position)
                    || (Some(p.trade_data.symbol_id) == u.symbol_id
                        && p.trade_data.label.as_deref() == Some(LABEL))
            })
            .collect();
        let exact: Vec<_> = related
            .iter()
            .copied()
            .filter(|p| ack.as_ref().is_some_and(|a| full_position(a, p)))
            .collect();
        let row = match exact.as_slice() {
            [position] if u.position_id.is_none_or(|id| id == position.position_id) =>
                reconciled_row(ACCOUNT, &u.entry_key, "RECONCILED_FILL", Some(position),
                    "accepted demo order's identified protected position found at full volume"),
            [] if related.is_empty() =>
                reconciled_row(ACCOUNT, &u.entry_key, "RECONCILED_ABSENT", None,
                    "after grace the broker book showed no matching pending order or position; historical fill or cancellation unknown, no resend"),
            _ => continue,
        };
        record_if_current(pool, &row, requested_at).await?;
    }
    Ok(())
}

// S1 and the one-shot process can inspect the same account concurrently.
// Serialize their terminal observations and preserve any event reported since
// the book request (for example, an acceptance received while reading it).
async fn record_if_current(
    pool: &PgPool,
    row: &ts::EventRow,
    requested_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    let terminal: Vec<&str> = ts::FULL_FILL_KINDS
        .iter()
        .chain(ts::END_KINDS)
        .copied()
        .collect();
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT id FROM trading_intents WHERE account_id=$1 AND entry_key=$2 FOR UPDATE")
        .bind(ACCOUNT)
        .bind(&row.entry_key)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO trading_events (account_id,entry_key,payload_type,kind,position_id,symbol_id,
             side,price,volume,stop_loss,label,description,raw,received_at)
         SELECT $1,$2,0,$3,$4,$5,$6,$7,$8,$9,$10,$11,''::bytea,$12
         WHERE NOT EXISTS (
             SELECT 1 FROM trading_events e WHERE e.account_id=$1 AND e.entry_key=$2
             AND (e.received_at >= $13 OR (e.kind=ANY($14) AND
                 (e.kind <> 'REFUSED_BEFORE_SEND' OR NOT EXISTS (
                     SELECT 1 FROM trading_events other WHERE other.account_id=e.account_id
                     AND other.entry_key=e.entry_key AND other.kind <> e.kind)))))",
    )
    .bind(ACCOUNT)
    .bind(&row.entry_key)
    .bind(&row.kind)
    .bind(row.position_id)
    .bind(row.symbol_id)
    .bind(&row.side)
    .bind(row.price)
    .bind(row.volume)
    .bind(row.stop_loss)
    .bind(&row.label)
    .bind(&row.description)
    .bind(row.received_at)
    .bind(requested_at)
    .bind(&terminal)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_ctrader::messages::{ProtoOaOrder, ProtoOaTradeData};
    use serde_json::json;

    const KEY: &str = "demo:test:XAUUSD:1";

    fn order() -> ProtoOaOrder {
        ProtoOaOrder {
            order_id: 1001,
            trade_data: ProtoOaTradeData {
                symbol_id: 7,
                volume: 100,
                trade_side: 1,
                label: Some(LABEL.into()),
                ..Default::default()
            },
            order_type: 2,
            order_status: 1,
            executed_volume: Some(0),
            limit_price: Some(100.),
            stop_loss: Some(99.),
            take_profit: Some(101.),
            client_order_id: Some(KEY.into()),
            expiration_timestamp: Some(1_800_000_000_000),
            position_id: Some(1017),
            ..Default::default()
        }
    }

    async fn insert(pool: &PgPool, order: &ProtoOaOrder) {
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,symbol_id,side,volume,stop_price,take_profit,max_risk,day_budget_proof)
            VALUES ($1,$2,'req','open',7,'buy',100,99,101,20,$3)")
            .bind(ACCOUNT).bind(KEY)
            .bind(json!({"demo_min_volume":100,"demo_entry":10000000,"demo_expiration_ms":1800000000000_i64}))
            .execute(pool).await.unwrap();
        let event = ProtoOaExecutionEvent {
            ctid_trader_account_id: ACCOUNT,
            execution_type: ProtoOaExecutionType::OrderAccepted as i32,
            order: Some(order.clone()),
            ..Default::default()
        };
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,payload_type,kind,order_id,label,raw,received_at)
            VALUES ($1,$2,'req',2126,'ORDER_ACCEPTED',$3,$4,$5,now())")
            .bind(ACCOUNT).bind(KEY).bind(order.order_id).bind(LABEL).bind(event.encode_to_vec())
            .execute(pool).await.unwrap();
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn pending_requires_exact_broker_terms_and_no_unrelated_intent(pool: PgPool) {
        let order = order();
        insert(&pool, &order).await;
        let ledger = PgLedger {
            pool: &pool,
            settings_version: None,
        };
        let mut book = ProtoOaReconcileRes {
            ctid_trader_account_id: ACCOUNT,
            order: vec![order.clone()],
            ..Default::default()
        };
        assert!(ledger.verify_open_intents(&book).await.is_ok());
        book.order[0].stop_loss = Some(98.);
        assert!(ledger.verify_open_intents(&book).await.is_err());
        book.order[0] = order;
        sqlx::query(
            "INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,max_risk)
            VALUES($1,'s3:foreign','other','open',0)",
        )
        .bind(ACCOUNT)
        .execute(&pool)
        .await
        .unwrap();
        assert!(ledger.verify_open_intents(&book).await.is_err());
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn after_grace_only_identified_full_position_scores_a_fill(pool: PgPool) {
        let order = order();
        insert(&pool, &order).await;
        let unresolved = ts::open_intents_unresolved(&pool, ACCOUNT).await.unwrap();
        let at = unresolved[0].created_at + TimeDelta::minutes(10);
        let mut book = ProtoOaReconcileRes {
            ctid_trader_account_id: ACCOUNT,
            ..Default::default()
        };
        let grace = TimeDelta::minutes(5);
        reconcile(&pool, &book, &unresolved, unresolved[0].created_at, grace)
            .await
            .unwrap();
        book.position.push(ProtoOaPosition {
            position_id: 1018,
            position_status: 1,
            trade_data: order.trade_data.clone(),
            stop_loss: order.stop_loss,
            take_profit: order.take_profit,
            ..Default::default()
        });
        reconcile(&pool, &book, &unresolved, at, grace)
            .await
            .unwrap();
        assert_eq!(
            ts::open_intents_unresolved(&pool, ACCOUNT)
                .await
                .unwrap()
                .len(),
            1
        );
        book.position[0].position_id = 1017;
        reconcile(&pool, &book, &unresolved, at, grace)
            .await
            .unwrap();
        assert!(ts::owns_position(&pool, ACCOUNT, 1017).await.unwrap());
        assert!(ts::open_intents_unresolved(&pool, ACCOUNT)
            .await
            .unwrap()
            .is_empty());
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn absent_order_releases_the_reservation_without_claiming_a_fill(pool: PgPool) {
        insert(&pool, &order()).await;
        let unresolved = ts::open_intents_unresolved(&pool, ACCOUNT).await.unwrap();
        let at = unresolved[0].created_at + TimeDelta::minutes(10);
        let book = ProtoOaReconcileRes {
            ctid_trader_account_id: ACCOUNT,
            ..Default::default()
        };
        reconcile(&pool, &book, &unresolved, at, TimeDelta::minutes(5))
            .await
            .unwrap();
        let event: String = sqlx::query_scalar(
            "SELECT kind FROM trading_events WHERE entry_key=$1 AND kind LIKE 'RECONCILED_%'",
        )
        .bind(KEY)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(event, "RECONCILED_ABSENT");
    }
}
