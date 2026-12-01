//! Opening-range breakout, revision 18617. All quote and distance units are 1e-5.
use crate::strategy3::{sessions, targets::Dir};
use crate::universe::AssetClass;
use crate::watchlist_breakout::{Breakout, Direction, Observation};
use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use serde::Serialize;

pub const POLICY: &str = "opening_range_breakout_18617_v1";
pub const MAX_AGE_MS: i64 = 2_000;
const OPEN_GAP_MS: i64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeLength {
    Five,
    Fifteen,
}
impl RangeLength {
    pub fn minutes(self) -> i64 {
        match self {
            Self::Five => 5,
            Self::Fifteen => 15,
        }
    }
}

/// London cash open for metals, New York cash open for metals and NAS100.
/// A window stops accepting entries 90 minutes after the range freezes.
pub fn window(symbol: &str, at: DateTime<Utc>, length: RangeLength) -> Option<sessions::Session> {
    let markets: &[&str] = match symbol {
        "XAUUSD" | "XAGUSD" => &["UK100", "NAS100"],
        "NAS100" => &["NAS100"],
        _ => return None,
    };
    markets.iter().find_map(|market| {
        let rule = sessions::rule_for(market, AssetClass::EquityIndex)?;
        sessions::session_at(&rule, at)
            .filter(|s| at < s.open + Duration::minutes(length.minutes() + 90))
    })
}

/// Execution-cost cohorts use the original entry window, including on exit.
pub fn execution_session(symbol: &str, open: DateTime<Utc>) -> &'static str {
    match (symbol, open.hour(), open.minute()) {
        ("BTCUSD" | "ETHUSD", _, _) if open.weekday().number_from_monday() > 5 => "crypto_weekend",
        ("BTCUSD" | "ETHUSD", _, _) => "crypto_weekday",
        ("AUS200", 0 | 23, 0) => "sydney",
        ("USDJPY" | "JPN225", 0, 0) => "tokyo_am",
        ("USDJPY" | "JPN225", 3, 30) => "tokyo_pm",
        ("XAUUSD", 1, 0) => "singapore_clock_proxy",
        ("XAUUSD" | "XAGUSD", 7 | 8, 0) => "london",
        ("XAUUSD" | "XAGUSD" | "NAS100", 13 | 14, 30) => "new_york",
        _ => "unclassified",
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Quote {
    pub bid: i64,
    pub ask: i64,
    pub bid_ms: i64,
    pub ask_ms: i64,
}
impl Quote {
    pub fn valid(self, now_ms: i64) -> bool {
        self.bid > 0
            && self.ask >= self.bid
            && [self.bid_ms, self.ask_ms]
                .iter()
                .all(|&t| t >= 0 && (0..=MAX_AGE_MS).contains(&now_ms.saturating_sub(t)))
    }
    pub fn at(self) -> i64 {
        self.bid_ms.max(self.ask_ms)
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Setup {
    pub side: Dir,
    pub low: i64,
    pub high: i64,
    pub entry: i64,
    pub stop_distance: i64,
    pub target_distance: i64,
    pub session: sessions::Session,
    pub exit_at: DateTime<Utc>,
}
impl Setup {
    /// Same final price test for the socket writer and offline next-quote replay.
    pub fn execution_price(&self, bid: i64, ask: i64) -> Result<i64, &'static str> {
        if bid <= 0 || ask < bid || self.stop_distance <= 0 {
            return Err("invalid_execution_quote");
        }
        if ask - bid > self.stop_distance / 4 {
            return Err("spread_over_quarter_r");
        }
        match self.side {
            Dir::Buy if bid <= self.high => Err("back_inside_range"),
            Dir::Sell if ask >= self.low => Err("back_inside_range"),
            Dir::Buy if ask > self.entry => Err("price_beyond_entry_bound"),
            Dir::Sell if bid < self.entry => Err("price_beyond_entry_bound"),
            Dir::Buy => Ok(ask),
            Dir::Sell => Ok(bid),
        }
    }
}

#[derive(Debug)]
pub struct OpeningRange {
    pub session: sessions::Session,
    freeze: i64,
    expires: i64,
    previous: Option<Quote>,
    high: i64,
    low: i64,
    crosses: Option<(Breakout, Breakout)>,
    crossed_side: Option<Dir>,
    pub finished: bool,
}

impl OpeningRange {
    pub fn new(session: sessions::Session, length: RangeLength) -> Self {
        let freeze = (session.open + Duration::minutes(length.minutes())).timestamp_millis();
        Self {
            session,
            freeze,
            expires: freeze + 90 * 60_000,
            previous: None,
            low: i64::MAX,
            high: 0,
            crosses: None,
            crossed_side: None,
            finished: false,
        }
    }

    /// Current range edges for a read-only margin-size estimate.
    pub fn observed_bounds(&self) -> Option<(i64, i64)> {
        (!self.finished && self.high > self.low).then_some((self.low, self.high))
    }

    pub fn crossed_side(&self) -> Option<Dir> {
        self.crossed_side
    }

    /// Report the observed stage without advancing the detector.
    pub fn observed_stage(&self) -> &'static str {
        if self.finished {
            "finished"
        } else if self.crosses.is_some() {
            "watching_cross"
        } else if self.previous.is_some() {
            "building_range"
        } else {
            "awaiting_quote"
        }
    }

    pub fn last_observed_ms(&self) -> Option<i64> {
        self.previous.map(Quote::at)
    }

    pub fn expires_ms(&self) -> i64 {
        self.expires
    }

    fn skip(&mut self, why: &'static str) -> Option<Result<Setup, &'static str>> {
        self.finished = true;
        Some(Err(why))
    }

    /// One attempt per symbol and session. Never reconstruct a partially observed
    /// opening range after a restart. The last opening quote seeds both detectors.
    pub fn observe(
        &mut self,
        now_ms: i64,
        q: Quote,
        digits: i32,
    ) -> Option<Result<Setup, &'static str>> {
        if self.finished {
            return None;
        }
        if now_ms >= self.expires {
            return self.skip("window_expired_without_cross");
        }
        let start = self.session.open.timestamp_millis();
        if !q.valid(now_ms)
            || q.bid_ms.min(q.ask_ms) < start
            || self
                .previous
                .is_some_and(|p| q.bid_ms < p.bid_ms || q.ask_ms < p.ask_ms)
        {
            return None;
        }
        if q.at() < self.freeze {
            if q.at() - self.previous.map_or(start, Quote::at) > OPEN_GAP_MS {
                return self.skip("incomplete_opening_range");
            }
            self.high = self.high.max(q.ask);
            self.low = self.low.min(q.bid);
            self.previous = Some(q);
            return None;
        }
        if self.crosses.is_none() {
            let Some(last) = self
                .previous
                .filter(|p| self.freeze - p.at() <= OPEN_GAP_MS)
            else {
                return self.skip("incomplete_opening_range");
            };
            if self.high <= self.low {
                return self.skip("empty_opening_range");
            }
            let mut above = Breakout::new(
                Direction::Above,
                self.high,
                last.at(),
                self.expires,
                MAX_AGE_MS,
            )?;
            let mut below = Breakout::new(
                Direction::Below,
                self.low,
                last.at(),
                self.expires,
                MAX_AGE_MS,
            )?;
            above.observe(last.at(), last.at(), last.bid);
            below.observe(last.at(), last.at(), last.ask);
            self.crosses = Some((above, below));
        }
        let (above, below) = self.crosses.as_mut()?;
        self.previous = Some(q);
        let long = above.observe(now_ms, q.at(), q.bid);
        let short = below.observe(now_ms, q.at(), q.ask);
        let side = match (long, short) {
            (Observation::Crossed, _) => Dir::Buy,
            (_, Observation::Crossed) => Dir::Sell,
            (Observation::Missed, _) | (_, Observation::Missed) => {
                return self.skip("cross_after_quote_gap")
            }
            _ => return None,
        };
        self.finished = true;
        self.crossed_side = Some(side);
        Some(breakout_setup(
            side,
            self.low,
            self.high,
            q,
            digits,
            self.session,
        ))
    }
}

/// Bind a completed range to an executable quote and a broker-protected exit.
pub fn breakout_setup(
    side: Dir,
    low: i64,
    high: i64,
    q: Quote,
    digits: i32,
    session: sessions::Session,
) -> Result<Setup, &'static str> {
    if low <= 0 || high <= low || q.bid <= 0 || q.ask < q.bid {
        return Err("invalid_order_geometry");
    }
    let (level, entry) = match side {
        Dir::Buy if q.bid > high => (high, q.ask),
        Dir::Sell if q.ask < low => (low, q.bid),
        _ => return Err("back_inside_range"),
    };
    let geometry = || {
        if !(0..=5).contains(&digits) {
            return None;
        }
        let tick = 10_i64.pow((5 - digits) as u32);
        if entry % tick != 0 {
            return None;
        }
        // Stop one quarter of the frozen range behind the broken edge.
        let buffer = ceil_div(high - low, 4);
        let stop_distance =
            ceil_div((entry - level).abs().checked_add(buffer)?, tick).checked_mul(tick)?;
        let target_distance =
            ceil_div((stop_distance / tick).checked_mul(3)?, 2).checked_mul(tick)?;
        let (sl, tp) = if side == Dir::Buy {
            (
                entry.checked_sub(stop_distance)?,
                entry.checked_add(target_distance)?,
            )
        } else {
            (
                entry.checked_add(stop_distance)?,
                entry.checked_sub(target_distance)?,
            )
        };
        if sl <= 0 || tp <= 0 {
            return None;
        }
        Some((stop_distance, target_distance))
    };
    let Some((stop_distance, target_distance)) = geometry() else {
        return Err("invalid_order_geometry");
    };
    if q.ask - q.bid > stop_distance / 4 {
        return Err("spread_over_quarter_r");
    }
    let at = DateTime::from_timestamp_millis(q.at()).ok_or("invalid_quote_time")?;
    Ok(Setup {
        side,
        low,
        high,
        entry,
        stop_distance,
        target_distance,
        session,
        exit_at: (at + Duration::minutes(45)).min(session.close - Duration::minutes(5)),
    })
}

fn ceil_div(value: i64, divisor: i64) -> i64 {
    value / divisor + i64::from(value % divisor != 0)
}
