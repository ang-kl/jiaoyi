//! Replay one symbol's chronological ts_ms,side,price_e5 CSV from stdin.
//! Emits one JSON row per observed session. No broker/account state is assumed.
use chrono::{DateTime, Utc};
use jiaoyi_core::opening_range::{self as orb, OpeningRange, Quote, RangeLength, Setup};
use jiaoyi_core::strategy3::{
    cost_reserve, macro_pullback::LIVE_SLIPPAGE_BPS_PER_SIDE, targets::Dir,
};
use serde_json::{json, Value};
use std::{
    error::Error,
    io::{self, BufRead},
};

struct Replay {
    range: OpeningRange,
    result: Value,
    pending: Option<Pending>,
    position: Option<(i64, i64, Setup)>, // execution time, fill and original plan
    previous_ms: Option<i64>,
}

#[derive(Clone, Copy)]
struct Pending {
    trigger: i64,
    deadline: i64,
    spread: i64,
    setup: Setup,
}

impl Replay {
    fn observe(&mut self, q: Quote, digits: i32, commission: f64) {
        let ts = q.at();
        if !q.valid(ts) {
            return;
        }
        let gap = self
            .previous_ms
            .replace(ts)
            .is_some_and(|p| ts - p > 10_000);
        if let Some((opened, fill, s)) = self.position {
            if gap {
                self.result["status"] = json!("exit_path_unknown_feed_gap");
                self.position = None;
                return;
            }
            let (exit, pnl) = match s.side {
                Dir::Buy => (q.bid, q.bid - fill),
                Dir::Sell => (q.ask, fill - q.ask),
            };
            let why = if pnl <= -s.stop_distance {
                "stop"
            } else if pnl >= s.target_distance {
                "target"
            } else if ts >= s.exit_at.timestamp_millis() {
                "time"
            } else {
                return;
            };
            // A broker target is a limit. Do not credit improvement beyond it.
            let gain = pnl.min(s.target_distance) as f64;
            let fee = commission * 100_000.
                + (fill as f64 + exit as f64) * LIVE_SLIPPAGE_BPS_PER_SIDE / 10_000.;
            self.result["status"] = json!(why);
            self.result["held_seconds"] = json!((ts - opened) as f64 / 1000.);
            self.result["net_r"] = json!((gain - fee) / s.stop_distance as f64);
            self.position = None;
            return;
        }
        if let Some(pending) = self.pending {
            let s = pending.setup;
            if ts <= pending.trigger {
                return;
            }
            self.pending = None;
            if ts >= pending.deadline {
                self.result["status"] = json!("next_quote_expired");
                return;
            }
            let fill = match s.execution_price(q.bid, q.ask) {
                Ok(price) => price,
                Err(reason) => {
                    self.result["status"] = json!(reason);
                    return;
                }
            };
            let cost = cost_reserve(
                pending.spread.max(q.ask - q.bid) as f64 / 100_000.,
                commission,
                LIVE_SLIPPAGE_BPS_PER_SIDE,
                fill as f64 / 100_000.,
            )
            .unwrap();
            if cost.total >= s.stop_distance as f64 / 100_000. {
                self.result["status"] = json!("cost_ge_r");
                return;
            }
            self.result["modeled_fill_e5"] = json!(fill);
            self.result["status"] = json!("exit_unobserved");
            self.position = Some((ts, fill, s));
            return;
        }
        if let Some(result) = self.range.observe(ts, q, digits) {
            match result {
                Err(reason) => self.result["status"] = json!(reason),
                Ok(setup) => {
                    self.result["setup"] = json!(setup);
                    self.result["trigger_at"] = json!(DateTime::from_timestamp_millis(ts));
                    let cost = cost_reserve(
                        (q.ask - q.bid) as f64 / 100_000.,
                        commission,
                        LIVE_SLIPPAGE_BPS_PER_SIDE,
                        setup.entry as f64 / 100_000.,
                    )
                    .unwrap();
                    if cost.total >= setup.stop_distance as f64 / 100_000. {
                        self.result["status"] = json!("cost_ge_r");
                    } else {
                        self.result["status"] = json!("entry_unobserved");
                        let deadline =
                            (q.bid_ms.min(q.ask_ms) + orb::MAX_AGE_MS).min(self.range.expires_ms());
                        self.pending = Some(Pending {
                            trigger: ts,
                            deadline,
                            spread: q.ask - q.bid,
                            setup,
                        });
                    }
                }
            }
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [symbol, range, digits, commission] = args.as_slice() else {
        return Err("usage: opening_range_replay SYMBOL 5|15 DIGITS ROUND_TRIP_COMMISSION_PER_UNIT < ticks.csv".into());
    };
    if !matches!(symbol.as_str(), "XAUUSD" | "XAGUSD" | "NAS100") {
        return Err("unsupported symbol".into());
    }
    let length = match range.as_str() {
        "5" => RangeLength::Five,
        "15" => RangeLength::Fifteen,
        _ => return Err("invalid range".into()),
    };
    let digits: i32 = digits.parse()?;
    let commission: f64 = commission.parse()?;
    if !(0..=5).contains(&digits) || !commission.is_finite() || commission < 0. {
        return Err("invalid contract or commission".into());
    }
    let mut states: Vec<Replay> = Vec::new();
    let mut last = 0;
    let mut q = Quote {
        bid: 0,
        ask: 0,
        bid_ms: 0,
        ask_ms: 0,
    };
    let input = io::stdin().lock();
    let mut lines = input.lines();
    if lines.next().transpose()?.as_deref() != Some("ts_ms,side,price_e5") {
        return Err("unexpected CSV header".into());
    }
    for line in lines {
        let line = line?;
        let mut fields = line.split(',');
        let ts: i64 = fields.next().ok_or("missing time")?.parse()?;
        let side = fields.next().ok_or("missing side")?;
        let value: i64 = fields.next().ok_or("missing price")?.parse()?;
        if ts < last || fields.next().is_some() || value <= 0 {
            return Err("invalid or unordered input".into());
        }
        let time = DateTime::<Utc>::from_timestamp_millis(ts).ok_or("invalid timestamp")?;
        last = ts;
        match side {
            "bid" => {
                q.bid = value;
                q.bid_ms = ts;
            }
            "ask" => {
                q.ask = value;
                q.ask_ms = ts;
            }
            _ => return Err("unknown side".into()),
        }
        if let Some(s) = orb::window(symbol, time, length) {
            if states.last().is_none_or(|x| x.range.session.open != s.open) {
                states.push(Replay {
                    range: OpeningRange::new(s, length),
                    result: json!({"symbol":symbol,"range_minutes":length.minutes(),
                    "open":s.open,"status":"incomplete_window","net_r":null}),
                    pending: None,
                    position: None,
                    previous_ms: None,
                });
            }
        }
        if let Some(state) = states.last_mut() {
            state.observe(q, digits, commission);
        }
    }
    for state in states {
        println!("{}", state.result);
    }
    Ok(())
}
