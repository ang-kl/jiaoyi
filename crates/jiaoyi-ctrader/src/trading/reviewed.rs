//! A sealed, account-specific exception for pre-existing trailing-only S1
//! positions. A separate opt-in can attach one native terminal target.
//! The ordinary software exit can never add, replace or remove a broker TP.
mod native;
use super::{demo_wire::ACCOUNT, pb, S1Partial, S1Protection, Side, VolumeLimits};
use chrono::{DateTime, Utc};
pub use native::{NativeTarget, OpeningTarget};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// Only the batch digests go into Git. Account positions, entry prices, volumes,
// protective stops and the reviewed TP1 levels stay in private configuration.
pub const LIVE_ACCOUNT: i64 = 43_002_148;
const LIVE_LOGIN: i64 = 1_251_442;
const LIVE_DIGEST: &str = "109ec11016e6101488810a0a347e69d1e0f6de3fd444f33cd986572d68648367";
const DIGEST: &str = "56bccde1f379cc13530d6631188cd69855976c1efc1df3efc799f543c90b96e5";

const RESIDUAL_DIGEST: &str = "53da67aaa10f73a35dba4aab2d49fb0a79e593956b962553e359af24ca1948ed";
// Superset of the original five receipts plus one completed Demo USDJPY TP1.
// The original five-row selection must keep its exact scope across upgrades.
const EXTENDED_DIGEST: &str = "ab6728473b9dbbfead9faaa08885fc46cdb362c02617cf1505b85e44756ddb6c";
// Separate opt-in. Keep the existing TP2 and native selections byte-for-byte.
const COMPLETION_DIGEST: &str = "263ae794bc40c0ba2232783faf8d47ef89548b138d2073c1741a026a631bc31b";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FirstFill {
    position: i64,
    symbol: String,
    volume: i64,
    price_e5: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    usd_jpy_tp2: FirstFill,
    spot_crude_partial_then_adaptive_final: i64,
}

impl Completion {
    fn verify(self, tickets: &[Ticket]) -> Option<(Ticket, i64)> {
        let find = |id, symbol| {
            tickets.iter().find(|t| {
                t.account() == ACCOUNT && t.position() == id && t.symbol() == symbol && !t.is_tp2()
            })
        };
        let yen = find(self.usd_jpy_tp2.position, "USDJPY")?.residual(self.usd_jpy_tp2)?;
        let crude = find(self.spot_crude_partial_then_adaptive_final, "SpotCrude")?;
        Some((yen, crude.position()))
    }
}

/// A private pair of additional Demo selections. No configuration price
/// can replace the receipt, and the writer must still verify actual deals.
pub fn demo_completion(raw: &str, tickets: &[Ticket]) -> Option<(Ticket, i64)> {
    let raw = raw.trim();
    if format!("{:x}", Sha256::digest(raw.as_bytes())) != COMPLETION_DIGEST {
        return None;
    }
    serde_json::from_str::<Completion>(raw)
        .ok()?
        .verify(tickets)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    position: i64,
    symbol: String,
    buy: bool,
    entry_e5: i64,
    lot_size: i64,
    volume: i64,
    max_close: i64,
    stop_e5: i64,
    target_e5: i64,
    // Only derived from the second sealed batch, never from a TP1 file.
    #[serde(skip)]
    prior_volume: Option<i64>,
    // Only a complete, account-scoped broker history can produce this proof.
    #[serde(skip)]
    cancelled_order: Option<i64>,
}

/// No public constructor or deserializer. A single modified row invalidates
/// the entire batch. All volumes are cTrader cents of units, never lots.
#[derive(Clone, Debug)]
pub struct Ticket(Row, i64);

pub fn tickets(raw: &str) -> Option<[Ticket; 8]> {
    decode(raw, DIGEST, ACCOUNT)
}

pub fn live_tickets(raw: &str) -> Option<[Ticket; 2]> {
    decode(raw, LIVE_DIGEST, LIVE_ACCOUNT)
}

/// Intersect the selected TP1 receipts with the original Demo tickets.
/// A digest identifies the batch. Reconciliation must also prove the actual
/// fill in the account ledger before a residual can be armed.
pub fn second_tickets(raw: &str, originals: &[Ticket]) -> Option<Vec<Ticket>> {
    let raw = raw.trim();
    let count = match format!("{:x}", Sha256::digest(raw.as_bytes())).as_str() {
        RESIDUAL_DIGEST => 5,
        EXTENDED_DIGEST => 6,
        _ => return None,
    };
    let fills: Vec<FirstFill> = serde_json::from_str(raw).ok()?;
    if fills.len() != count {
        return None;
    }
    let mut result = Vec::new();
    for fill in fills {
        let old = originals.iter().find(|t| t.position() == fill.position)?;
        if result
            .iter()
            .any(|t: &Ticket| t.position() == fill.position)
        {
            return None;
        }
        result.push(old.residual(fill)?);
    }
    Some(result)
}

fn decode<const N: usize>(raw: &str, digest: &str, account: i64) -> Option<[Ticket; N]> {
    let raw = raw.trim();
    if format!("{:x}", Sha256::digest(raw.as_bytes())) != digest {
        return None;
    }
    let rows: [Row; N] = serde_json::from_str::<Vec<Row>>(raw)
        .ok()?
        .try_into()
        .ok()?;
    Some(rows.map(|row| Ticket(row, account)))
}

/// The token must independently confirm the Live environment. Account IDs
/// and broker login numbers are separate identifiers.
pub fn live_grant(grant: &crate::TokenGrant) -> bool {
    let mut selected = grant.accounts.iter().filter(|a| a.ctid == LIVE_ACCOUNT);
    grant.permission_scope.as_deref() == Some("SCOPE_TRADE")
        && selected.next().is_some_and(|a| {
            a.is_live == Some(true) && a.trader_login.is_none_or(|login| login == LIVE_LOGIN)
        })
        && selected.next().is_none()
}

pub fn verify_account(account: i64, t: &pb::ProtoOaTrader) -> Result<(), String> {
    if account == ACCOUNT {
        return super::demo::verify_account(t);
    }
    if account != LIVE_ACCOUNT
        || t.ctid_trader_account_id != LIVE_ACCOUNT
        || t.trader_login != Some(LIVE_LOGIN)
        || t.account_type != Some(super::HEDGED)
        || t.access_rights != Some(0)
        || !t
            .broker_name
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains("pepperstone"))
    {
        return Err(
            "reviewed exit requires the designated Pepperstone Live login and full access".into(),
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct Charges {
    swap_cost: f64,
    commission: f64,
}

impl Charges {
    pub fn read(p: &pb::ProtoOaPosition) -> Option<Self> {
        let scale = 10f64.powi(p.money_digits.filter(|d| *d <= 18)? as i32);
        Some(Self {
            swap_cost: -(p.swap.min(0) as f64) / scale,
            commission: (p.commission.unwrap_or(0).unsigned_abs() as f64
                + p.mirroring_commission.unwrap_or(0).unsigned_abs() as f64)
                / scale,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Protection {
    #[serde(skip)]
    ticket: Ticket,
    #[serde(skip)]
    grid: VolumeLimits,
    #[serde(skip)]
    first: f64,
    pub reviewed_at: DateTime<Utc>,
    stop: f64,
    fee_per_unit: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) broker_tp: Option<f64>,
}

impl Protection {
    pub(super) fn cancelled_order(&self) -> Option<i64> {
        self.ticket.0.cancelled_order
    }

    pub(super) fn is_tp2(&self) -> bool {
        self.ticket.is_tp2()
    }

    pub(super) fn account(&self) -> i64 {
        self.ticket.account()
    }

    pub(crate) fn current(&self, account: i64, now: DateTime<Utc>) -> bool {
        account == self.account()
            && self.reviewed_at <= now
            && now < self.reviewed_at + chrono::Duration::minutes(5)
    }

    // Stress the TP1 and residual stop fills separately. The quote already
    // uses the executable side. Reserve negative carry and the larger of
    // observed commission and the recent per-unit estimate on both legs.
    fn covered(&self, first: f64, volume: i64, charges: Charges) -> bool {
        let row = &self.ticket.0;
        let sign = if row.buy { 1. } else { -1. };
        let value = |price: f64| {
            let fill = price * (1. - sign * 3.74 / 10_000.);
            let fx = if matches!(row.symbol.as_str(), "USDCAD" | "USDJPY") {
                fill
            } else {
                1.
            };
            sign * (fill - row.entry_e5 as f64 / 100_000.) / fx / 100.
        };
        let fees = charges
            .commission
            .max(self.fee_per_unit * row.volume as f64 / 100.);
        let realised = value(first) * volume as f64;
        let net = realised + value(self.stop) * (row.volume - volume) as f64
            - 2. * fees
            - charges.swap_cost;
        net.is_finite() && net > 0. && realised > 0.
    }

    pub(super) fn matches(&self, part: &S1Partial, side: Side, p: &pb::ProtoOaPosition) -> bool {
        p.take_profit == self.broker_tp
            && self.broker_tp.is_none_or(|tp| {
                part.volume < part.total && native::beyond(side, self.first, tp, self.grid.digits)
            })
            && self.ticket.instrument_matches(p.trade_data.symbol_id)
            && part.first == self.first
            && part.limits == self.grid
            && self.ticket.matches(
                part.position_id,
                side,
                Some(part.entry),
                part.total,
                p.stop_loss,
            )
            && part.volume <= self.ticket.0.max_close
            && (!self.is_tp2() || (part.volume == part.total && part.first != self.ticket.floor()))
            && self.ticket.favourable(part.first, self.ticket.floor())
            && p.stop_loss
                .is_some_and(|s| self.ticket.favourable(s, self.stop))
            && Charges::read(p).is_some_and(|cost| self.covered(part.first, part.volume, cost))
    }
}

impl Ticket {
    /// A cancelled order can carry a rejected LP deal. Isolate it only
    /// when complete broker history independently proves zero execution.
    /// Every other deal must still pass the original opening-only proof.
    pub fn after_rejected_deal(
        &self,
        order_id: i64,
        deal_id: i64,
        symbol_id: i64,
        orders: &pb::ProtoOaOrderListByPositionIdRes,
        deals: &pb::ProtoOaDealListByPositionIdRes,
    ) -> Option<Self> {
        let mut matching = deals.deal.iter().filter(|d| d.deal_id == deal_id);
        let d = matching.next()?;
        if deal_id <= 0
            || matching.next().is_some()
            || d.order_id != order_id
            || d.position_id != self.position()
            || d.symbol_id != symbol_id
            || d.trade_side != pb::ProtoOaTradeSide::Buy as i32
            || d.volume != self.0.volume
            || d.filled_volume != 0
            || d.execution_price.is_some_and(|p| p != 0.)
            || d.close_position_detail.is_some()
            || !matches!(
                pb::ProtoOaDealStatus::try_from(d.deal_status),
                Ok(pb::ProtoOaDealStatus::Rejected | pb::ProtoOaDealStatus::InternallyRejected)
            )
            || !orders.order.iter().any(|o| {
                o.order_id == order_id
                    && o.order_type == pb::ProtoOaOrderType::Market as i32
                    && o.is_stop_out != Some(true)
            })
        {
            return None;
        }
        let mut rest = deals.clone();
        rest.deal.retain(|x| x.deal_id != deal_id);
        self.after_zero_fill_cancel(order_id, symbol_id, orders, &rest)
    }

    /// One replacement only for the sealed Live ETH short. A cancellation
    /// can follow a partial fill. Match the original broker order and require
    /// complete, consistent order and deal evidence for the same position.
    pub fn after_zero_fill_cancel(
        &self,
        order_id: i64,
        symbol_id: i64,
        orders: &pb::ProtoOaOrderListByPositionIdRes,
        deals: &pb::ProtoOaDealListByPositionIdRes,
    ) -> Option<Self> {
        let r = &self.0;
        if self.account() != LIVE_ACCOUNT
            || self.symbol() != "ETHUSD"
            || r.buy
            || !self.instrument_matches(symbol_id)
            || self.is_tp2()
            || r.cancelled_order.is_some()
            || order_id <= 0
            || orders.ctid_trader_account_id != self.account()
            || deals.ctid_trader_account_id != self.account()
            || orders.has_more
            || deals.has_more
        {
            return None;
        }
        let mut matched = false;
        let mut opening = None;
        for o in &orders.order {
            if o.position_id != Some(r.position) || o.trade_data.symbol_id != symbol_id {
                return None;
            }
            if o.order_id == order_id {
                if matched
                    || o.order_status != pb::ProtoOaOrderStatus::OrderStatusCancelled as i32
                    || o.closing_order != Some(true)
                    || o.executed_volume != Some(0)
                    || o.trade_data.volume != r.volume
                    || o.trade_data.trade_side != pb::ProtoOaTradeSide::Buy as i32
                {
                    return None;
                }
                matched = true;
            } else if o.order_type == pb::ProtoOaOrderType::StopLossTakeProfit as i32 {
                if o.executed_volume.is_some_and(|v| v != 0)
                    || o.order_status == pb::ProtoOaOrderStatus::OrderStatusFilled as i32
                {
                    return None;
                }
            } else {
                // This sealed, minimum-size S1 position has one opening.
                if opening.is_some()
                    || o.order_id <= 0
                    || o.closing_order == Some(true)
                    || o.order_status != pb::ProtoOaOrderStatus::OrderStatusFilled as i32
                    || o.trade_data.trade_side != pb::ProtoOaTradeSide::Sell as i32
                    || o.executed_volume.unwrap_or(o.trade_data.volume) != r.volume
                {
                    return None;
                }
                opening = Some(o.order_id);
            }
        }
        let opening = opening?;
        let mut opened = 0_i64;
        let mut seen = std::collections::HashSet::new();
        for deal in &deals.deal {
            if deal.position_id != r.position
                || deal.symbol_id != symbol_id
                || deal.order_id != opening
                || !matches!(
                    pb::ProtoOaDealStatus::try_from(deal.deal_status),
                    Ok(pb::ProtoOaDealStatus::Filled | pb::ProtoOaDealStatus::PartiallyFilled)
                )
                || deal.close_position_detail.is_some()
                || deal.trade_side != pb::ProtoOaTradeSide::Sell as i32
                || deal.filled_volume <= 0
                || deal.deal_id <= 0
                || !seen.insert(deal.deal_id)
            {
                return None;
            }
            opened = opened.checked_add(deal.filled_volume)?;
        }
        if !matched || opened != r.volume {
            return None;
        }
        let mut ticket = self.clone();
        ticket.0.cancelled_order = Some(order_id);
        Some(ticket)
    }

    fn residual(&self, fill: FirstFill) -> Option<Self> {
        let mut row = self.0.clone();
        if self.account() != ACCOUNT
            || self.is_tp2()
            || !matches!(
                self.symbol(),
                "AUDUSD" | "EURUSD" | "GBPUSD" | "NZDUSD" | "USDCAD" | "USDJPY"
            )
            || row.position != fill.position
            || row.symbol != fill.symbol
            || fill.volume <= 0
            || fill.volume > row.max_close
            || fill.volume >= row.volume
            || fill.price_e5 <= 0
            || fill.price_e5 == row.entry_e5
            || (fill.price_e5 > row.entry_e5) != row.buy
        {
            return None;
        }
        row.prior_volume = Some(fill.volume);
        row.volume -= fill.volume;
        row.max_close = row.volume;
        row.target_e5 = fill.price_e5;
        Some(Self(row, ACCOUNT))
    }

    pub fn is_tp2(&self) -> bool {
        self.0.prior_volume.is_some()
    }

    pub fn prior_matches(&self, opened: i64, closed: i64, fill: f64) -> bool {
        self.account() == ACCOUNT
            && self.0.prior_volume == Some(closed)
            && opened.checked_sub(closed) == Some(self.0.volume)
            && (fill - self.floor()).abs() < 1e-10
    }

    pub fn account(&self) -> i64 {
        self.1
    }
    pub fn instrument_matches(&self, symbol_id: i64) -> bool {
        self.account() == ACCOUNT
            || (self.account() == LIVE_ACCOUNT
                && matches!(
                    (self.symbol(), symbol_id),
                    ("EURUSD", 1) | ("ETHUSD", 10027)
                ))
    }
    pub fn position(&self) -> i64 {
        self.0.position
    }
    pub fn symbol(&self) -> &str {
        &self.0.symbol
    }
    pub fn lot_size(&self) -> i64 {
        self.0.lot_size
    }
    pub fn floor(&self) -> f64 {
        self.0.target_e5 as f64 / 100_000.
    }
    fn favourable(&self, p: f64, bound: f64) -> bool {
        if self.0.buy {
            p >= bound
        } else {
            p <= bound
        }
    }

    pub fn matches(
        &self,
        id: i64,
        side: Side,
        entry: Option<f64>,
        volume: i64,
        stop: Option<f64>,
    ) -> bool {
        id == self.0.position
            && (side == Side::Buy) == self.0.buy
            && entry == Some(self.0.entry_e5 as f64 / 100_000.)
            && volume == self.0.volume
            && stop.is_some_and(|s| {
                s.is_finite() && s > 0. && self.favourable(s, self.0.stop_e5 as f64 / 100_000.)
            })
    }

    /// Use the smallest legal slice at or above the rounded trend fraction
    /// that covers a stop on the remainder. Never exceed the reviewed cap.
    #[allow(clippy::too_many_arguments)]
    pub fn plan(
        &self,
        open_key: &str,
        limits: VolumeLimits,
        first: f64,
        stop: f64,
        fraction: f64,
        reviewed_at: DateTime<Utc>,
        fee_per_unit: f64,
        charges: Charges,
    ) -> Option<S1Partial> {
        let row = &self.0;
        let valid_fraction = if self.is_tp2() {
            fraction == 1. && first != self.floor()
        } else {
            (0.25..=0.75).contains(&fraction)
        };
        let legal =
            |v: i64| v >= limits.min && v % limits.step == 0 && limits.max.is_none_or(|m| v <= m);
        if limits.min <= 0
            || limits.step <= 0
            || !(0..=5).contains(&limits.digits)
            || !legal(row.volume)
            // Both reviewed Live positions are single minimum clips. A
            // changed grid requires a new review, never an implicit split.
            || (self.account() == LIVE_ACCOUNT
                && (limits.min != row.volume || row.max_close != row.volume || row.buy))
            || !fee_per_unit.is_finite()
            || fee_per_unit < 0.
            || !valid_fraction
            || !first.is_finite()
            || first <= 0.
            || !self.favourable(first, self.floor())
            || !stop.is_finite()
            || stop <= 0.
            || !self.favourable(stop, row.stop_e5 as f64 / 100_000.)
            || first == stop
            || !self.favourable(first, stop)
            || reviewed_at.timestamp().rem_euclid(300) != 0
        {
            return None;
        }
        let ticks = first * 10f64.powi(limits.digits);
        if (ticks - ticks.round()).abs() > 1e-6 {
            return None;
        }
        let protection = Protection {
            ticket: self.clone(),
            grid: limits,
            first,
            reviewed_at,
            stop,
            fee_per_unit,
            broker_tp: None,
        };
        let cap = row.max_close / limits.step;
        let wanted = ((row.volume / limits.step) as f64 * fraction).round() as i64;
        let volume = (wanted.min(cap).max(1)..=cap)
            .map(|steps| steps * limits.step)
            .find(|&n| {
                legal(n)
                    && (n == row.volume || legal(row.volume - n))
                    && protection.covered(first, n, charges)
            })?;
        Some(S1Partial {
            open_key: open_key.to_owned(),
            position_id: row.position,
            entry: row.entry_e5 as f64 / 100_000.,
            total: row.volume,
            volume,
            limits,
            first,
            terminal: S1Protection::Reviewed(Box::new(protection)),
        })
    }
}

#[cfg(test)]
mod tests;
