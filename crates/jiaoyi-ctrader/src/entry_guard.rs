//! Entry and S1 partial-exit validation immediately before a frame write.
//! Quotes are supplied by the socket reader, independently of strategy work.

use std::time::Duration;

use chrono::{DateTime, Utc};
use jiaoyi_core::strategy3::{band, cost_reserve, targets::Dir};
use tokio::time::Instant;

use crate::trading::Side;

pub const POLICY: &str = "entry-dispatch-v1-2026-11-01";
pub const MAX_QUOTE_AGE: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Default)]
pub struct Quote {
    pub bid: Option<(f64, DateTime<Utc>)>,
    pub ask: Option<(f64, DateTime<Utc>)>,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // Keep the bounded proof together on the rare entry path.
pub enum Signal {
    /// Close only. The side is the held position's direction.
    S1Partial(crate::trading::S1Partial),
    /// A terminal protection amendment only. No entry or market close.
    S1Native(crate::trading::reviewed::NativeTarget),
    /// Broker-native pending ticket for the designated demo account. Prices
    /// are fixed at approval, in units of 1/100000 of the quoted price.
    DemoPending {
        entry: i64,
        sl: i64,
        tp1: i64,
        is_stop: bool,
        calendar: crate::market_hours::ContractCalendar,
        margin: crate::margin::CachedGuard,
    },
    OpeningRange {
        setup: jiaoyi_core::opening_range::Setup,
        peer_id: Option<i64>,
        book: crate::trading::S3BookProof,
        margin: Option<crate::margin::CachedGuard>,
        calendar: Option<crate::market_hours::ContractCalendar>,
    },
    Trend {
        level: f64,
    },
    Mark {
        band: band::Band,
    },
    Pullback {
        origin: f64,
        level: f64,
        planned_entry: f64,
        price_digits: i32,
        peer: Option<(i64, f64)>,
    },
    /// Owner №18,392: a strict touch has occurred, and risk was reserved
    /// beforehand for the worst executable price inside the 10% bounce band.
    PullbackBounded {
        origin: f64,
        level: f64,
        impulse_range: f64,
        admitted_entry: f64,
        price_digits: i32,
        peer: Option<(i64, f64)>,
        trigger_quote: Quote,
        margin: Option<crate::margin::CachedGuard>,
        calendar: crate::market_hours::ContractCalendar,
    },
    /// Owner №18,407: causal zone touch followed by a confirmed turn.
    /// Historical bounded-touch guards retain their original semantics.
    PullbackConfirmed {
        origin: f64,
        level: f64,
        impulse_range: f64,
        admitted_entry: f64,
        price_digits: i32,
        peer: Option<(i64, f64)>,
        accounted_book: Option<crate::trading::S3BookProof>,
        proof: jiaoyi_core::strategy3::macro_pullback::TurnProof,
        margin: Option<crate::margin::CachedGuard>,
        calendar: Option<crate::market_hours::ContractCalendar>,
    },
}

/// Prepared spread/commission and the registered slippage formula. A live
/// spread is deliberately not substituted for the registered spread input.
#[derive(Debug, Clone)]
pub struct Cost {
    pub prepared_spread: f64,
    pub commission_round_trip: f64,
    pub slippage_bps_per_side: f64,
    pub original_r: f64,
}

#[derive(Debug, Clone)]
pub struct EntryGuard {
    pub connection_generation: u64,
    pub account_id: i64,
    pub symbol_id: i64,
    pub side: Side,
    pub signal: Signal,
    pub cost: Option<Cost>,
    pub expires: Instant,
    /// Any account execution received during the pre-entry awaits invalidates
    /// the admission snapshot; the next allowed decision reconciles anew.
    pub account_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, serde::Serialize)]
#[error("{code}: {reason}")]
pub struct GuardRefusal {
    pub code: &'static str,
    pub reason: &'static str,
    /// Captured synchronously from the exact reader snapshot used by the guard.
    pub evidence: serde_json::Value,
}

fn validate_pending_prices(
    side: Side,
    is_stop: bool,
    entry: i64,
    sl: i64,
    tp1: i64,
    quote: (i64, i64),
) -> Result<(), &'static str> {
    let (bid, ask) = quote;
    if sl <= 0 || tp1 <= 0 || entry <= 0 || bid <= 0 || bid > ask {
        return Err("invalid pending price geometry");
    }
    let (bracket_valid, protections_clear, trigger_clear) = match side {
        Side::Buy => (
            sl < entry && entry < tp1,
            sl < bid && bid < tp1,
            if is_stop { ask < entry } else { ask > entry },
        ),
        Side::Sell => (
            tp1 < entry && entry < sl,
            tp1 < ask && ask < sl,
            if is_stop { bid > entry } else { bid < entry },
        ),
    };
    if !bracket_valid {
        return Err("pending stop or first target is on the wrong side of entry");
    }
    if !protections_clear {
        return Err("current exit quote reached the stop or first target");
    }
    if !trigger_clear {
        return Err("current entry quote reached or crossed the pending price");
    }
    Ok(())
}

impl EntryGuard {
    pub(crate) fn snapshot(
        &self,
        quote: Option<&Quote>,
        account_revision: u64,
        now: DateTime<Utc>,
        monotonic_now: Instant,
    ) -> serde_json::Value {
        let side = |q: Option<(f64, DateTime<Utc>)>| {
            q.map(|(price, received_at)| {
                serde_json::json!({
                    "price": price, "received_at": received_at,
                    "receipt_age_ms": now.signed_duration_since(received_at).num_milliseconds(),
                })
            })
        };
        let mut snapshot = serde_json::json!({
            "policy": POLICY, "account_id": self.account_id, "symbol_id": self.symbol_id,
            "selected_side": self.side, "checked_at": now,
            "bid": quote.and_then(|q| side(q.bid)), "ask": quote.and_then(|q| side(q.ask)),
            "account_revision": account_revision, "expected_account_revision": self.account_revision,
            "expected_connection_generation": self.connection_generation,
            "deadline_elapsed": monotonic_now >= self.expires,
            "remaining_dispatch_ms": self.expires.saturating_duration_since(monotonic_now).as_millis(),
            "max_quote_age_ms": MAX_QUOTE_AGE.as_millis(),
            "broker_calendar_symbol_id": match &self.signal {
                Signal::PullbackBounded { calendar, .. } | Signal::DemoPending { calendar, .. } => Some(calendar.symbol_id),
                Signal::PullbackConfirmed { calendar, .. } | Signal::OpeningRange { calendar, .. } => calendar.as_ref().map(|c|c.symbol_id),
                _ => None,
            },
            "pullback_admitted_price": match &self.signal {
                Signal::Pullback { planned_entry, price_digits, .. } => Some(serde_json::json!({"price":planned_entry,"digits":price_digits})),
                Signal::PullbackBounded { admitted_entry, price_digits, origin, level, impulse_range, trigger_quote, .. } => Some(serde_json::json!({
                    "price":admitted_entry,"digits":price_digits,"bounded":true,
                    "origin":origin,"level":level,"impulse_range":impulse_range,
                    "bounce_fraction":jiaoyi_core::strategy3::macro_pullback::BOUNCE_FRACTION,
                    "trigger_bid":side(trigger_quote.bid),"trigger_ask":side(trigger_quote.ask)
                })),
                Signal::PullbackConfirmed { admitted_entry, price_digits, proof, .. } => Some(serde_json::json!({
                    "price":admitted_entry,"digits":price_digits,"confirmed_turn":proof,
                    "policy":"s3_macro_pullback_owner_18409_v1","peer_min_signed_bps":24.0
                })),
                _ => None,
            },
        });
        if let Signal::S1Partial(plan) = &self.signal {
            snapshot["s1_partial"] = serde_json::json!(plan);
        }
        if let Signal::S1Native(target) = &self.signal {
            snapshot["s1_native"] = serde_json::json!(target);
        }
        if let Signal::DemoPending {
            entry,
            sl,
            tp1,
            is_stop,
            ..
        } = &self.signal
        {
            snapshot["demo_pending"] = serde_json::json!({
                "entry_ticks": entry, "stop_ticks": sl, "tp1_ticks": tp1, "is_stop": is_stop
            });
        }
        if matches!(self.signal, Signal::OpeningRange { .. }) {
            snapshot["orb_crossing_to_check_ms"] =
                crate::trading::orb::elapsed_ms_at(monotonic_now).into();
            snapshot["orb_max_quote_age_ms"] = jiaoyi_core::opening_range::MAX_AGE_MS.into();
        }
        snapshot
    }

    pub(crate) fn refusal(
        &self,
        code: &'static str,
        reason: &'static str,
        quote: Option<&Quote>,
        account_revision: u64,
        now: DateTime<Utc>,
        monotonic_now: Instant,
    ) -> GuardRefusal {
        GuardRefusal {
            code,
            reason,
            evidence: self.snapshot(quote, account_revision, now, monotonic_now),
        }
    }

    pub fn validate(
        &self,
        quote: Option<&Quote>,
        account_revision: u64,
        now: DateTime<Utc>,
        monotonic_now: Instant,
    ) -> Result<(), GuardRefusal> {
        let fail =
            |code, reason| self.refusal(code, reason, quote, account_revision, now, monotonic_now);
        if monotonic_now >= self.expires {
            return Err(fail("ENTRY_EXPIRED", "entry dispatch deadline elapsed"));
        }
        if account_revision != self.account_revision {
            return Err(fail(
                "ENTRY_ACCOUNT_CHANGED",
                "account execution changed during admission",
            ));
        }
        let calendar = match &self.signal {
            Signal::OpeningRange {
                calendar: Some(calendar),
                ..
            }
            | Signal::PullbackBounded { calendar, .. }
            | Signal::DemoPending { calendar, .. } => Some(calendar),
            Signal::PullbackConfirmed {
                calendar: Some(calendar),
                ..
            } => Some(calendar),
            Signal::OpeningRange { calendar: None, .. }
            | Signal::PullbackConfirmed { calendar: None, .. } => {
                return Err(fail(
                    "ENTRY_BROKER_CALENDAR_UNKNOWN",
                    "confirmed entry requires broker calendar evidence",
                ))
            }
            _ => None,
        };
        if let Some(calendar) = calendar {
            if calendar.symbol_id != self.symbol_id {
                return Err(fail(
                    "ENTRY_BROKER_CALENDAR_MISMATCH",
                    "broker calendar does not belong to this entry symbol",
                ));
            }
            calendar
                .validate(now, self.side)
                .map_err(|error| fail(error.code, error.reason))?;
        }
        let current = |value: Option<(f64, DateTime<Utc>)>| {
            value
                .filter(|(p, at)| {
                    p.is_finite()
                        && *p > 0.0
                        && *at <= now
                        && now
                            .signed_duration_since(*at)
                            .to_std()
                            .is_ok_and(|age| age <= MAX_QUOTE_AGE)
                })
                .map(|(p, _)| p)
        };
        let (Some(bid), Some(ask)) = (
            quote.and_then(|q| current(q.bid)),
            quote.and_then(|q| current(q.ask)),
        ) else {
            return Err(fail(
                "ENTRY_QUOTE_UNKNOWN",
                "fresh two-sided quote unavailable",
            ));
        };
        if bid > ask {
            return Err(fail("ENTRY_QUOTE_UNKNOWN", "quote is crossed"));
        }
        if let Signal::PullbackBounded {
            origin,
            level,
            trigger_quote,
            ..
        } = &self.signal
        {
            // A relaxed final bound must never manufacture the first retest.
            // Preserve both source-leg times, not just the later callback time.
            let touched_leg = |leg: Option<(f64, DateTime<Utc>)>| {
                leg.filter(|(price, at)| {
                    price.is_finite()
                        && *price > 0.0
                        && *at <= now
                        && now.signed_duration_since(*at).num_milliseconds() <= 5_000
                })
                .map(|(price, _)| price)
            };
            let touched = match (
                touched_leg(trigger_quote.bid),
                touched_leg(trigger_quote.ask),
            ) {
                (Some(tb), Some(ta)) => jiaoyi_core::strategy3::macro_pullback::retest(
                    self.side == Side::Buy,
                    *origin,
                    *level,
                    tb,
                    ta,
                ),
                _ => false,
            };
            if !touched {
                return Err(fail(
                    "ENTRY_TOUCH_UNVERIFIED",
                    "bounded dispatch requires a fresh strict pullback touch",
                ));
            }
        }
        if let Signal::PullbackConfirmed {
            origin,
            level,
            impulse_range,
            proof,
            ..
        } = &self.signal
        {
            let range = (proof.extreme - proof.origin).abs();
            let same = |a: f64, b: f64| {
                a.is_finite()
                    && b.is_finite()
                    && (a - b).abs() <= 1e-10 * a.abs().max(b.abs()).max(1.0)
            };
            if proof.long != (self.side == Side::Buy)
                || !same(*origin, proof.origin)
                || !same(*level, proof.origin + 0.5 * (proof.extreme - proof.origin))
                || !same(*impulse_range, range)
                || proof.confirmed_at > now
                || now
                    .signed_duration_since(proof.confirmed_at)
                    .num_milliseconds()
                    > 5_000
                || !jiaoyi_core::strategy3::macro_pullback::confirmed_retest(proof, bid, ask, now)
            {
                return Err(fail(
                    "ENTRY_TURN_UNVERIFIED",
                    "fresh causal touch-then-turn proof or final retracement zone is invalid",
                ));
            }
        }
        let side = match &self.signal {
            Signal::S1Native(target) => {
                if !quote
                    .and_then(|q| q.bid.zip(q.ask))
                    .is_some_and(|(b, a)| target.current(self.account_id, now, b.1.min(a.1)))
                    || !target.clear(self.side, bid, ask)
                {
                    return Err(fail(
                        "S1_NATIVE_TP_INVALID",
                        "expired review, crossed protection or insufficient target distance",
                    ));
                }
                Some(self.side)
            }
            Signal::S1Partial(p) => {
                if let crate::trading::S1Protection::Reviewed(plan) = &p.terminal {
                    if !plan.current(self.account_id, now)
                        || !quote.and_then(|q| q.bid.zip(q.ask)).is_some_and(|(b, a)| {
                            b.1 >= plan.reviewed_at && a.1 >= plan.reviewed_at
                        })
                    {
                        return Err(fail(
                            if p.is_tp2() {
                                "S1_TP2_REVIEW_EXPIRED"
                            } else {
                                "S1_TP1_REVIEW_EXPIRED"
                            },
                            "wrong account, stale review or quote predating the five-minute window",
                        ));
                    }
                }
                p.in_range(self.side, bid, ask).then_some(self.side)
            }
            Signal::DemoPending {
                entry,
                sl,
                tp1,
                is_stop,
                margin,
                ..
            } => {
                if self.account_id != 46_130_058 || margin.account_id != self.account_id {
                    return Err(fail(
                        "ENTRY_DEMO_ACCOUNT_MISMATCH",
                        "pending ticket requires its designated demo account",
                    ));
                }
                let native = |price| jiaoyi_core::strategy3::targets::price_ticks(price, 5);
                let quote = native(bid).zip(native(ask)).ok_or_else(|| {
                    fail("ENTRY_QUOTE_UNKNOWN", "invalid pending execution quote")
                })?;
                validate_pending_prices(self.side, *is_stop, *entry, *sl, *tp1, quote)
                    .map_err(|reason| fail("ENTRY_DEMO_PENDING_INVALID", reason))?;
                Some(self.side)
            }
            Signal::OpeningRange { setup, margin, .. } => {
                let fresh = quote.is_some_and(|q| {
                    [q.bid, q.ask].iter().all(|leg| {
                        leg.is_some_and(|(_, at)| {
                            (now - at).num_milliseconds() <= jiaoyi_core::opening_range::MAX_AGE_MS
                        })
                    })
                });
                let native = |price| jiaoyi_core::strategy3::targets::price_ticks(price, 5);
                let refused = |reason| fail("ENTRY_SIGNAL_CHANGED", reason);
                if !fresh {
                    return Err(refused("orb_quote_stale"));
                }
                let (bid, ask) = native(bid)
                    .zip(native(ask))
                    .ok_or_else(|| refused("invalid_execution_quote"))?;
                setup.execution_price(bid, ask).map_err(refused)?;
                if margin.is_none() {
                    return Err(refused("orb_margin_proof_missing"));
                }
                if self.cost.is_none() {
                    return Err(refused("orb_cost_proof_missing"));
                }
                if (self.side == Side::Buy)
                    != (setup.side == jiaoyi_core::strategy3::targets::Dir::Buy)
                {
                    return Err(refused("orb_side_mismatch"));
                }
                Some(self.side)
            }
            Signal::Trend { level } if level.is_finite() && *level > 0.0 => match self.side {
                Side::Buy => (ask >= *level).then_some(Side::Buy),
                Side::Sell => (bid <= *level).then_some(Side::Sell),
            },
            Signal::Trend { .. } => None,
            Signal::Mark { band } => {
                band::mark_decision(band, Some(bid), Some(ask)).map(|d| match d {
                    Dir::Buy => Side::Buy,
                    Dir::Sell => Side::Sell,
                })
            }
            Signal::Pullback { origin, level, .. } => {
                jiaoyi_core::strategy3::macro_pullback::retest(
                    self.side == Side::Buy,
                    *origin,
                    *level,
                    bid,
                    ask,
                )
                .then_some(self.side)
            }
            Signal::PullbackBounded {
                origin,
                level,
                impulse_range,
                ..
            } => jiaoyi_core::strategy3::macro_pullback::dispatch_retest(
                self.side == Side::Buy,
                *origin,
                *level,
                *impulse_range,
                bid,
                ask,
            )
            .then_some(self.side),
            Signal::PullbackConfirmed { proof, .. } => {
                jiaoyi_core::strategy3::macro_pullback::confirmed_retest(proof, bid, ask, now)
                    .then_some(self.side)
            }
        };
        if side != Some(self.side) {
            return Err(fail(
                "ENTRY_SIGNAL_CHANGED",
                "original selected side is no longer supported",
            ));
        }
        if let Signal::Pullback {
            planned_entry,
            price_digits,
            ..
        } = &self.signal
        {
            // Structural R and risk sizing used this price before admission.
            // Re-scaling a moved entry here would bypass those account checks.
            let executable = if self.side == Side::Buy { ask } else { bid };
            let planned =
                jiaoyi_core::strategy3::targets::price_ticks(*planned_entry, *price_digits)
                    .filter(|n| *n > 0);
            let current = jiaoyi_core::strategy3::targets::price_ticks(executable, *price_digits)
                .filter(|n| *n > 0);
            if planned.is_none() || current != planned {
                return Err(fail(
                    "ENTRY_PULLBACK_PRICE_CHANGED",
                    "pullback executable price differs from admitted structural geometry",
                ));
            }
        }
        if let Signal::PullbackBounded {
            admitted_entry,
            price_digits,
            ..
        }
        | Signal::PullbackConfirmed {
            admitted_entry,
            price_digits,
            ..
        } = &self.signal
        {
            let executable = if self.side == Side::Buy { ask } else { bid };
            let bound =
                jiaoyi_core::strategy3::targets::price_ticks(*admitted_entry, *price_digits)
                    .filter(|n| *n > 0);
            let current = jiaoyi_core::strategy3::targets::price_ticks(executable, *price_digits)
                .filter(|n| *n > 0);
            // Rounding a genuinely off-grid quote down must not admit a fill
            // beyond the funded bound. Only float residue on a native tick is
            // tolerated here.
            let scale = 10_f64.powi(*price_digits);
            let on_grid = (executable * scale - (executable * scale).round()).abs() <= 1e-6
                && (*admitted_entry * scale - (*admitted_entry * scale).round()).abs() <= 1e-6;
            let inside = on_grid
                && matches!((current, bound), (Some(c),Some(b)) if
                (self.side == Side::Buy && c <= b) || (self.side == Side::Sell && c >= b));
            if !inside {
                return Err(fail(
                    "ENTRY_PULLBACK_BOUND_EXCEEDED",
                    "executable price exceeds the funded structural bound",
                ));
            }
        }
        if let Some(c) = &self.cost {
            let price = if self.side == Side::Buy { ask } else { bid };
            let cost = cost_reserve(
                if matches!(
                    self.signal,
                    Signal::OpeningRange { .. }
                        | Signal::Pullback { .. }
                        | Signal::PullbackBounded { .. }
                        | Signal::PullbackConfirmed { .. }
                ) {
                    c.prepared_spread.max(ask - bid)
                } else {
                    c.prepared_spread
                },
                c.commission_round_trip,
                c.slippage_bps_per_side,
                price,
            )
            .map_err(|_| fail("ENTRY_COST_UNKNOWN", "registered cost inputs invalid"))?;
            if !c.original_r.is_finite() || c.original_r <= 0.0 || !cost.total.is_finite() {
                return Err(fail("ENTRY_COST_UNKNOWN", "registered risk/cost invalid"));
            }
            if cost.total >= c.original_r {
                return Err(fail(
                    "ENTRY_COST_GE_R",
                    "registered cost reserve is at least original R",
                ));
            }
        }
        Ok(())
    }

    /// Legacy peers remain optional. The18407 policy requires a fresh peer
    /// holding at least24 signed basis points from its recorded session origin.
    pub(crate) fn validate_peer(
        &self,
        peer: Option<&Quote>,
        now: DateTime<Utc>,
    ) -> Result<serde_json::Value, GuardRefusal> {
        let mandatory = matches!(self.signal, Signal::PullbackConfirmed { .. });
        let refusal = |code, reason, evidence| GuardRefusal {
            code,
            reason,
            evidence,
        };
        let peer_ref = match &self.signal {
            Signal::Pullback { peer, .. }
            | Signal::PullbackBounded { peer, .. }
            | Signal::PullbackConfirmed { peer, .. } => peer,
            _ => return Ok(serde_json::json!({"status":"not_available"})),
        };
        let Some((id, origin)) = peer_ref else {
            if mandatory {
                return Err(refusal(
                    "ENTRY_PEER_HOLD_UNVERIFIED",
                    "confirmed pullback requires a peer reference",
                    serde_json::json!({"status":"not_available"}),
                ));
            }
            return Ok(serde_json::json!({"status":"not_available"}));
        };
        if mandatory && *id == self.symbol_id {
            return Err(refusal(
                "ENTRY_PEER_HOLD_UNVERIFIED",
                "peer cannot be the entry symbol",
                serde_json::json!({"symbol_id":id}),
            ));
        }
        let fresh = |q: Option<(f64, DateTime<Utc>)>| {
            q.filter(|(p, t)| {
                p.is_finite()
                    && *p > 0.0
                    && *t <= now
                    && now
                        .signed_duration_since(*t)
                        .to_std()
                        .is_ok_and(|d| d <= MAX_QUOTE_AGE)
            })
        };
        let (Some((bid, bt)), Some((ask, at))) = (
            peer.and_then(|q| fresh(q.bid)),
            peer.and_then(|q| fresh(q.ask)),
        ) else {
            if mandatory {
                return Err(refusal(
                    "ENTRY_PEER_HOLD_UNVERIFIED",
                    "confirmed pullback requires fresh two-sided peer quotes",
                    serde_json::json!({"status":"unavailable_or_stale","symbol_id":id}),
                ));
            }
            return Ok(serde_json::json!({"status":"unavailable_or_stale","symbol_id":id}));
        };
        let sign = if self.side == Side::Buy { 1.0 } else { -1.0 };
        let detail = serde_json::json!({"symbol_id":id,"origin":origin,"bid":bid,"ask":ask,"bid_at":bt,"ask_at":at,"checked_at":now});
        if !origin.is_finite()
            || *origin <= 0.0
            || bid > ask
            || (bid + (ask - bid) / 2.0 - origin) * sign < 0.0
        {
            return Err(GuardRefusal {
                code: "ENTRY_PEER_CONFLICT",
                reason: "fresh peer opposes the selected impulse",
                evidence: detail,
            });
        }
        let signed_bps = ((bid + (ask - bid) / 2.0) / origin - 1.0) * sign * 10_000.0;
        if mandatory && (!signed_bps.is_finite() || signed_bps + 1e-8 < 24.0) {
            return Err(refusal(
                "ENTRY_PEER_HOLD_BELOW_24BPS",
                "peer no longer holds 24 basis points in the impulse direction",
                serde_json::json!({"peer":detail,"signed_bps":signed_bps,"minimum_bps":24.0}),
            ));
        }
        Ok(detail)
    }

    /// Applied under the account admission lock against the broker book that
    /// produced this generation/revision/epoch-bound preparation snapshot.
    pub(crate) fn validate_pair_occupancy(
        &self,
        book: &crate::trading::PairBook,
    ) -> Result<bool, &'static str> {
        if let Signal::PullbackConfirmed {
            peer,
            accounted_book,
            ..
        } = &self.signal
        {
            let Some((peer_id, _)) = peer else {
                return Err("pair_risk_reservation_unknown");
            };
            if *peer_id == self.symbol_id {
                return Err("pair_risk_reservation_unknown");
            }
            if book.metals_peer.is_some_and(|id| id != *peer_id) {
                return Err("pair_risk_reservation_unknown");
            }
            if book.occupied.contains(peer_id) {
                if book.external.contains(peer_id) {
                    return Err(crate::trading::EXTERNAL_PAIR_ENTRY_BLOCK);
                }
                if let Some(expected) = &book.accounted_book {
                    return if accounted_book.as_ref() == Some(expected) {
                        Ok(true)
                    } else {
                        Err("pair_risk_reservation_account_changed")
                    };
                }
                return Err("pair_risk_reservation_active");
            }
            if accounted_book.is_some() {
                return Err("pair_risk_reservation_account_changed");
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_pending_uses_entry_side_and_rejects_touch_or_crossing() {
        let cases = [
            // Ask executes buys and bid executes sells, including with entry inside the spread.
            (Side::Buy, false, (99, 101), (99, 100), (98, 99)),
            (Side::Buy, true, (98, 99), (98, 100), (99, 101)),
            (Side::Sell, false, (99, 101), (100, 101), (101, 102)),
            (Side::Sell, true, (101, 102), (100, 101), (99, 101)),
        ];
        for (side, stop, clear, touch, crossed) in cases {
            let (sl, tp1) = if side == Side::Buy {
                (90, 110)
            } else {
                (110, 90)
            };
            let check = |q| validate_pending_prices(side, stop, 100, sl, tp1, q);
            assert!(check(clear).is_ok());
            assert!(check(touch).is_err());
            assert!(check(crossed).is_err());
        }
    }

    #[test]
    fn demo_pending_checks_stop_and_first_target_on_exit_side() {
        for (side, stop, sl, tp1, quote) in [
            (Side::Buy, true, 90, 110, (90, 91)),
            (Side::Buy, false, 90, 110, (110, 111)),
            (Side::Sell, true, 110, 90, (109, 110)),
            (Side::Sell, false, 110, 90, (89, 90)),
        ] {
            assert_eq!(
                validate_pending_prices(side, stop, 100, sl, tp1, quote),
                Err("current exit quote reached the stop or first target")
            );
        }
        assert!(validate_pending_prices(Side::Buy, true, 100, 105, 110, (95, 96)).is_err());
        assert!(validate_pending_prices(Side::Sell, true, 100, 110, 99, (103, 102)).is_err());
    }

    fn calendar_symbol() -> crate::messages::ProtoOaSymbol {
        crate::messages::ProtoOaSymbol {
            symbol_id: 9,
            schedule_time_zone: Some("UTC".into()),
            schedule: vec![crate::messages::ProtoOaInterval {
                start_second: 0,
                end_second: 7 * 86400,
            }],
            enable_short_selling: Some(true),
            ..Default::default()
        }
    }

    fn calendar() -> crate::market_hours::ContractCalendar {
        crate::market_hours::ContractCalendar::from_symbol(&calendar_symbol()).unwrap()
    }

    fn guard() -> EntryGuard {
        EntryGuard {
            connection_generation: 1,
            account_id: 7,
            symbol_id: 9,
            side: Side::Buy,
            signal: Signal::Trend { level: 100.0 },
            cost: None,
            expires: Instant::now() + Duration::from_secs(5),
            account_revision: 0,
        }
    }

    #[test]
    fn s1_partial_requires_fresh_executable_side_and_yields_at_terminal_target() {
        use crate::trading::{S1Partial, VolumeLimits};
        let now = Utc::now();
        let at = Instant::now();
        let test = |side, bid, ask, age, rev| {
            let mut g = guard();
            g.side = side;
            let (first, terminal) = match side {
                Side::Buy => (101., 102.),
                Side::Sell => (99., 98.),
            };
            g.signal = Signal::S1Partial(S1Partial {
                open_key: "s1:example".into(),
                position_id: 1,
                entry: 100.,
                total: 2,
                volume: 1,
                limits: VolumeLimits {
                    min: 1,
                    step: 1,
                    max: None,
                    digits: 2,
                },
                first,
                terminal: crate::trading::S1Protection::Broker(terminal),
            });
            let q = Quote {
                bid: Some((bid, now)),
                ask: Some((ask, now - chrono::Duration::seconds(age))),
            };
            g.validate(Some(&q), rev, now, at).is_ok()
        };
        assert!(test(Side::Buy, 101., 101.1, 0, 0));
        assert!(test(Side::Sell, 98.9, 99., 0, 0));
        assert!(!test(Side::Buy, 100.9, 101., 0, 0));
        assert!(!test(Side::Sell, 99., 99.1, 0, 0));
        assert!(!test(Side::Buy, 102., 102.1, 0, 0));
        assert!(!test(Side::Sell, 97.9, 98., 0, 0));
        assert!(!test(Side::Buy, 101., 101.1, 7, 0));
        assert!(!test(Side::Buy, 101., 101.1, 0, 1));
        assert!(!test(Side::Buy, 101., 100.9, 0, 0));
    }

    #[tokio::test]
    async fn orb_writer_explains_archived_nas100_reversal_and_distinguishes_staleness() {
        use jiaoyi_core::opening_range::{self as orb, RangeLength};
        // NAS100.csv, 2026-11-05: sell crossing then first executable quote 200 ms later.
        let trigger = DateTime::from_timestamp_millis(1793889375648).unwrap();
        let session = orb::window("NAS100", trigger, RangeLength::Five).unwrap();
        let setup = orb::breakout_setup(
            Dir::Sell,
            2785090000,
            2810280000,
            orb::Quote {
                bid: 2784920000,
                ask: 2785030000,
                bid_ms: trigger.timestamp_millis(),
                ask_ms: trigger.timestamp_millis(),
            },
            1,
            session,
        )
        .unwrap();
        let start = Instant::now();
        let checked = start + Duration::from_millis(200);
        let now = trigger + chrono::Duration::milliseconds(200);
        let mut g = guard();
        g.side = Side::Sell;
        g.signal = Signal::OpeningRange {
            setup,
            peer_id: None,
            book: crate::trading::S3BookProof::new(&[], &[]),
            margin: None,
            calendar: Some(calendar()),
        };
        let q = Quote {
            bid: Some((27851.1, now)),
            ask: Some((27852.2, now)),
        };
        let refusal = crate::trading::orb::timed(
            7,
            "NAS100",
            start,
            Some(start),
            Duration::from_secs(2),
            async { Ok::<_, ()>(Ok(g.validate(Some(&q), 0, now, checked).unwrap_err())) },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(refusal.code, "ENTRY_SIGNAL_CHANGED");
        assert_eq!(refusal.reason, "back_inside_range");
        assert_eq!(refusal.evidence["orb_crossing_to_check_ms"], 200);
        assert_eq!(refusal.evidence["ask"]["receipt_age_ms"], 0);
        let stale = g
            .validate(
                Some(&q),
                0,
                now + chrono::Duration::milliseconds(2001),
                checked,
            )
            .unwrap_err();
        assert_eq!(stale.reason, "orb_quote_stale");
        let outside = Quote {
            bid: Some((27849.2, now)),
            ask: Some((27850.3, now)),
        };
        assert_eq!(
            g.validate(Some(&outside), 0, now, checked)
                .unwrap_err()
                .reason,
            "orb_margin_proof_missing"
        );
    }

    #[test]
    fn rejects_stale_crossed_changed_and_expired_but_preserves_valid_side() {
        let now = Utc::now();
        let good = Quote {
            bid: Some((101.0, now)),
            ask: Some((102.0, now)),
        };
        let g = guard();
        assert!(g.validate(Some(&good), 0, now, Instant::now()).is_ok());
        assert_eq!(
            g.validate(Some(&good), 1, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_ACCOUNT_CHANGED"
        );
        assert_eq!(
            g.validate(Some(&good), 0, now, g.expires).unwrap_err().code,
            "ENTRY_EXPIRED"
        );
        assert_eq!(
            g.validate(
                Some(&good),
                0,
                now + chrono::Duration::seconds(7),
                Instant::now()
            )
            .unwrap_err()
            .code,
            "ENTRY_QUOTE_UNKNOWN"
        );
        let crossed = Quote {
            bid: Some((103.0, now)),
            ..good.clone()
        };
        assert_eq!(
            g.validate(Some(&crossed), 0, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_QUOTE_UNKNOWN"
        );
        let wrong = Quote {
            bid: Some((98.0, now)),
            ask: Some((99.0, now)),
        };
        assert_eq!(
            g.validate(Some(&wrong), 0, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_SIGNAL_CHANGED"
        );
    }

    #[test]
    fn mark_uses_midpoint_and_prepared_cost_without_turning_expiry_into_cost_veto() {
        let now = Utc::now();
        let mut g = guard();
        g.signal = Signal::Mark {
            band: band::Band {
                open: 100.0,
                sigma: 0.02,
                lower: 98.0,
                upper: 102.0,
                half_width: 2.0,
                minutes: 30.0,
            },
        };
        let quote = Quote {
            bid: Some((101.0, now)),
            ask: Some((103.0, now)),
        };
        assert_eq!(
            g.validate(Some(&quote), 0, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_SIGNAL_CHANGED"
        );
        let quote = Quote {
            bid: Some((103.0, now)),
            ask: Some((104.0, now)),
        };
        g.cost = Some(Cost {
            prepared_spread: 0.1,
            commission_round_trip: 0.0,
            slippage_bps_per_side: 0.0,
            original_r: 0.5,
        });
        assert!(
            g.validate(Some(&quote), 0, now, Instant::now()).is_ok(),
            "current spread 1 is not the prepared spread 0.1"
        );
        g.cost.as_mut().unwrap().original_r = 0.1;
        assert_eq!(
            g.validate(Some(&quote), 0, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_COST_GE_R"
        );
        assert_eq!(
            g.validate(Some(&quote), 0, now, g.expires)
                .unwrap_err()
                .code,
            "ENTRY_EXPIRED"
        );
    }
    #[test]
    fn pullback_cost_guard_reprices_widened_current_spread() {
        let now = Utc::now();
        let mut g = guard();
        g.side = Side::Buy;
        g.signal = Signal::Pullback {
            origin: 100.0,
            level: 100.5,
            planned_entry: 100.51,
            price_digits: 2,
            peer: None,
        };
        g.cost = Some(Cost {
            prepared_spread: 0.02,
            commission_round_trip: 0.0,
            slippage_bps_per_side: 3.74,
            original_r: 0.2,
        });
        let narrow = Quote {
            bid: Some((100.49, now)),
            ask: Some((100.51, now)),
        };
        assert!(g.validate(Some(&narrow), 0, now, Instant::now()).is_ok());
        // Same ask and a valid midpoint retest; widening alone breaches C<R.
        let wide = Quote {
            bid: Some((100.3, now)),
            ask: Some((100.51, now)),
        };
        assert_eq!(
            g.validate(Some(&wide), 0, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_COST_GE_R"
        );
    }

    #[test]
    fn pullback_writer_guard_refuses_peak_and_invalidated_origin() {
        let now = Utc::now();
        for side in [Side::Buy, Side::Sell] {
            let sign = if side == Side::Buy { 1.0 } else { -1.0 };
            let mut g = guard();
            g.side = side;
            g.signal = Signal::Pullback {
                origin: 100.0,
                level: 100.0 + sign * 0.5,
                planned_entry: 100.0 + sign * 0.51,
                price_digits: 2,
                peer: None,
            };
            let q = |mid| Quote {
                bid: Some((mid - 0.01, now)),
                ask: Some((mid + 0.01, now)),
            };
            assert_eq!(
                g.validate(Some(&q(100.0 + sign)), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_SIGNAL_CHANGED"
            );
            assert!(g
                .validate(Some(&q(100.0 + sign * 0.5)), 0, now, Instant::now())
                .is_ok());
            // The midpoint remains inside the retest, but the stored R/size
            // no longer describes this executable entry. It must be refused.
            assert_eq!(
                g.validate(Some(&q(100.0 + sign * 0.4)), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_PULLBACK_PRICE_CHANGED"
            );
            assert_eq!(
                g.validate(Some(&q(100.0)), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_SIGNAL_CHANGED"
            );
            assert_eq!(
                g.validate(Some(&q(100.0 - sign * 0.1)), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_SIGNAL_CHANGED"
            );
        }
    }
    #[test]
    fn bounded_pullback_requires_strict_touch_and_keeps_expiry_revision_and_origin_guards() {
        let now = Utc::now();
        for side in [Side::Buy, Side::Sell] {
            let sign = if side == Side::Buy { 1.0 } else { -1.0 };
            let q = |mid, at| Quote {
                bid: Some((mid - 0.01, at)),
                ask: Some((mid + 0.01, at)),
            };
            let mut g = guard();
            g.side = side;
            g.signal = Signal::PullbackBounded {
                origin: 100.0,
                level: 100.0 + sign * 0.5,
                impulse_range: 1.0,
                admitted_entry: 100.0 + sign * 0.61,
                price_digits: 2,
                peer: None,
                trigger_quote: q(100.0 + sign * 0.5, now),
                margin: None,
                calendar: calendar(),
            };
            let bounce = q(100.0 + sign * 0.55, now);
            assert!(g.validate(Some(&bounce), 0, now, Instant::now()).is_ok());
            assert_eq!(
                g.validate(Some(&bounce), 1, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_ACCOUNT_CHANGED"
            );
            assert_eq!(
                g.validate(Some(&bounce), 0, now, g.expires)
                    .unwrap_err()
                    .code,
                "ENTRY_EXPIRED"
            );
            assert_eq!(
                g.validate(Some(&q(100.0, now)), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_SIGNAL_CHANGED"
            );
            assert_eq!(
                g.validate(Some(&q(100.0 + sign * 0.61, now)), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_SIGNAL_CHANGED"
            );
            if let Signal::PullbackBounded { trigger_quote, .. } = &mut g.signal {
                *trigger_quote = bounce.clone();
            }
            assert_eq!(
                g.validate(Some(&bounce), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_TOUCH_UNVERIFIED"
            );
            if let Signal::PullbackBounded { trigger_quote, .. } = &mut g.signal {
                *trigger_quote = q(
                    100.0 + sign * 0.5,
                    now - chrono::Duration::milliseconds(5001),
                );
            }
            assert_eq!(
                g.validate(Some(&bounce), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_TOUCH_UNVERIFIED"
            );
        }
    }

    #[test]
    fn bounded_writer_rechecks_broker_window_at_send_and_binds_calendar_symbol() {
        let now: DateTime<Utc> = "2026-11-09T12:00:00Z".parse().unwrap();
        let quote = Quote {
            bid: Some((100.49, now)),
            ask: Some((100.51, now)),
        };
        let mut contract = calendar_symbol();
        contract.schedule = vec![crate::messages::ProtoOaInterval {
            start_second: 86400 + 12 * 3600,
            end_second: 86400 + 12 * 3600 + 1,
        }];
        let mut g = guard();
        g.signal = Signal::PullbackBounded {
            origin: 100.0,
            level: 100.5,
            impulse_range: 1.0,
            admitted_entry: 100.61,
            price_digits: 2,
            peer: None,
            trigger_quote: quote.clone(),
            margin: None,
            calendar: crate::market_hours::ContractCalendar::from_symbol(&contract).unwrap(),
        };
        assert!(g.validate(Some(&quote), 0, now, Instant::now()).is_ok());
        assert_eq!(
            g.validate(
                Some(&quote),
                0,
                now + chrono::Duration::seconds(2),
                Instant::now(),
            )
            .unwrap_err()
            .code,
            "ENTRY_BROKER_MARKET_CLOSED",
            "a fresh quote and prepared admission cannot survive a broker closure"
        );
        g.symbol_id += 1;
        assert_eq!(
            g.validate(Some(&quote), 0, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_BROKER_CALENDAR_MISMATCH"
        );
    }

    #[test]
    fn bounded_pullback_refuses_unfunded_executable_and_cost_widening() {
        let now = Utc::now();
        let mut g = guard();
        g.signal = Signal::PullbackBounded {
            origin: 100.0,
            level: 100.5,
            impulse_range: 1.0,
            admitted_entry: 100.61,
            price_digits: 2,
            peer: None,
            trigger_quote: Quote {
                bid: Some((100.49, now)),
                ask: Some((100.51, now)),
            },
            margin: None,
            calendar: calendar(),
        };
        let wide = Quote {
            bid: Some((100.4, now)),
            ask: Some((100.7, now)),
        };
        assert_eq!(
            g.validate(Some(&wide), 0, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_PULLBACK_BOUND_EXCEEDED"
        );
        let off_grid = Quote {
            bid: Some((100.49, now)),
            ask: Some((100.614, now)),
        };
        assert_eq!(
            g.validate(Some(&off_grid), 0, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_PULLBACK_BOUND_EXCEEDED"
        );
        let allowed = Quote {
            bid: Some((100.49, now)),
            ask: Some((100.61, now)),
        };
        g.cost = Some(Cost {
            prepared_spread: 0.02,
            commission_round_trip: 0.0,
            slippage_bps_per_side: 0.0,
            original_r: 0.1,
        });
        assert_eq!(
            g.validate(Some(&allowed), 0, now, Instant::now())
                .unwrap_err()
                .code,
            "ENTRY_COST_GE_R"
        );
        g.cost.as_mut().unwrap().original_r = 1.0;
        assert!(g.validate(Some(&allowed), 0, now, Instant::now()).is_ok());
    }

    fn confirmed_guard(side: Side, now: DateTime<Utc>) -> EntryGuard {
        let sign = if side == Side::Buy { 1.0 } else { -1.0 };
        let mut g = guard();
        g.side = side;
        let confirmed_mid = 100.0 + sign * 5.3;
        g.signal = Signal::PullbackConfirmed {
            origin: 100.0,
            level: 100.0 + sign * 5.0,
            impulse_range: 10.0,
            admitted_entry: 100.0 + sign * 6.01,
            price_digits: 2,
            peer: Some((22, 200.0)),
            accounted_book: None,
            proof: jiaoyi_core::strategy3::macro_pullback::TurnProof {
                origin: 100.0,
                extreme: 100.0 + sign * 10.0,
                long: side == Side::Buy,
                touched_at: now - chrono::Duration::seconds(2),
                turn_extreme: 100.0 + sign * 4.5,
                turn_extreme_at: now - chrono::Duration::seconds(1),
                confirmed_at: now,
                confirmed_bid: confirmed_mid - 0.01,
                confirmed_ask: confirmed_mid + 0.01,
            },
            margin: None,
            calendar: Some(calendar()),
        };
        g
    }

    #[test]
    fn confirmed_writer_allows_turn_below_half_retracement_but_rejects_deep_or_stale_proof() {
        let now = Utc::now();
        for side in [Side::Buy, Side::Sell] {
            let sign = if side == Side::Buy { 1.0 } else { -1.0 };
            let q = |fraction: f64| {
                let mid = 100.0 + sign * 10.0 * (1.0 - fraction);
                Quote {
                    bid: Some((mid - 0.01, now)),
                    ask: Some((mid + 0.01, now)),
                }
            };
            let mut g = confirmed_guard(side, now);
            assert!(g.validate(Some(&q(0.47)), 0, now, Instant::now()).is_ok());
            for fraction in [0.619, 0.39, 0.55] {
                assert_eq!(
                    g.validate(Some(&q(fraction)), 0, now, Instant::now())
                        .unwrap_err()
                        .code,
                    "ENTRY_TURN_UNVERIFIED"
                );
            }
            assert_eq!(
                g.validate(Some(&q(0.47)), 1, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_ACCOUNT_CHANGED"
            );
            if let Signal::PullbackConfirmed { proof, .. } = &mut g.signal {
                proof.turn_extreme_at = proof.confirmed_at;
            }
            assert_eq!(
                g.validate(Some(&q(0.47)), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_TURN_UNVERIFIED"
            );
            g = confirmed_guard(side, now - chrono::Duration::milliseconds(5001));
            assert_eq!(
                g.validate(Some(&q(0.47)), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_TURN_UNVERIFIED"
            );
            g = confirmed_guard(side, now);
            if let Signal::PullbackConfirmed { impulse_range, .. } = &mut g.signal {
                *impulse_range = 20.0;
            }
            assert_eq!(
                g.validate(Some(&q(0.47)), 0, now, Instant::now())
                    .unwrap_err()
                    .code,
                "ENTRY_TURN_UNVERIFIED"
            );
        }
    }

    #[test]
    fn confirmed_peer_requires_fresh_twenty_four_bp_hold_and_sibling_book_empty() {
        let now = Utc::now();
        for side in [Side::Buy, Side::Sell] {
            let sign = if side == Side::Buy { 1.0 } else { -1.0 };
            let mut g = confirmed_guard(side, now);
            let peer = |bps: f64, at| {
                let mid = 200.0 * (1.0 + sign * bps / 10000.0);
                Quote {
                    bid: Some((mid - 0.01, at)),
                    ask: Some((mid + 0.01, at)),
                }
            };
            assert!(g.validate_peer(Some(&peer(24.0, now)), now).is_ok());
            assert_eq!(
                g.validate_peer(Some(&peer(23.99, now)), now)
                    .unwrap_err()
                    .code,
                "ENTRY_PEER_HOLD_BELOW_24BPS"
            );
            assert_eq!(
                g.validate_peer(Some(&peer(24.0, now - chrono::Duration::seconds(7))), now)
                    .unwrap_err()
                    .code,
                "ENTRY_PEER_HOLD_UNVERIFIED"
            );
            assert_eq!(
                g.validate_peer(None, now).unwrap_err().code,
                "ENTRY_PEER_HOLD_UNVERIFIED"
            );
            let mut book = crate::trading::PairBook {
                occupied: [999].into(),
                external: [999].into(),
                metals_peer: None,
                accounted_book: None,
                pending_order: None,
            };
            assert_eq!(g.validate_pair_occupancy(&book), Ok(false));
            book.occupied.insert(22);
            assert_eq!(
                g.validate_pair_occupancy(&book),
                Err("pair_risk_reservation_active")
            );
            book.metals_peer = Some(22);
            book.accounted_book = Some(crate::trading::S3BookProof::new(&[], &[]));
            assert_eq!(
                g.validate_pair_occupancy(&book),
                Err("pair_risk_reservation_account_changed")
            );
            if let Signal::PullbackConfirmed { accounted_book, .. } = &mut g.signal {
                *accounted_book = book.accounted_book.clone();
            }
            assert_eq!(g.validate_pair_occupancy(&book), Ok(true));
            book.external.insert(22);
            assert_eq!(
                g.validate_pair_occupancy(&book),
                Err(crate::trading::EXTERNAL_PAIR_ENTRY_BLOCK)
            );
        }
    }

    #[test]
    fn peer_guard_vetoes_fresh_opposition_and_labels_missing_or_stale() {
        let now = Utc::now();
        let mut g = guard();
        g.signal = Signal::Pullback {
            origin: 100.0,
            level: 100.5,
            planned_entry: 100.51,
            price_digits: 2,
            peer: Some((22, 200.0)),
        };
        let peer = Quote {
            bid: Some((199.0, now)),
            ask: Some((199.5, now)),
        };
        assert_eq!(
            g.validate_peer(Some(&peer), now).unwrap_err().code,
            "ENTRY_PEER_CONFLICT"
        );
        assert_eq!(
            g.validate_peer(Some(&peer), now + chrono::Duration::seconds(7))
                .unwrap()["status"],
            "unavailable_or_stale"
        );
        assert_eq!(
            g.validate_peer(None, now).unwrap()["status"],
            "unavailable_or_stale"
        );
        let neutral = Quote {
            bid: Some((199.5, now)),
            ask: Some((200.5, now)),
        };
        assert!(g.validate_peer(Some(&neutral), now).is_ok());
        g.signal = Signal::Pullback {
            origin: 100.0,
            level: 100.5,
            planned_entry: 100.51,
            price_digits: 2,
            peer: None,
        };
        assert_eq!(
            g.validate_peer(None, now).unwrap()["status"],
            "not_available"
        );
    }
}
