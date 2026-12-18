//! A deal reference by itself is not a fill. Inspect the original cTrader
//! messages only for the sealed Demo remainder when a companion event
//! prevents the usual execution-only proof. No extra broker requests.
use super::{demo, Own, Side};
use jiaoyi_ctrader::messages::{
    ProtoOaDealStatus as DealStatus, ProtoOaExecutionEvent as Event, ProtoOaExecutionType as Kind,
    ProtoOaOrderStatus as Status,
};
use prost::Message;

const MARKET: i32 = 1;
const STOP_LOSS_TAKE_PROFIT: i32 = 4;

pub(super) fn confirm(
    o: &Own,
    closed: i64,
    price: f64,
    messages: &[Vec<u8>],
) -> Result<&'static str, &'static str> {
    let exit = match o.side {
        Side::Buy => Side::Sell,
        Side::Sell => Side::Buy,
    };
    if closed <= 0 || !price.is_finite() || price <= 0.0 || o.volume <= 0 {
        return Err("tp1_invalid_remainder");
    }
    let mut fill = None;
    let mut accepted = None;
    let mut protection = None;
    for bytes in messages {
        let ev = Event::decode(bytes.as_slice()).map_err(|_| "tp1_unreadable_event")?;
        let order = ev.order.ok_or("tp1_missing_order")?;
        if ev.ctid_trader_account_id != demo::ACCOUNT
            || ev.error_code.is_some()
            || order.order_id <= 0
            || order.position_id != Some(o.position_id)
            || order.trade_data.symbol_id != o.symbol_id
            || order.is_stop_out == Some(true)
            || ev.position.as_ref().is_some_and(|p| {
                p.position_id != o.position_id
                    || p.trade_data.symbol_id != o.symbol_id
                    || Side::from_proto(p.trade_data.trade_side) != Some(o.side)
            })
        {
            return Err("tp1_order_identity_conflict");
        }
        let kind = Kind::try_from(ev.execution_type).map_err(|_| "tp1_unknown_event")?;
        if order.order_type == STOP_LOSS_TAKE_PROFIT {
            // A partial close can resize the protective order. Never accept a
            // second regular order, a cancellation, a fill, or a different book.
            if !matches!(kind, Kind::OrderReplaced | Kind::OrderAccepted)
                || order.order_status != Status::OrderStatusAccepted as i32
                || order.executed_volume.unwrap_or(0) != 0
                || order.trade_data.volume != o.volume
                || ev.deal.is_some()
                || protection.replace(order.order_id).is_some()
            {
                return Err("tp1_protection_conflict");
            }
            continue;
        }
        if order.order_type != MARKET
            || order.closing_order != Some(true)
            || Side::from_proto(order.trade_data.trade_side) != Some(exit)
            || order.trade_data.volume != closed
            || ev.deal.as_ref().is_some_and(|d| {
                d.order_id != order.order_id
                    || d.deal_id <= 0
                    || d.position_id != o.position_id
                    || d.symbol_id != o.symbol_id
                    || Side::from_proto(d.trade_side) != Some(exit)
            })
        {
            return Err("tp1_not_matching_close");
        }
        match kind {
            Kind::OrderAccepted => {
                if order.order_status != Status::OrderStatusAccepted as i32
                    || order.executed_volume.unwrap_or(0) != 0
                    || ev.deal.as_ref().is_some_and(|d| {
                        d.filled_volume != 0
                            || d.execution_price.is_some_and(|p| p != 0.)
                            || d.close_position_detail
                                .as_ref()
                                .and_then(|c| c.closed_volume)
                                .unwrap_or(0)
                                != 0
                    })
                    || accepted.replace(order.order_id).is_some()
                {
                    return Err("tp1_ambiguous_acceptance");
                }
            }
            Kind::OrderFilled => {
                let deal = ev.deal.ok_or("tp1_missing_closing_deal")?;
                let position = ev.position.ok_or("tp1_missing_remainder")?;
                if order.order_status != Status::OrderStatusFilled as i32
                    || order.executed_volume.is_some_and(|v| v != closed)
                    || deal.deal_status != DealStatus::Filled as i32
                    || deal.filled_volume != closed
                    || deal.close_position_detail.and_then(|c| c.closed_volume) != Some(closed)
                    || !deal
                        .execution_price
                        .is_some_and(|p| (p - price).abs() < 1e-8)
                    || position.trade_data.volume != o.volume
                    || fill.replace(order.order_id).is_some()
                {
                    return Err("tp1_execution_or_remainder_mismatch");
                }
            }
            _ => return Err("tp1_unexpected_event"),
        }
    }
    let id = fill.ok_or("tp1_terminal_fill_absent")?;
    if accepted.is_some_and(|other| other != id) || protection == Some(id) {
        return Err("tp1_competing_order");
    }
    match (accepted, protection) {
        (Some(_), Some(_)) => Ok("tp1_fill_with_ack_and_protection"),
        (Some(_), None) => Ok("tp1_fill_with_ack"),
        (None, Some(_)) => Ok("tp1_fill_with_protection"),
        _ => Err("tp1_companion_absent"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_ctrader::{messages as pb, testkit::server_fill};

    fn fixture() -> (Own, Event, Event) {
        let own = Own {
            entry_key: "s1:fixture".into(),
            position_id: 88,
            symbol_id: 10,
            side: Side::Buy,
            volume: 200,
            entry: Some(99.),
            stop: Some(98.),
            broker_tp: None,
            tp1: None,
            review: None,
            charges: None,
            best: None,
            last_amend: None,
        };
        let pos = pb::ProtoOaPosition {
            position_id: own.position_id,
            price: own.entry,
            trade_data: pb::ProtoOaTradeData {
                symbol_id: own.symbol_id,
                volume: own.volume,
                trade_side: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let msg = server_fill(demo::ACCOUNT, pos, 21, 102., 300, true, false);
        let mut fill = Event::decode(msg.payload.as_slice()).unwrap();
        let order = fill.order.as_mut().unwrap();
        order.order_type = MARKET;
        order.trade_data.volume = 300;
        order.executed_volume = Some(300);
        let mut ack = fill.clone();
        ack.execution_type = Kind::OrderAccepted as i32;
        let order = ack.order.as_mut().unwrap();
        order.order_status = Status::OrderStatusAccepted as i32;
        order.executed_volume = Some(0);
        let deal = ack.deal.as_mut().unwrap();
        deal.filled_volume = 0;
        deal.execution_price = None;
        deal.deal_status = DealStatus::Missed as i32;
        deal.close_position_detail = None;
        (own, ack, fill)
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn only_scoped_receipts_get_messages_and_late_conflicts_revoke_them(
        pool: super::super::PgPool,
    ) {
        use super::super::{close_history, settled_partial};
        use jiaoyi_store::sqlx::{self, Row};
        let (own, ack, fill) = fixture();
        let account = demo::ACCOUNT;
        let ids = [own.position_id];
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,volume,max_risk)
            VALUES ($1,'s1-tp1:s1:fixture','msg','close',88,300,0)")
            .bind(account).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy1_fills(account_id,entry_key,label,prereg_hash,kind,symbol,position_id,side,outcome,sent_at,answered_at,fill_price,volume,detail)
            VALUES ($1,'s1-tp1:s1:fixture','jiaoyi-s1','test','tp1','USDJPY',88,'buy','filled',now(),now(),102.,300,
                    jsonb_build_object('open_entry_key','s1:fixture','client_msg_id','msg'))")
            .bind(account).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,position_id,symbol_id,order_id,payload_type,kind,deal_id,side,price,volume,raw,received_at)
            VALUES ($1,'s1-tp1:s1:fixture','msg',88,10,22,2126,'ORDER_ACCEPTED',21,'sell',NULL,0,$2,now()),
                   ($1,'s1-tp1:s1:fixture','msg',88,10,22,2126,'ORDER_FILLED',21,'sell',102.,300,$3,now())")
            .bind(account).bind(ack.encode_to_vec()).bind(fill.encode_to_vec()).execute(&pool).await.unwrap();
        let read =
            |row: &sqlx::postgres::PgRow| row.get::<Option<Vec<Vec<u8>>>, _>("close_messages");
        let ordinary = close_history(&pool, account, &ids, &[]).await.unwrap();
        assert!(read(&ordinary[&88][0]).is_none());
        let reviewed = close_history(&pool, account, &ids, &ids).await.unwrap();
        let rows = &reviewed[&88];
        assert!(!settled_partial(rows, &own.entry_key, 10, Side::Buy, 300));
        assert_eq!(
            confirm(&own, 300, 102., &read(&rows[0]).unwrap()),
            Ok("tp1_fill_with_ack")
        );
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,position_id,order_id,payload_type,kind,raw,received_at)
            VALUES ($1,'s1-tp1:s1:fixture','msg',88,22,2126,'ORDER_CANCELLED',''::bytea,now())")
            .bind(account).execute(&pool).await.unwrap();
        let after = close_history(&pool, account, &ids, &ids).await.unwrap();
        assert!(read(&after[&88][0]).is_none());
    }

    #[test]
    fn require_exact_market_close_and_current_remainder() {
        let (own, ack, fill) = fixture();
        let verify = |a: &Event, f: &Event| {
            confirm(&own, 300, 102., &[a.encode_to_vec(), f.encode_to_vec()])
        };
        assert_eq!(verify(&ack, &fill), Ok("tp1_fill_with_ack"));
        assert!(confirm(&own, 300, 102., &[ack.encode_to_vec()]).is_err());
        assert!(confirm(&own, 300, 102., &[ack.encode_to_vec(), vec![255]]).is_err());
        assert!(confirm(
            &own,
            300,
            102.,
            &[
                ack.encode_to_vec(),
                fill.encode_to_vec(),
                fill.encode_to_vec()
            ]
        )
        .is_err());
        for n in 0..14 {
            let (mut a, mut f) = (ack.clone(), fill.clone());
            match n {
                0 => a.deal.as_mut().unwrap().filled_volume = 1,
                1 => a.execution_type = Kind::OrderCancelled as i32,
                2 => a.ctid_trader_account_id += 1,
                3 => {
                    a.order.as_mut().unwrap().order_id += 1;
                    a.deal.as_mut().unwrap().order_id += 1;
                }
                4 => f.deal.as_mut().unwrap().close_position_detail = None,
                5 => f.deal.as_mut().unwrap().filled_volume = 299,
                6 => f.position.as_mut().unwrap().trade_data.volume = 199,
                7 => f.deal.as_mut().unwrap().execution_price = Some(101.),
                8 => f.deal.as_mut().unwrap().trade_side = 1,
                9 => f.deal.as_mut().unwrap().symbol_id += 1,
                10 => f.deal.as_mut().unwrap().position_id += 1,
                11 => f.order.as_mut().unwrap().is_stop_out = Some(true),
                12 => f.deal.as_mut().unwrap().deal_status = DealStatus::Rejected as i32,
                _ => f.order.as_mut().unwrap().closing_order = Some(false),
            }
            assert!(verify(&a, &f).is_err(), "case {n}");
        }
    }

    #[test]
    fn only_a_distinct_unexecuted_protection_resize_can_accompany_the_fill() {
        let (own, mut resize, fill) = fixture();
        resize.execution_type = Kind::OrderReplaced as i32;
        resize.deal = None;
        let order = resize.order.as_mut().unwrap();
        order.order_type = STOP_LOSS_TAKE_PROFIT;
        order.trade_data.volume = own.volume;
        order.order_id += 1;
        let verify =
            |r: &Event| confirm(&own, 300, 102., &[fill.encode_to_vec(), r.encode_to_vec()]);
        assert_eq!(verify(&resize), Ok("tp1_fill_with_protection"));
        resize.order.as_mut().unwrap().trade_data.volume += 1;
        assert!(verify(&resize).is_err());
        resize.order.as_mut().unwrap().trade_data.volume = own.volume;
        resize.order.as_mut().unwrap().executed_volume = Some(1);
        assert!(verify(&resize).is_err());
    }
}
