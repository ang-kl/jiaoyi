//! A reviewed S1 exit can place one *terminal* TP. The price of a partial
//! exit must never become a broker instruction to close the whole position.
use super::{pb, DateTime, S1Partial, S1Protection, Serialize, Side, Utc, VolumeLimits};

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

/// A missing S1 terminal can only be restored from the exact opening row.
/// The ledger must independently rederive this proof before a send.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OpeningTarget {
    pub account_id: i64,
    pub symbol_id: i64,
    pub position_id: i64,
    pub open_key: String,
    pub side: Side,
    pub volume: i64,
    pub entry: f64,
    pub stop: f64,
    pub limits: VolumeLimits,
    pub terminal: f64,
    pub split: bool,
}

#[derive(Debug, Clone, Serialize)]
enum Source {
    Reviewed(S1Partial),
    Opening(OpeningTarget),
}

/// The reviewed path and the opening-plan path use the same protected writer.
/// Neither path can promote the price of a partial into a full broker close.
#[derive(Debug, Clone, Serialize)]
pub struct NativeTarget {
    source: Source,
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
            source: Source::Reviewed(part.clone()),
            stop,
            price,
            min_points,
        })
    }

    pub fn restore(plan: OpeningTarget, min_points: u32) -> Option<Self> {
        let l = plan.limits;
        if !matches!(plan.account_id, super::ACCOUNT | super::LIVE_ACCOUNT)
            || !(plan.open_key.starts_with("s1:")
                || ["s3", "s3:orb1"].iter().any(|prefix| {
                    plan.open_key
                        .starts_with(&format!("{prefix}:{}:{}:", plan.account_id, plan.symbol_id))
                }))
            || plan.position_id <= 0
            || plan.symbol_id <= 0
            || !(0..=5).contains(&l.digits)
            || l.min <= 0
            || l.step <= 0
            || plan.volume < l.min
            || plan.volume % l.step != 0
            || l.max.is_some_and(|m| plan.volume > m)
            || ![plan.stop, plan.entry]
                .iter()
                .all(|v| v.is_finite() && *v > 0.)
            || !beyond(plan.side, plan.entry, plan.terminal, l.digits)
            || !beyond(plan.side, plan.stop, plan.terminal, l.digits)
        {
            return None;
        }
        Some(Self {
            stop: plan.stop,
            price: plan.terminal,
            source: Source::Opening(plan),
            min_points,
        })
    }

    pub(crate) fn opening(&self) -> Option<&OpeningTarget> {
        match &self.source {
            Source::Opening(t) => Some(t),
            Source::Reviewed(_) => None,
        }
    }

    pub(crate) fn position_id(&self) -> i64 {
        match &self.source {
            Source::Opening(t) => t.position_id,
            Source::Reviewed(p) => p.position_id,
        }
    }

    pub(crate) fn account(&self) -> Option<i64> {
        match &self.source {
            Source::Opening(t) => Some(t.account_id),
            Source::Reviewed(S1Partial {
                terminal: S1Protection::Reviewed(p),
                ..
            }) => Some(p.account()),
            _ => None,
        }
    }

    pub(crate) fn matches(
        &self,
        g: &crate::entry_guard::EntryGuard,
        a: &crate::trading::ManagementAuthority,
        p: &pb::ProtoOaPosition,
    ) -> bool {
        match &self.source {
            Source::Reviewed(part) => part.matches(g, a, p),
            Source::Opening(t) => {
                t.account_id == g.account_id
                    && t.symbol_id == g.symbol_id
                    && a.symbol_id == t.symbol_id
                    && a.entry_key == t.open_key
                    && a.side == t.side
                    && t.side == g.side
                    && t.position_id == p.position_id
                    && p.trade_data.label.as_deref()
                        == Some(if t.open_key.starts_with("s3:") {
                            "jiaoyi-s3"
                        } else {
                            "jiaoyi-s1"
                        })
                    && a.remaining_volume == t.volume
                    && p.price == Some(t.entry)
                    && p.stop_loss == Some(t.stop)
                    && p.take_profit.is_none()
            }
        }
    }

    pub fn split(&self) -> bool {
        match &self.source {
            Source::Reviewed(p) => p.volume < p.total,
            Source::Opening(t) => t.split,
        }
    }

    pub fn price(&self) -> f64 {
        self.price
    }

    pub fn key(&self) -> String {
        let open_key = match &self.source {
            Source::Reviewed(p) => &p.open_key,
            Source::Opening(t) => &t.open_key,
        };
        if open_key.starts_with("s3:") {
            format!("s3-native-tp:{open_key}")
        } else {
            format!("s1-native-tp:{open_key}")
        }
    }

    // An SLTP amendment replaces both sides. A linked order can reflect a
    // newer stop or target than the position. Require an unambiguous stop
    // at the same price before carrying the position's protection forward.
    pub(crate) fn conflicts(
        &self,
        order: &pb::ProtoOaOrder,
        protection: &pb::ProtoOaAmendPositionSltpReq,
    ) -> bool {
        if order.position_id != Some(self.position_id()) {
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
        let (first, digits) = match &self.source {
            Source::Reviewed(p) => (p.first, p.limits.digits),
            Source::Opening(t) if t.side == side => (t.terminal, t.limits.digits),
            _ => return false,
        };
        let clear = match side {
            Side::Buy => self.stop < exit && exit < first,
            Side::Sell => self.stop > exit && exit > first,
        };
        clear
            && distance > 0.
            && distance * 10_f64.powi(digits) + 1e-6 >= f64::from(self.min_points)
    }

    pub(crate) fn current(&self, account: i64, now: DateTime<Utc>, oldest: DateTime<Utc>) -> bool {
        match &self.source {
            Source::Reviewed(p) => matches!(&p.terminal, S1Protection::Reviewed(proof)
                if proof.current(account, now) && oldest >= proof.reviewed_at),
            // The common guard already checks the age of both broker sides.
            Source::Opening(t) => t.account_id == account,
        }
    }
}
