//! A sealed, account-specific exception for pre-existing trailing-only S1
//! positions. No broker TP may be added, replaced or removed by this path.
use super::{demo_wire::ACCOUNT, pb, S1Partial, S1Protection, Side, VolumeLimits};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// Only this digest goes into Git. Account positions, entry prices, volumes,
// protective stops and the reviewed TP1 levels stay in private configuration.
const DIGEST: &str = "56bccde1f379cc13530d6631188cd69855976c1efc1df3efc799f543c90b96e5";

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
}

/// No public constructor or deserializer. A single modified row invalidates
/// the entire batch. All volumes are cTrader cents of units, never lots.
#[derive(Clone, Debug)]
pub struct Ticket(Row);

pub fn tickets(raw: &str) -> Option<[Ticket; 8]> {
    let raw = raw.trim();
    if format!("{:x}", Sha256::digest(raw.as_bytes())) != DIGEST {
        return None;
    }
    Some(serde_json::from_str::<[Row; 8]>(raw).ok()?.map(Ticket))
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
    pub reviewed_at: DateTime<Utc>,
    stop: f64,
    fee_per_unit: f64,
}

impl Protection {
    pub(crate) fn current(&self, account: i64, now: DateTime<Utc>) -> bool {
        account == ACCOUNT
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
        p.take_profit.is_none()
            && self.ticket.matches(
                part.position_id,
                side,
                Some(part.entry),
                part.total,
                p.stop_loss,
            )
            && part.volume <= self.ticket.0.max_close
            && self.ticket.favourable(part.first, self.ticket.floor())
            && p.stop_loss
                .is_some_and(|s| self.ticket.favourable(s, self.stop))
            && Charges::read(p).is_some_and(|cost| self.covered(part.first, part.volume, cost))
    }
}

impl Ticket {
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
        let legal =
            |v: i64| v >= limits.min && v % limits.step == 0 && limits.max.is_none_or(|m| v <= m);
        if limits.min <= 0
            || limits.step <= 0
            || !(0..=5).contains(&limits.digits)
            || !legal(row.volume)
            || !fee_per_unit.is_finite()
            || fee_per_unit < 0.
            || !(0.25..=0.75).contains(&fraction)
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
            reviewed_at,
            stop,
            fee_per_unit,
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
            terminal: S1Protection::ReviewedDemo(protection),
        })
    }
}

#[cfg(test)]
mod tests;
