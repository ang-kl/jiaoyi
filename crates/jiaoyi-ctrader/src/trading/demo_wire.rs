//! Broker wire format for the demo gate's two protected pending entries.

use super::Side;
use crate::pb::{self, ProtoOaOrderType, ProtoOaPayloadType, ProtoOaTimeInForce};
use chrono::{DateTime, Utc};
use prost::Message;

pub(super) const ACCOUNT: i64 = 46_130_058;
pub(super) const LABEL: &str = "jiaoyi-demo-batch";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub symbol_id: i64,
    pub side: Side,
    pub volume: i64,
    pub entry: i64,
    pub sl: i64,
    pub tp: i64,
    pub expires_at: DateTime<Utc>,
    pub key: String,
}

impl Pending {
    pub(super) fn valid_key(&self) -> bool {
        let mut parts = self.key.split(':');
        self.key.len() <= 50
            && parts.next() == Some("demo")
            && parts.next().is_some_and(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            })
            && parts.next().is_some_and(|symbol| {
                !symbol.is_empty() && symbol.bytes().all(|c| c.is_ascii_alphanumeric())
            })
            && matches!(parts.next(), Some("1" | "2"))
            && parts.next().is_none()
    }
}

fn price(units: i64) -> f64 {
    units as f64 / 100_000.0
}

/// The gate validates the plan before encoding. Never truncate a client ID,
/// since the final character distinguishes the two legs.
pub(super) fn order(plan: &Pending, is_stop: bool) -> (u32, Vec<u8>) {
    assert!(plan.valid_key(), "invalid demo order key");
    let entry = price(plan.entry);
    let order_type = if is_stop {
        ProtoOaOrderType::Stop
    } else {
        ProtoOaOrderType::Limit
    };
    let request = pb::ProtoOaNewOrderReq {
        ctid_trader_account_id: ACCOUNT,
        symbol_id: plan.symbol_id,
        order_type: order_type as i32,
        trade_side: plan.side.proto(),
        volume: plan.volume,
        limit_price: (!is_stop).then_some(entry),
        stop_price: is_stop.then_some(entry),
        time_in_force: Some(ProtoOaTimeInForce::GoodTillDate as i32),
        expiration_timestamp: Some(plan.expires_at.timestamp_millis()),
        stop_loss: Some(price(plan.sl)),
        take_profit: Some(price(plan.tp)),
        label: Some(LABEL.into()),
        client_order_id: Some(plan.key.clone()),
        ..Default::default()
    };
    (
        ProtoOaPayloadType::ProtoOaNewOrderReq as u32,
        request.encode_to_vec(),
    )
}

/// The enclosing response supplies the account ID. Require a still-pending
/// opening and all terms that bind this order to the submitted leg.
pub(super) fn matches(plan: &Pending, o: &pb::ProtoOaOrder) -> bool {
    let entry = match ProtoOaOrderType::try_from(o.order_type) {
        Ok(ProtoOaOrderType::Limit) if o.stop_price.is_none() => o.limit_price,
        Ok(ProtoOaOrderType::Stop) if o.limit_price.is_none() => o.stop_price,
        _ => return false,
    };
    plan.valid_key()
        && o.order_id > 0
        && o.order_status == pb::ProtoOaOrderStatus::OrderStatusAccepted as i32
        && o.executed_volume.unwrap_or(0) == 0
        && !o.closing_order.unwrap_or(false)
        // Some brokers reserve a future position ID before an order fills.
        && o.position_id.is_none_or(|id| id > 0 && o.executed_volume == Some(0))
        && o.trade_data.symbol_id == plan.symbol_id
        && o.trade_data.trade_side == plan.side.proto()
        && o.trade_data.volume == plan.volume
        && o.trade_data.label.as_deref() == Some(LABEL)
        && o.client_order_id.as_deref() == Some(plan.key.as_str())
        && entry == Some(price(plan.entry))
        && o.stop_loss == Some(price(plan.sl))
        && o.take_profit == Some(price(plan.tp))
        // A broker may omit timeInForce. expirationTimestamp itself is GTD-specific.
        && o.time_in_force.is_none_or(|tif| tif == ProtoOaTimeInForce::GoodTillDate as i32)
        && o.expiration_timestamp == Some(plan.expires_at.timestamp_millis())
}

pub(super) fn cancel(order_id: i64) -> (u32, Vec<u8>) {
    let request = pb::ProtoOaCancelOrderReq {
        ctid_trader_account_id: ACCOUNT,
        order_id,
        ..Default::default()
    };
    (
        ProtoOaPayloadType::ProtoOaCancelOrderReq as u32,
        request.encode_to_vec(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(side: Side, leg: u8) -> Pending {
        let (sl, tp) = match side {
            Side::Buy => (109_900, 111_300),
            Side::Sell => (111_300, 109_900),
        };
        Pending {
            symbol_id: 7,
            side,
            volume: 100,
            entry: 110_345,
            sl,
            tp,
            expires_at: "2026-12-14T15:30:00Z".parse().unwrap(),
            key: format!("demo:purple-1:EURUSD:{leg}"),
        }
    }

    fn accepted(p: &Pending, stop: bool) -> pb::ProtoOaOrder {
        pb::ProtoOaOrder {
            order_id: 17,
            trade_data: pb::ProtoOaTradeData {
                symbol_id: p.symbol_id,
                trade_side: p.side.proto(),
                volume: p.volume,
                label: Some(LABEL.into()),
                ..Default::default()
            },
            order_type: if stop {
                ProtoOaOrderType::Stop
            } else {
                ProtoOaOrderType::Limit
            } as i32,
            order_status: pb::ProtoOaOrderStatus::OrderStatusAccepted as i32,
            limit_price: (!stop).then_some(1.10345),
            stop_price: stop.then_some(1.10345),
            stop_loss: Some(price(p.sl)),
            take_profit: Some(price(p.tp)),
            client_order_id: Some(p.key.clone()),
            expiration_timestamp: Some(p.expires_at.timestamp_millis()),
            ..Default::default()
        }
    }

    #[test]
    fn both_sides_encode_protected_stop_or_limit_with_full_leg_identity() {
        for side in [Side::Buy, Side::Sell] {
            for (leg, stop) in [(1, false), (2, true)] {
                let p = plan(side, leg);
                let (ty, bytes) = order(&p, stop);
                let req = pb::ProtoOaNewOrderReq::decode(bytes.as_slice()).unwrap();
                assert_eq!(ty, ProtoOaPayloadType::ProtoOaNewOrderReq as u32);
                assert_eq!(req.ctid_trader_account_id, 46_130_058);
                assert_eq!(req.symbol_id, 7);
                assert_eq!(req.volume, 100);
                assert_eq!(req.trade_side, side.proto());
                assert_eq!(req.order_type, accepted(&p, stop).order_type);
                assert_eq!(req.limit_price, (!stop).then_some(1.10345));
                assert_eq!(req.stop_price, stop.then_some(1.10345));
                assert_eq!(req.stop_loss, Some(price(p.sl)));
                assert_eq!(req.take_profit, Some(price(p.tp)));
                assert_eq!(req.relative_stop_loss, None);
                assert_eq!(req.relative_take_profit, None);
                assert_eq!(
                    req.time_in_force,
                    Some(ProtoOaTimeInForce::GoodTillDate as i32)
                );
                assert_eq!(
                    req.expiration_timestamp,
                    Some(p.expires_at.timestamp_millis())
                );
                assert_eq!(req.label.as_deref(), Some("jiaoyi-demo-batch"));
                assert_eq!(req.client_order_id.as_ref(), Some(&p.key));
            }
        }
    }

    #[test]
    fn validates_each_field_of_an_accepted_pending_entry() {
        for (side, stop) in [(Side::Buy, false), (Side::Sell, true)] {
            let p = plan(side, 1);
            let good = accepted(&p, stop);
            assert!(matches(&p, &good));
            assert!(!matches(&plan(side, 2), &good));
            let mismatches: &[fn(&mut pb::ProtoOaOrder)] = &[
                |o| o.order_id = 0,
                |o| o.order_type = ProtoOaOrderType::Market as i32,
                |o| o.order_status = pb::ProtoOaOrderStatus::OrderStatusFilled as i32,
                |o| o.executed_volume = Some(1),
                |o| o.closing_order = Some(true),
                |o| o.position_id = Some(0),
                |o| o.trade_data.symbol_id += 1,
                |o| o.trade_data.trade_side = 3 - o.trade_data.trade_side,
                |o| o.trade_data.volume += 1,
                |o| o.trade_data.label = None,
                |o| o.client_order_id = None,
                |o| {
                    o.stop_price = None;
                    o.limit_price = None;
                },
                |o| {
                    o.stop_price = Some(1.10345);
                    o.limit_price = Some(1.10345);
                },
                |o| {
                    if let Some(entry) = o.limit_price.as_mut().or(o.stop_price.as_mut()) {
                        *entry += 0.00001;
                    }
                },
                |o| o.stop_loss = None,
                |o| o.take_profit = Some(2.0),
                |o| o.expiration_timestamp = None,
                |o| o.time_in_force = Some(ProtoOaTimeInForce::GoodTillCancel as i32),
            ];
            for change in mismatches {
                let mut different = good.clone();
                change(&mut different);
                assert!(!matches(&p, &different));
            }
        }
    }

    #[test]
    fn rejects_long_or_ambiguous_keys() {
        let mut p = plan(Side::Buy, 1);
        for invalid in [
            "demo::EURUSD:1",
            "demo:id::1",
            "demo:id:EURUSD:0",
            "live:id:EURUSD:1",
            "demo:id:EURUSD:1:extra",
        ] {
            p.key = invalid.into();
            assert!(!p.valid_key());
        }
        p.key = format!("demo:{}:EURUSD:1", "x".repeat(45));
        assert!(!p.valid_key());
    }

    #[test]
    fn cancellation_targets_one_order_on_the_fixed_demo_account() {
        let (ty, bytes) = cancel(123);
        assert_eq!(ty, ProtoOaPayloadType::ProtoOaCancelOrderReq as u32);
        let req = pb::ProtoOaCancelOrderReq::decode(bytes.as_slice()).unwrap();
        assert_eq!(req.ctid_trader_account_id, 46_130_058);
        assert_eq!(req.order_id, 123);
    }
}
