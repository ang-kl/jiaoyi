//! Measurements from the existing quote stream. This module has no order writer.
use std::collections::{HashMap, VecDeque};

use chrono::{DateTime, Duration, NaiveTime, Utc};
use jiaoyi_core::{
    opening_range::{OpeningRange, Quote, RangeLength, Setup, MAX_AGE_MS},
    strategy3::{
        sessions::{self, Session, SessionRule},
        targets::Dir,
    },
    universe::AssetClass,
};

pub(super) const CASH_SYMBOLS: [(&str, AssetClass); 3] = [
    ("AUS200", AssetClass::EquityIndex),
    ("JPN225", AssetClass::EquityIndex),
    ("USDJPY", AssetClass::Fx),
];

pub(super) fn cash_window(symbol: &str, at: DateTime<Utc>) -> Option<(&'static str, Session)> {
    let (mut label, rule) = match symbol {
        "AUS200" => (
            "sydney",
            sessions::rule_for("AUS200", AssetClass::EquityIndex)?,
        ),
        "JPN225" | "USDJPY" => (
            "tokyo_am",
            sessions::rule_for("JPN225", AssetClass::EquityIndex)?,
        ),
        "XAUUSD" => (
            "singapore_clock_proxy",
            SessionRule::UtcWindow {
                open: NaiveTime::from_hms_opt(1, 0, 0)?,
                close: NaiveTime::from_hms_opt(4, 0, 0)?,
            },
        ),
        _ => return None,
    };
    let mut session = sessions::session_at(&rule, at)?;
    if let Some((pause, resume)) = session.lunch.take() {
        if at >= resume {
            label = "tokyo_pm";
            session.open = resume;
        } else {
            session.close = pause;
        }
    }
    (at < session.open + Duration::minutes(95)).then_some((label, session))
}

#[derive(Clone, Copy)]
struct Bar {
    minute: i64,
    high: i64,
    low: i64,
    close: i64,
}

#[derive(Default)]
pub(super) struct Rolling {
    bars: VecDeque<Bar>,
    last: Option<i64>,
    rearm_at: i64,
    last_evaluation_ms: Option<i64>,
}

// Midpoint bars use twice the midpoint in integer units. Require contiguous
// quote coverage, including the first boundary following a complete warm-up.
impl Rolling {
    pub(super) fn progress(&self) -> (usize, Option<i64>, i64) {
        (self.bars.len(), self.last_evaluation_ms, self.rearm_at)
    }

    /// Direction if the in-progress minute closed at its latest observed price.
    /// Reading this preview cannot arm a trade or consume the detector.
    pub(super) fn preview(&self, next_minute: i64) -> Option<(Dir, i64, i64)> {
        let (low, high) = self.compressed_range(next_minute)?;
        let close = self.bars[61].close;
        let side = if close > high {
            Dir::Buy
        } else if close < low {
            Dir::Sell
        } else {
            return None;
        };
        Some((side, low / 2, high / 2 + high % 2))
    }

    /// Frozen range for estimating the broker size before direction is known.
    pub(super) fn sizing_range(&self, next_minute: i64) -> Option<(i64, i64)> {
        let (low, high) = self.compressed_range(next_minute)?;
        Some((low / 2, high / 2 + high % 2))
    }

    fn compressed_range(&self, next_minute: i64) -> Option<(i64, i64)> {
        if self.bars.len() != 62 || next_minute < self.rearm_at {
            return None;
        }
        let bounds = |start: usize| {
            self.bars
                .range(start..61)
                .fold((i64::MIN, i64::MAX), |(hi, lo), b| {
                    (hi.max(b.high), lo.min(b.low))
                })
        };
        let (high, low) = bounds(46);
        let (long_high, long_low) = bounds(1);
        (high > low && high - low <= (long_high - long_low) / 2).then_some((low, high))
    }

    pub(super) fn observe(&mut self, quote: Quote) -> Option<(Dir, i64, i64)> {
        let ts = quote.at();
        if self.last.is_some_and(|last| ts < last) {
            return None;
        }
        if self.last.replace(ts).is_some_and(|last| ts - last > 10_000) {
            self.bars.clear();
            self.last_evaluation_ms = None;
        }
        let minute = ts.div_euclid(60_000);
        let mid = quote.bid.checked_add(quote.ask)?;
        if let Some(bar) = self.bars.back_mut().filter(|b| b.minute == minute) {
            bar.high = bar.high.max(mid);
            bar.low = bar.low.min(mid);
            bar.close = mid;
            return None;
        }
        // The live signal is evaluated only once the next quote closes the minute.
        let side = self.preview(minute);
        if self.bars.len() == 62 && minute >= self.rearm_at {
            self.last_evaluation_ms = Some(ts);
        }
        if side.is_some() {
            self.rearm_at = minute + 61;
        }
        if self.bars.len() == 62 {
            self.bars.pop_front();
        }
        self.bars.push_back(Bar {
            minute,
            high: mid,
            low: mid,
            close: mid,
        });
        side
    }
}

struct Follow {
    side: Dir,
    opened: i64,
    price: i64,
    horizon: usize,
    session: &'static str,
}

#[derive(Default)]
struct State {
    range: Option<OpeningRange>,
    pending: Option<(Setup, i64, i64)>,
    rolling: Rolling,
    follows: Vec<Follow>,
    label: &'static str,
}

#[derive(Default)]
struct Observations(HashMap<i64, State>);

impl Observations {
    pub(super) fn observe(
        &mut self,
        account: i64,
        id: i64,
        name: &str,
        quote: Quote,
        digits: i32,
        clock: i64,
    ) {
        let crypto = matches!(name, "BTCUSD" | "ETHUSD");
        if !(crypto || matches!(name, "AUS200" | "JPN225" | "USDJPY" | "XAUUSD"))
            || !quote.valid(clock)
            || quote.at() > clock
        {
            return;
        }
        let Some(at) = DateTime::from_timestamp_millis(quote.at()) else {
            return;
        };
        let state = self.0.entry(id).or_default();
        let ts = quote.at();
        state.follows.retain_mut(|f| {
            let exit = match f.side {
                Dir::Buy => quote.bid,
                Dir::Sell => quote.ask,
            };
            let signed = match f.side {
                Dir::Buy => exit - f.price,
                Dir::Sell => f.price - exit,
            };
            while let Some(&minutes) = [15_i64, 45, 120].get(f.horizon) {
                let due = f.opened + minutes * 60_000;
                if ts < due {
                    break;
                }
                let executable_move_bps =
                    (ts - due <= MAX_AGE_MS).then_some(10_000. * signed as f64 / f.price as f64);
                tracing::info!(
                    account,
                    symbol = name,
                    session = f.session,
                    entry_ms = f.opened,
                    minutes,
                    ?executable_move_bps,
                    "fast observation horizon"
                );
                f.horizon += 1;
            }
            f.horizon < 3
        });
        let candidate = if crypto {
            state.label = "crypto_rolling";
            state.rolling.observe(quote).map(|(side, _, _)| side)
        } else {
            let Some((label, session)) = cash_window(name, at) else {
                if let Some(range) = state.range.take() {
                    if !range.finished || state.pending.is_some() {
                        tracing::info!(account,symbol=name,session=state.label,open=%range.session.open,"fast observation window expired");
                    }
                }
                state.pending = None;
                return;
            };
            state.label = label;
            if state
                .range
                .as_ref()
                .is_none_or(|r| r.session.open != session.open)
            {
                state.range = Some(OpeningRange::new(session, RangeLength::Five));
                state.pending = None;
                tracing::info!(account,symbol=name,session=label,open=%session.open,"fast observation window");
            }
            if let Some((setup, trigger, deadline)) = state.pending {
                if ts <= trigger {
                    return;
                }
                state.pending = None;
                let reason = if clock >= deadline {
                    Some("next_quote_expired")
                } else {
                    setup.execution_price(quote.bid, quote.ask).err()
                };
                if let Some(reason) = reason {
                    tracing::info!(
                        account,
                        symbol = name,
                        session = label,
                        reason,
                        "fast observation refusal"
                    );
                    return;
                }
                Some(setup.side)
            } else {
                match state
                    .range
                    .as_mut()
                    .and_then(|r| r.observe(clock, quote, digits))
                {
                    Some(Ok(setup)) => {
                        state.pending = Some((
                            setup,
                            ts,
                            (quote.ask_ms.min(quote.bid_ms) + MAX_AGE_MS)
                                .min(session.open.timestamp_millis() + 95 * 60_000),
                        ));
                        tracing::info!(
                            account,
                            symbol = name,
                            session = label,
                            trigger_ms = ts,
                            ?setup,
                            "fast observation crossing"
                        );
                    }
                    Some(Err(reason)) => tracing::info!(
                        account,
                        symbol = name,
                        session = label,
                        reason,
                        "fast observation refusal"
                    ),
                    None => (),
                }
                None
            }
        };
        if let Some(side) = candidate {
            let price = match side {
                Dir::Buy => quote.ask,
                Dir::Sell => quote.bid,
            };
            tracing::info!(
                account,
                symbol = name,
                session = state.label,
                ?side,
                entry_ms = ts,
                bid_e5 = quote.bid,
                ask_e5 = quote.ask,
                price_e5 = price,
                simulated = true,
                "fast observation next price"
            );
            state.follows.push(Follow {
                side,
                opened: ts,
                price,
                horizon: 0,
                session: state.label,
            });
        }
    }
}

type Symbols = HashMap<i64, (String, i32)>;

fn observed_symbols(syms: &HashMap<i64, super::Sym>) -> Symbols {
    syms.values()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "AUS200" | "JPN225" | "USDJPY" | "XAUUSD" | "BTCUSD" | "ETHUSD"
            )
        })
        .filter_map(|s| Some((s.id, (s.name.clone(), s.limits?.digits))))
        .collect()
}

pub(super) struct Worker {
    symbols: tokio::sync::watch::Sender<Symbols>,
    task: tokio::task::JoinHandle<()>,
}

impl Worker {
    pub(super) fn update(&self, syms: &HashMap<i64, super::Sym>) {
        let next = observed_symbols(syms);
        self.symbols.send_if_modified(|old| {
            if *old == next {
                return false;
            }
            *old = next;
            true
        });
    }

    pub(super) fn start(
        mut rx: tokio::sync::broadcast::Receiver<jiaoyi_ctrader::ReceivedSpot>,
        account: i64,
        syms: &HashMap<i64, super::Sym>,
        mut shutdown: crate::shutdown::Shutdown,
    ) -> Self {
        let (symbols, names) = tokio::sync::watch::channel(observed_symbols(syms));
        let task = tokio::spawn(async move {
            let mut study = Observations::default();
            let mut quotes = HashMap::<i64, Quote>::new();
            loop {
                let spot = tokio::select! {
                    biased;
                    _=shutdown.wait()=>return,
                    result=rx.recv()=>match result {
                        Ok(spot)=>spot,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n))=>{
                            study.0.clear(); quotes.clear();
                            tracing::warn!(account,lost=n,"fast observations interrupted; pending outcomes unknown");
                            continue;
                        },
                        Err(tokio::sync::broadcast::error::RecvError::Closed)=>return,
                    }
                };
                let e = spot.event;
                if e.ctid_trader_account_id != account || (e.bid.is_none() && e.ask.is_none()) {
                    continue;
                }
                let names = names.borrow();
                let Some((name, digits)) = names.get(&e.symbol_id) else {
                    continue;
                };
                let ts = spot.received_at.timestamp_millis();
                let q = quotes.entry(e.symbol_id).or_insert(Quote {
                    bid: 0,
                    ask: 0,
                    bid_ms: 0,
                    ask_ms: 0,
                });
                if ts < q.at() {
                    continue;
                }
                if let Some(b) = e.bid {
                    q.bid = i64::try_from(b).unwrap_or(0);
                    q.bid_ms = ts;
                }
                if let Some(a) = e.ask {
                    q.ask = i64::try_from(a).unwrap_or(0);
                    q.ask_ms = ts;
                }
                study.observe(
                    account,
                    e.symbol_id,
                    name,
                    *q,
                    *digits,
                    Utc::now().timestamp_millis(),
                );
            }
        });
        Self { symbols, task }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tokyo_resets_at_reopen_and_sydney_observes_dst() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        assert!(cash_window("JPN225", at("2026-11-27T03:29:59Z")).is_none());
        let (label, s) = cash_window("JPN225", at("2026-11-27T03:30:00Z")).unwrap();
        assert_eq!(label, "tokyo_pm");
        assert_eq!(s.open, at("2026-11-27T03:30:00Z"));
        for clock in ["2026-11-26T23:00:00Z", "2026-06-26T00:00:00Z"] {
            assert_eq!(cash_window("AUS200", at(clock)).unwrap().1.open, at(clock));
        }
        assert!(cash_window("XAUUSD", at("2026-11-28T01:00:00Z")).is_none());
    }

    #[test]
    fn tokyo_observation_uses_a_later_executable_quote_and_expires_original_side_age() {
        let open = "2026-11-27T03:30:00Z"
            .parse::<DateTime<Utc>>()
            .unwrap()
            .timestamp_millis();
        for delay in [200, 1100] {
            let mut study = Observations::default();
            let mut send = |elapsed: i64, bid, ask, bid_time, ask_time| {
                study.observe(
                    7,
                    42,
                    "JPN225",
                    Quote {
                        bid,
                        ask,
                        bid_ms: open + bid_time,
                        ask_ms: open + ask_time,
                    },
                    1,
                    open + elapsed,
                );
            };
            for t in (0..300_000).step_by(1000) {
                let p = if t % 2000 == 0 {
                    100_000_000
                } else {
                    101_000_000
                };
                send(t, p, p + 10_000, t, t);
            }
            // Form the crossing with an ask already 900ms old.
            send(300_000, 101_010_000, 101_030_000, 300_000, 300_000);
            send(300_900, 101_020_000, 101_030_000, 300_900, 300_000);
            send(
                300_900 + delay,
                101_020_000,
                101_030_000,
                300_900 + delay,
                300_900 + delay,
            );
            let state = &study.0[&42];
            assert_eq!(state.follows.len(), usize::from(delay == 200));
        }
    }

    #[test]
    fn rolling_cross_only_on_completed_bar_and_rewarms_after_gap() {
        let mut scanner = Rolling::default();
        let mut sides = Vec::new();
        for sec in (0..=63 * 60).step_by(5) {
            let minute = sec / 60;
            let price = if minute == 30 {
                150
            } else if minute == 61 {
                120
            } else {
                100 + sec % 2
            };
            let ms = sec * 1000;
            let q = Quote {
                bid: price,
                ask: price + 1,
                bid_ms: ms,
                ask_ms: ms,
            };
            if scanner.observe(q).is_some() {
                sides.push(minute);
            }
        }
        assert_eq!(sides, [62]);
        let later = 70 * 60_000;
        scanner.observe(Quote {
            bid: 100,
            ask: 101,
            bid_ms: later,
            ask_ms: later,
        });
        assert_eq!(scanner.bars.len(), 1);
    }
}
