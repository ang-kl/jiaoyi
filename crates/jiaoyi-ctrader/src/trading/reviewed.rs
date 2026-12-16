//! A sealed, account-specific exception for pre-existing trailing-only S1
//! positions. No broker TP may be added, replaced or removed by this path.
use super::{demo_wire::ACCOUNT, pb, S1Partial, S1Protection, Side, VolumeLimits};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// Only the two batch digests go into Git. Account positions, entry prices, volumes,
// protective stops and the reviewed TP1 levels stay in private configuration.
pub const LIVE_ACCOUNT: i64 = 43_002_148;
const LIVE_LOGIN: i64 = 1_251_442;
const LIVE_DIGEST: &str = "109ec11016e6101488810a0a347e69d1e0f6de3fd444f33cd986572d68648367";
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
pub struct Ticket(Row, i64);

pub fn tickets(raw: &str) -> Option<[Ticket; 8]> {
    decode(raw, DIGEST, ACCOUNT)
}

pub fn live_tickets(raw: &str) -> Option<[Ticket; 2]> {
    decode(raw, LIVE_DIGEST, LIVE_ACCOUNT)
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
}

impl Protection {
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
        p.take_profit.is_none()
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
            && self.ticket.favourable(part.first, self.ticket.floor())
            && p.stop_loss
                .is_some_and(|s| self.ticket.favourable(s, self.stop))
            && Charges::read(p).is_some_and(|cost| self.covered(part.first, part.volume, cost))
    }
}

impl Ticket {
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
            grid: limits,
            first,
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
            terminal: S1Protection::Reviewed(protection),
        })
    }
}

#[cfg(test)]
mod tests;
