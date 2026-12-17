//! A reviewed S1 exit can place one *terminal* TP. The price of a partial
//! exit must never become a broker instruction to close the whole position.
use super::{pb, DateTime, S1Partial, S1Protection, Serialize, Side, Utc};

pub(super) fn beyond(side: Side, first: f64, tp: f64, digits: i32) -> bool {
    let ticks = tp * 10_f64.powi(digits);
    tp.is_finite()
        && tp > 0.
        && (ticks - ticks.round()).abs() <= 1e-6
        && match side {
            Side::Buy => tp > first,
            Side::Sell => tp < first,
        }
}

impl S1Partial {
    /// Only after the broker and the persisted split intent agree. Continue
    /// requiring the review's size cap, fees, stop and quote timestamps.
    pub fn with_verified_final(mut self, side: Side, tp: f64) -> Option<Self> {
        let S1Protection::Reviewed(proof) = &mut self.terminal else {
            return None;
        };
        if self.volume >= self.total
            || proof.is_tp2()
            || proof.broker_tp.is_some()
            || !beyond(side, self.first, tp, proof.grid.digits)
        {
            return None;
        }
        proof.broker_tp = Some(tp);
        Some(self)
    }
}

/// Construction requires a sealed review. An explicit farther terminal is
/// mandatory for a split. A full exit uses exactly its current reviewed level.
#[derive(Debug, Clone, Serialize)]
pub struct NativeTarget {
    pub(crate) part: S1Partial,
    pub(crate) stop: f64,
    pub(crate) price: f64,
    min_points: u32,
}

impl NativeTarget {
    pub fn new(
        part: &S1Partial,
        stop: f64,
        final_e5: Option<i64>,
        min_points: u32,
    ) -> Option<Self> {
        let S1Protection::Reviewed(proof) = &part.terminal else {
            return None;
        };
        let side = if proof.ticket.0.buy {
            Side::Buy
        } else {
            Side::Sell
        };
        if proof.broker_tp.is_some()
            || !stop.is_finite()
            || stop <= 0.
            || !proof.ticket.favourable(stop, proof.stop)
            || !beyond(side, stop, part.first, proof.grid.digits)
            || part.first != proof.first
            || part.limits != proof.grid
        {
            return None;
        }
        let price = match final_e5 {
            None if part.volume == part.total => part.first,
            Some(raw) if part.volume < part.total && !proof.is_tp2() => {
                let tick = 10_i64.pow((5 - proof.grid.digits) as u32);
                let price = raw as f64 / 100_000.;
                if raw % tick != 0
                    || raw > (1_i64 << 53)
                    || !beyond(side, part.first, price, proof.grid.digits)
                {
                    return None;
                }
                price
            }
            _ => return None,
        };
        Some(Self {
            part: part.clone(),
            stop,
            price,
            min_points,
        })
    }

    pub fn price(&self) -> f64 {
        self.price
    }

    pub fn key(&self) -> String {
        format!("s1-native-tp:{}", self.part.open_key)
    }

    // An SLTP amendment replaces both sides. A linked order can reflect a
    // newer stop or target than the position. Require an unambiguous stop
    // at the same price before carrying the position's protection forward.
    pub(crate) fn conflicts(
        &self,
        order: &pb::ProtoOaOrder,
        protection: &pb::ProtoOaAmendPositionSltpReq,
    ) -> bool {
        if order.position_id != Some(self.part.position_id) {
            return false;
        }
        order.order_type != pb::ProtoOaOrderType::StopLossTakeProfit as i32
            || order.take_profit.is_some()
            || order.relative_take_profit.is_some()
            || order.limit_price.is_some()
            || order.stop_loss.or(order.stop_price).is_none()
            || order.stop_loss.is_some_and(|s| s != self.stop)
            || order.stop_price.is_some_and(|s| s != self.stop)
            || order
                .trailing_stop_loss
                .is_some_and(|flag| flag != protection.trailing_stop_loss.unwrap_or(false))
            || order
                .trade_data
                .guaranteed_stop_loss
                .is_some_and(|flag| flag != protection.guaranteed_stop_loss.unwrap_or(false))
            || order.stop_trigger_method.is_some_and(|method| {
                method
                    != protection
                        .stop_loss_trigger_method
                        .unwrap_or(pb::ProtoOaOrderTriggerMethod::Trade as i32)
            })
    }

    pub(crate) fn clear(&self, side: Side, bid: f64, ask: f64) -> bool {
        let exit = if side == Side::Buy { bid } else { ask };
        let distance = if side == Side::Buy {
            self.price - exit
        } else {
            exit - self.price
        };
        let clear = match side {
            Side::Buy => self.stop < exit && exit < self.part.first,
            Side::Sell => self.stop > exit && exit > self.part.first,
        };
        clear
            && distance > 0.
            && distance * 10_f64.powi(self.part.limits.digits) + 1e-6 >= f64::from(self.min_points)
    }

    pub(crate) fn current(&self, account: i64, now: DateTime<Utc>, oldest: DateTime<Utc>) -> bool {
        matches!(&self.part.terminal, S1Protection::Reviewed(proof)
            if proof.current(account, now) && oldest >= proof.reviewed_at)
    }
}
