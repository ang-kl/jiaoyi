//! Streaming counterpart of the 15-minute breakout/reclaim research replay.
//! One instance consumes one account, symbol and uninterrupted recorder session.
use std::collections::VecDeque;

const SECOND: i64 = 1_000_000;
const MINUTE: i64 = 60 * SECOND;
const LOOKBACK: usize = 15;
const MAX_GAP: i64 = 10 * SECOND;
const SIDE_AGE: i64 = 2 * SECOND;
const HOLD: i64 = 2 * SECOND;

// A half-tick midpoint and its one-basis-point fallback buffer must both be exact.
// One protocol price tick is 1e-5 in market price and 20,000 internal price units.
const TICK: i128 = 20_000;
fn price(ticks: u64) -> i128 {
    i128::from(ticks) * TICK
}
fn market_price(units: i128) -> f64 {
    units as f64 / (100_000 * TICK) as f64
}

#[derive(Clone, Copy, Default)]
enum Update {
    #[default]
    Missing,
    Price(u64),
    Invalid,
}

impl Update {
    fn merge(&mut self, incoming: Option<u64>) {
        if let Some(p) = incoming {
            *self = match *self {
                Self::Missing if p > 0 => Self::Price(p),
                Self::Price(old) if old == p => Self::Price(p),
                _ => Self::Invalid,
            };
        }
    }

    fn apply(self, side: &mut Option<(i64, u64)>, at: i64) {
        match self {
            Self::Missing => {}
            Self::Price(p) => *side = Some((at, p)),
            Self::Invalid => *side = None,
        }
    }
}

struct Updates {
    at: i64,
    bid: Update,
    ask: Update,
}

#[derive(Clone, Copy, Debug)]
struct Quote {
    at: i64,
    bid: u64,
    ask: u64,
}

impl Quote {
    fn mid(self) -> i128 {
        (price(self.bid) + price(self.ask)) / 2
    }
}

#[derive(Clone, Copy)]
struct Range {
    low: i128,
    high: i128,
}

impl Range {
    fn include(&mut self, other: Self) {
        self.low = self.low.min(other.low);
        self.high = self.high.max(other.high);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Low,
    High,
}

#[derive(Clone, Copy)]
enum Hold {
    Waiting,
    Since(i64),
    Fired,
}

struct Arm {
    edge: Edge,
    level: i128,
    buffer: i128,
    breach: Quote,
    holds: [Hold; 2],
}

#[derive(Clone, Copy)]
struct Confirmation {
    edge: Edge,
    reclaim: bool,
    buy: bool,
    level: i128,
    buffer: i128,
    breach: Quote,
    confirmed: Quote,
}

#[derive(Debug)]
pub(super) struct Signal {
    pub(super) edge: &'static str,
    pub(super) pattern: &'static str,
    pub(super) side: &'static str,
    pub(super) level: f64,
    pub(super) buffer: f64,
    pub(super) breach_us: i64,
    pub(super) confirmation_us: i64,
    pub(super) entry_us: i64,
    pub(super) breach_bid_e5: u64,
    pub(super) breach_ask_e5: u64,
    pub(super) confirmation_bid_e5: u64,
    pub(super) confirmation_ask_e5: u64,
    pub(super) entry_bid_e5: u64,
    pub(super) entry_ask_e5: u64,
}

impl Confirmation {
    fn at_next_quote(self, entry: Quote) -> Signal {
        Signal {
            edge: match self.edge {
                Edge::Low => "low",
                Edge::High => "high",
            },
            pattern: if self.reclaim {
                "reclaim"
            } else {
                "continuation"
            },
            side: if self.buy { "buy" } else { "sell" },
            level: market_price(self.level),
            buffer: market_price(self.buffer),
            breach_us: self.breach.at,
            confirmation_us: self.confirmed.at,
            entry_us: entry.at,
            breach_bid_e5: self.breach.bid,
            breach_ask_e5: self.breach.ask,
            confirmation_bid_e5: self.confirmed.bid,
            confirmation_ask_e5: self.confirmed.ask,
            entry_bid_e5: entry.bid,
            entry_ask_e5: entry.ask,
        }
    }
}

#[derive(Default)]
pub(super) struct Detector {
    finished: bool,
    group: Option<Updates>,
    bid: Option<(i64, u64)>,
    ask: Option<(i64, u64)>,
    previous: Option<Quote>,
    bar: Option<Range>,
    full_bar: bool,
    history: VecDeque<Range>,
    levels: Option<Range>,
    seen: [bool; 2],
    arms: Vec<Arm>,
    pending: Vec<Confirmation>,
}

impl Detector {
    /// Combine all updates at a timestamp before admitting it as a quote. An emitted
    /// observation is timestamped at the executable quote, not when this group closes.
    pub(super) fn push(&mut self, at: i64, bid: Option<u64>, ask: Option<u64>) -> Vec<Signal> {
        if self.finished {
            return Vec::new();
        }
        let mut signals = Vec::new();
        if let Some(group) = &self.group {
            if at < group.at {
                if bid.is_none() && ask.is_none() {
                    return signals;
                }
                // Drop the out-of-order update and conservatively discard continuity. Keep
                // the watermark so older data cannot replay a previously emitted breach.
                let watermark = group.at;
                *self = Self::default();
                self.group = Some(Updates {
                    at: watermark,
                    bid: Update::Missing,
                    ask: Update::Missing,
                });
                return signals;
            }
            if at > group.at {
                signals = self.flush_group();
            }
        }
        let group = self.group.get_or_insert(Updates {
            at,
            bid: Update::Missing,
            ask: Update::Missing,
        });
        group.bid.merge(bid);
        group.ask.merge(ask);
        signals
    }

    /// Close an intact stream. A final price group may complete an already
    /// confirmed observation. With no later price, a final confirmation is censored.
    /// On feed loss, discard this detector instead of settling incomplete updates.
    pub(super) fn finish(&mut self) -> Vec<Signal> {
        self.finished = true;
        self.flush_group()
    }

    fn flush_group(&mut self) -> Vec<Signal> {
        self.finalize_group()
            .map_or_else(Vec::new, |q| self.observe(q))
    }

    fn finalize_group(&mut self) -> Option<Quote> {
        let group = self.group.take()?;
        if matches!((group.bid, group.ask), (Update::Missing, Update::Missing)) {
            return None; // A heartbeat advances the watermark without refreshing either price.
        }
        group.bid.apply(&mut self.bid, group.at);
        group.ask.apply(&mut self.ask, group.at);
        let (bid_at, bid) = self.bid?;
        let (ask_at, ask) = self.ask?;
        (group.at.saturating_sub(bid_at.min(ask_at)) <= SIDE_AGE && bid <= ask).then_some(Quote {
            at: group.at,
            bid,
            ask,
        })
    }

    fn observe(&mut self, q: Quote) -> Vec<Signal> {
        let gap = self
            .previous
            .is_some_and(|p| q.at.saturating_sub(p.at) > MAX_GAP);
        if gap {
            self.history.clear();
            self.arms.clear();
            self.pending.clear();
        }
        let output = self.pending.drain(..).map(|p| p.at_next_quote(q)).collect();
        self.advance_range(q, gap);
        self.arm_crossings(q);
        self.confirm_arms(q);
        self.previous = Some(q);
        output
    }

    fn advance_range(&mut self, q: Quote, gap: bool) {
        let mid = q.mid();
        let current = Range {
            low: mid,
            high: mid,
        };
        let new_minute = self
            .previous
            .is_none_or(|p| p.at.div_euclid(MINUTE) != q.at.div_euclid(MINUTE));
        if new_minute || gap {
            if self.full_bar && !gap {
                if let Some(completed) = self.bar {
                    if self.history.len() == LOOKBACK {
                        self.history.pop_front();
                    }
                    self.history.push_back(completed);
                }
            }
            self.levels = if self.history.len() == LOOKBACK {
                self.history.iter().copied().reduce(|mut range, bar| {
                    range.include(bar);
                    range
                })
            } else {
                None
            };
            self.full_bar = (self.previous.is_some() && !gap) || q.at.rem_euclid(MINUTE) == 0;
            self.bar = Some(current);
            self.seen = [false; 2];
        } else if let Some(bar) = &mut self.bar {
            bar.include(current);
        }
    }

    fn arm_crossings(&mut self, q: Quote) {
        self.arms
            .retain(|arm| q.at.saturating_sub(arm.breach.at) < MINUTE);
        let (Some(levels), Some(previous)) = (self.levels, self.previous) else {
            return;
        };
        for (index, (edge, level, crossed)) in [
            (
                Edge::Low,
                levels.low,
                price(previous.ask) >= levels.low && price(q.ask) < levels.low,
            ),
            (
                Edge::High,
                levels.high,
                price(previous.bid) <= levels.high && price(q.bid) > levels.high,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if !crossed || self.seen[index] {
                continue;
            }
            self.seen[index] = true;
            if self.arms.iter().any(|a| a.edge == edge && a.level == level) {
                continue;
            }
            let spread = price(q.ask - q.bid);
            self.arms.push(Arm {
                edge,
                level,
                buffer: if spread == 0 {
                    q.mid() / 10_000
                } else {
                    spread
                },
                breach: q,
                holds: [Hold::Waiting; 2],
            });
        }
    }

    fn confirm_arms(&mut self, q: Quote) {
        for arm in &mut self.arms {
            for (index, hold) in arm.holds.iter_mut().enumerate() {
                let reclaim = index == 1;
                let buy = match arm.edge {
                    Edge::Low => reclaim,
                    Edge::High => !reclaim,
                };
                let held = if buy {
                    price(q.bid) > arm.level + arm.buffer
                } else {
                    price(q.ask) < arm.level - arm.buffer
                };
                match *hold {
                    Hold::Fired => {}
                    _ if !held => *hold = Hold::Waiting,
                    Hold::Waiting => *hold = Hold::Since(q.at),
                    Hold::Since(since) if q.at.saturating_sub(since) >= HOLD => {
                        *hold = Hold::Fired;
                        self.pending.push(Confirmation {
                            edge: arm.edge,
                            reclaim,
                            buy,
                            level: arm.level,
                            buffer: arm.buffer,
                            breach: arm.breach,
                            confirmed: q,
                        });
                    }
                    Hold::Since(_) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(d: &mut Detector, sec: i64, bid: u64, ask: u64) -> Vec<Signal> {
        d.push(sec * SECOND, Some(bid), Some(ask))
    }

    fn warm(first_sec: i64) -> Detector {
        let mut d = Detector::default();
        for s in (first_sec..900).step_by(5) {
            assert!(quote(&mut d, s, 999, 1001).is_empty());
        }
        d
    }

    #[test]
    fn detects_continuation_and_reclaim_once_on_their_next_distinct_quotes() {
        for edge in ["low", "high"] {
            let mut d = warm(0);
            let mut signals = Vec::new();
            for (s, mid) in [
                (900, 990),
                (902, 991),
                (903, 989),
                (904, 1010),
                (906, 1010),
                (907, 1011),
                (908, 1011),
                (910, 989),
                (913, 989),
                (915, 988),
            ] {
                let mid = if edge == "low" { mid } else { 2000 - mid };
                signals.extend(quote(&mut d, s, mid - 1, mid + 1));
            }
            let side = if edge == "low" {
                ["sell", "buy"]
            } else {
                ["buy", "sell"]
            };
            let rows: Vec<_> = signals.iter().filter(|s| s.edge == edge).collect();
            assert_eq!(rows.len(), 2);
            for (i, s) in rows.into_iter().enumerate() {
                assert_eq!(s.side, side[i]);
                assert_eq!(s.pattern, ["continuation", "reclaim"][i]);
                assert_eq!(s.breach_us, 900 * SECOND);
                assert_eq!(s.confirmation_us, [902, 906][i] * SECOND);
                assert_eq!(s.entry_us, [903, 907][i] * SECOND);
                assert_eq!(s.breach_ask_e5 - s.breach_bid_e5, 2);
                assert_eq!(s.confirmation_ask_e5 - s.confirmation_bid_e5, 2);
                assert_eq!(s.entry_ask_e5 - s.entry_bid_e5, 2);
                assert_eq!(s.level, 0.01);
                assert_eq!(s.buffer, 0.00002);
            }
        }
    }

    #[test]
    fn equality_at_frozen_buffer_does_not_satisfy_the_hold() {
        let mut d = warm(0);
        // Confirm using the ask for a sell. The frozen midpoint is 1000, the buffer 2.
        for s in 900..907 {
            assert!(quote(&mut d, s, 996, 998).is_empty());
        }
        for (s, bid) in [
            (907, 995),
            (908, 996),
            (909, 995),
            (910, 995),
            (911, 995),
            (912, 994),
        ] {
            assert!(quote(&mut d, s, bid, bid + 2).is_empty());
        }
        let rows = quote(&mut d, 913, 994, 996);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].confirmation_us, 911 * SECOND);
        assert_eq!(rows[0].entry_ask_e5, 996);
    }

    #[test]
    fn partial_warmup_and_gap_after_confirmation_cannot_yield_a_simulated_entry() {
        let mut d = warm(1);
        for s in 900..905 {
            assert!(quote(&mut d, s, 988, 990).is_empty());
        }
        let mut d = warm(0);
        for s in [900, 902, 914, 915, 919, 920] {
            assert!(quote(&mut d, s, 988, 990).is_empty());
        }
        assert!(d.levels.is_none());
        assert!(d.arms.is_empty());
    }

    #[test]
    fn final_executable_group_is_emitted_once_on_clean_end_of_stream() {
        let mut d = warm(0);
        for t in [900, 902, 903] {
            assert!(quote(&mut d, t, 988, 990).is_empty());
        }
        let rows = d.finish();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].entry_us, 903 * SECOND);
        assert!(d.finish().is_empty());
        assert!(quote(&mut d, 903, 987, 989).is_empty());
    }

    #[test]
    fn later_heartbeat_settles_only_prior_prices_and_preserves_watermark() {
        let mut d = warm(0);
        for t in [900, 902] {
            assert!(quote(&mut d, t, 988, 990).is_empty());
        }
        // A heartbeat cannot supply the price required after confirmation.
        for t in [902, 903, 904] {
            assert!(d.push(t * SECOND, None, None).is_empty());
        }
        assert!(quote(&mut d, 905, 985, 987).is_empty());
        let result = d.push(906 * SECOND, None, None);
        assert_eq!(result.len(), 1);
        assert_eq!(
            (result[0].entry_us, result[0].entry_bid_e5),
            (905 * SECOND, 985)
        );
        assert!(quote(&mut d, 905, 985, 987).is_empty());
        assert!(d.finish().is_empty());
    }

    #[test]
    fn locked_quote_uses_exact_one_bp_of_the_breach_midpoint() {
        let mut d = warm(0);
        for s in [900, 902, 903] {
            assert!(quote(&mut d, s, 990, 990).is_empty());
        }
        let result = quote(&mut d, 904, 990, 990);
        assert_eq!(result[0].buffer, 0.00000099);
    }

    #[test]
    fn conflicting_same_time_side_is_cleared_and_must_be_refreshed() {
        let mut d = Detector::default();
        d.push(0, Some(998), None);
        d.push(0, Some(999), Some(1001));
        d.push(SECOND, None, Some(1002));
        d.push(2 * SECOND, Some(999), None);
        assert!(d.previous.is_none());
        d.push(3 * SECOND, None, Some(1003));
        let q = d.previous.unwrap();
        assert_eq!((q.at, q.bid, q.ask), (2 * SECOND, 999, 1002));
        // Last bid at t=2 is stale at t=5. A crossed quote at t=7 is invalid.
        d.push(5 * SECOND, None, Some(1004));
        d.push(7 * SECOND, Some(1005), Some(1004));
        d.push(8 * SECOND, None, Some(1006));
        assert_eq!(d.previous.unwrap().at, 3 * SECOND);
        d.push(9 * SECOND, Some(1004), None);
        assert_eq!(d.previous.unwrap().at, 8 * SECOND);
    }

    #[test]
    fn backward_timestamp_discards_old_signal_and_requires_fresh_warmup() {
        let mut d = warm(0);
        for t in [900, 902, 903, 901, 902, 903, 904, 905] {
            assert!(quote(&mut d, t, 988, 990).is_empty());
        }
        assert!(d.history.is_empty());
        assert!(d.levels.is_none());
    }

    #[test]
    fn arm_expires_even_if_price_returns_through_the_frozen_level() {
        let mut d = warm(0);
        for s in 900..=970 {
            let bid = if s < 958 { 996 } else { 1010 };
            let signals = quote(&mut d, s, bid, bid + 2);
            assert!(signals.iter().all(|s| s.edge != "low"));
        }
    }
}
