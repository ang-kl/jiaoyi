//! Verify a pending sibling metal before treating an unresolved open as
//! accounted for. The caller separately proves the broker's metal-pair and
//! deposit-currency identities and performs full margin and slot admission.
use jiaoyi_ctrader::messages::{ProtoOaOrder, ProtoOaOrderStatus, ProtoOaReconcileRes};
use jiaoyi_ctrader::trading::{pending_entry_orders, Side};
use jiaoyi_store::{sqlx::PgPool, trading};

pub(super) async fn accounted_order(
    pool: &PgPool,
    account: i64,
    peer: i64,
    book: &ProtoOaReconcileRes,
    quote_to_deposit: f64,
) -> Result<Option<i64>, String> {
    if book.ctid_trader_account_id != account || quote_to_deposit != 1.0 {
        return Ok(None);
    }
    let mut pending = pending_entry_orders(book)
        .filter(|o| o.trade_data.label.as_deref() == Some(crate::strategy3::LABEL));
    let Some(order) = pending.next() else {
        return Ok(None);
    };
    if pending.next().is_some()
        || order.trade_data.symbol_id != peer
        || book.position.iter().any(|p| p.trade_data.symbol_id == peer)
    {
        return Ok(None);
    }
    let unresolved = trading::open_intents_unresolved(pool, account)
        .await
        .map_err(|e| e.to_string())?;
    accounted_pending_order(pool, account, order, &unresolved).await
}

/// Check the exact intent snapshot the caller used for slot and stop-risk
/// accounting. Reading the unresolved list again would prove a different book.
pub(crate) async fn accounted_pending_order(
    pool: &PgPool,
    account: i64,
    order: &ProtoOaOrder,
    unresolved: &[trading::UnresolvedIntent],
) -> Result<Option<i64>, String> {
    if order.order_id <= 0
        || order.trade_data.label.as_deref() != Some(crate::strategy3::LABEL)
        || order.closing_order == Some(true)
        || order.order_status != ProtoOaOrderStatus::OrderStatusAccepted as i32
        || order.executed_volume != Some(0)
    {
        return Ok(None);
    }
    let Some(risk) = jiaoyi_ctrader::margin::pending_entry_quote_risk(order) else {
        return Ok(None);
    };
    let [intent] = unresolved else {
        return Ok(None);
    };
    let client_order_id: String = intent.entry_key.chars().take(50).collect();
    if !intent.entry_key.starts_with("s3:")
        || intent.symbol_id != Some(order.trade_data.symbol_id)
        || intent.volume != Some(order.trade_data.volume)
        || intent.position_id.is_some()
        || intent.filled != 0
        || order.client_order_id.as_ref() != Some(&client_order_id)
        || !intent
            .risk
            .is_some_and(|reserved| reserved.is_finite() && reserved >= risk)
    {
        return Ok(None);
    }
    let Some(side) = Side::from_proto(order.trade_data.trade_side) else {
        return Ok(None);
    };
    // A label and a truncated client order ID can collide. Require the broker's
    // acknowledgement of this original request and its unique broker order ID.
    let matched = jiaoyi_store::sqlx::query_scalar::<_, bool>(
        "SELECT COALESCE(bool_and(e.payload_type = 2126 AND e.order_id IS NOT DISTINCT FROM $3
                 AND e.label IS NOT DISTINCT FROM 'jiaoyi-s3'
                 AND e.client_msg_id IS NOT DISTINCT FROM i.client_msg_id
                 AND i.side IS NOT DISTINCT FROM $4), false)
         FROM trading_intents i JOIN trading_events e
           ON e.account_id = i.account_id AND e.entry_key = i.entry_key
         WHERE i.account_id = $1 AND i.entry_key = $2 AND e.kind = 'ORDER_ACCEPTED'",
    )
    .bind(account)
    .bind(&intent.entry_key)
    .bind(order.order_id)
    .bind(side.as_str())
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(matched.then_some(order.order_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_ctrader::messages::{ProtoOaOrder, ProtoOaTradeData};

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn pending_peer_must_match_one_accepted_intent_and_its_reserved_stop_risk(pool: PgPool) {
        const ACCOUNT: i64 = 71;
        const PEER: i64 = 5;
        let key = "s3:synthetic:pending-metal";
        let broker_order = ProtoOaOrder {
            order_id: 33,
            trade_data: ProtoOaTradeData {
                symbol_id: PEER,
                trade_side: 2,
                volume: 100,
                label: Some("jiaoyi-s3".into()),
                ..Default::default()
            },
            order_type: 2,
            order_status: ProtoOaOrderStatus::OrderStatusAccepted as i32,
            limit_price: Some(50.0),
            stop_loss: Some(51.0),
            executed_volume: Some(0),
            client_order_id: Some(key.into()),
            ..Default::default()
        };
        let mut book = ProtoOaReconcileRes {
            ctid_trader_account_id: ACCOUNT,
            order: vec![broker_order.clone()],
            ..Default::default()
        };
        let checked = |book| accounted_order(&pool, ACCOUNT, PEER, book, 1.0);
        assert_eq!(checked(&book).await.unwrap(), None);
        sqlx::query(
            "INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,symbol_id,side,volume,risk,max_risk)
             VALUES($1,$2,'first','open',$3,'sell',100,1,1)",
        )
        .bind(ACCOUNT)
        .bind(key)
        .bind(PEER)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(checked(&book).await.unwrap(), None);
        sqlx::query(
            "INSERT INTO trading_events(account_id,entry_key,client_msg_id,payload_type,kind,order_id,label,raw,received_at)
             VALUES($1,$2,'first',2126,'ORDER_ACCEPTED',33,'jiaoyi-s3',''::bytea,now())",
        )
        .bind(ACCOUNT)
        .bind(key)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(checked(&book).await.unwrap(), Some(33));
        assert_eq!(
            accounted_order(&pool, ACCOUNT, PEER, &book, 1.1)
                .await
                .unwrap(),
            None
        );
        let market_order = ProtoOaOrder {
            order_type: 1,
            limit_price: None,
            stop_loss: None,
            relative_stop_loss: Some(100_000),
            ..broker_order.clone()
        };
        book.order = vec![market_order.clone()];
        assert_eq!(
            accounted_order(&pool, ACCOUNT, PEER, &book, 1.0)
                .await
                .unwrap(),
            Some(33)
        );
        for invalid in [
            ProtoOaOrder {
                relative_stop_loss: Some(100_001),
                ..market_order.clone()
            },
            ProtoOaOrder {
                relative_stop_loss: None,
                ..market_order
            },
            ProtoOaOrder {
                order_id: 34,
                ..broker_order.clone()
            },
            ProtoOaOrder {
                executed_volume: Some(10),
                ..broker_order.clone()
            },
            ProtoOaOrder {
                stop_loss: Some(51.1),
                ..broker_order.clone()
            },
            ProtoOaOrder {
                stop_loss: None,
                ..broker_order.clone()
            },
            ProtoOaOrder {
                client_order_id: None,
                ..broker_order.clone()
            },
            ProtoOaOrder {
                order_type: 1,
                ..broker_order.clone()
            },
        ] {
            book.order = vec![invalid];
            assert_eq!(
                accounted_order(&pool, ACCOUNT, PEER, &book, 1.0)
                    .await
                    .unwrap(),
                None
            );
        }
        book.order = vec![broker_order];
        sqlx::query(
            "INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,symbol_id,side,volume,risk,max_risk)
             VALUES($1,'s3:another','second','open',99,'buy',100,1,1)",
        )
        .bind(ACCOUNT)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            accounted_order(&pool, ACCOUNT, PEER, &book, 1.0)
                .await
                .unwrap(),
            None
        );
    }
}
