//! Validate a fixed two-leg demo plan before any broker interaction.

use std::collections::HashSet;

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use jiaoyi_ctrader::trading::Side;
use serde::Deserialize;

pub(super) const ACCOUNT: i64 = 46130058;
pub(super) const SYMBOLS: [&str; 10] = [
    "ALUMINIUM",
    "AUDJPY",
    "XAUUSD",
    "XPTUSD",
    "XAGUSD",
    "EURUSD",
    "COCOA",
    "COFFEE",
    "SPOTCRUDE",
    "SOYBEANS",
];

#[derive(Debug)]
pub(super) struct Batch {
    pub id: String,
    pub expires_at: DateTime<Utc>,
    pub orders: Vec<Ticket>,
}

#[derive(Debug)]
pub(super) struct Ticket {
    pub symbol: String,
    pub side: Side,
    pub entry: i64,
    pub sl: i64,
    pub tp1: i64,
    pub tp2: i64,
    pub triggered_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBatch {
    id: String,
    environment: String,
    account: i64,
    expires_at: DateTime<Utc>,
    volume_per_leg: String,
    orders: Vec<RawTicket>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTicket {
    symbol: String,
    side: Direction,
    entry: String,
    sl: String,
    tp1: String,
    tp2: String,
    triggered_at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Direction {
    Long,
    Short,
}

/// Convert a decimal price to cTrader units without rounding.
fn price(raw: &str) -> Result<i64> {
    let (whole, fraction) = match raw.split_once('.') {
        Some((whole, fraction)) => {
            ensure!(!fraction.is_empty(), "empty fractional price");
            (whole, fraction)
        }
        None => (raw, ""),
    };
    ensure!(
        !whole.is_empty()
            && whole.bytes().all(|c| c.is_ascii_digit())
            && fraction.bytes().all(|c| c.is_ascii_digit()),
        "expected an unsigned decimal price"
    );
    let fraction = fraction.trim_end_matches('0');
    ensure!(fraction.len() <= 5, "price exceeds broker precision");
    let fractional_units = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<i64>()? * 10_i64.pow(5 - fraction.len() as u32)
    };
    let units = whole
        .parse::<i64>()?
        .checked_mul(100_000)
        .and_then(|integer| integer.checked_add(fractional_units))
        .context("price exceeds broker representation")?;
    ensure!(units > 0, "price must be positive");
    Ok(units)
}

pub(super) fn parse(raw: &str, now: DateTime<Utc>) -> Result<Batch> {
    let raw: RawBatch = serde_json::from_str(raw).context("invalid demo batch JSON")?;
    ensure!(
        raw.environment == "DEMO" && raw.account == ACCOUNT,
        "invalid demo account"
    );
    ensure!(
        raw.volume_per_leg == "BROKER_MIN",
        "each leg requires the broker minimum"
    );
    ensure!(
        (1..=16).contains(&raw.id.len())
            && raw
                .id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
        "invalid demo batch ID"
    );
    ensure!(now < raw.expires_at, "batch expired");
    ensure!(
        (1..=10).contains(&raw.orders.len()),
        "expected 1 to 10 tickets"
    );

    let mut seen = HashSet::new();
    let mut orders = Vec::with_capacity(raw.orders.len());
    for ticket in raw.orders {
        let symbol = ticket.symbol;
        ensure!(
            SYMBOLS.contains(&symbol.as_str()),
            "unexpected demo symbol {symbol}"
        );
        ensure!(seen.insert(symbol.clone()), "duplicate ticket for {symbol}");
        ensure!(
            ticket.triggered_at <= now
                && raw.expires_at - ticket.triggered_at <= TimeDelta::hours(6),
            "{symbol} trigger outside session"
        );
        let entry = price(&ticket.entry).with_context(|| format!("{symbol} entry"))?;
        let sl = price(&ticket.sl).with_context(|| format!("{symbol} SL"))?;
        let tp1 = price(&ticket.tp1).with_context(|| format!("{symbol} TP1"))?;
        let tp2 = price(&ticket.tp2).with_context(|| format!("{symbol} TP2"))?;
        let side = match ticket.side {
            Direction::Long => {
                ensure!(
                    sl < entry && entry < tp1 && tp1 < tp2,
                    "{symbol} unordered long levels"
                );
                Side::Buy
            }
            Direction::Short => {
                ensure!(
                    sl > entry && entry > tp1 && tp1 > tp2,
                    "{symbol} unordered short levels"
                );
                Side::Sell
            }
        };
        orders.push(Ticket {
            symbol,
            side,
            entry,
            sl,
            tp1,
            tp2,
            triggered_at: ticket.triggered_at,
        });
    }

    Ok(Batch {
        id: raw.id,
        expires_at: raw.expires_at,
        orders,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn raw() -> Value {
        json!({
            "id":"purple-1", "environment":"DEMO", "account":46130058,
            "expires_at":"2026-12-14T15:30:00Z", "volume_per_leg":"BROKER_MIN",
            "orders":[{"symbol":"AUDJPY","side":"SHORT","entry":"104.963","sl":"105.174",
                "tp1":"104.752","tp2":"104.541","triggered_at":"2026-12-14T12:55:00Z"}]
        })
    }

    fn read(value: &Value) -> Result<Batch> {
        parse(&value.to_string(), "2026-12-14T14:00:00Z".parse().unwrap())
    }

    #[test]
    fn preserves_both_directions_and_original_prices() {
        let mut batch = raw();
        batch["orders"].as_array_mut().unwrap().push(json!({
            "symbol":"XAUUSD","side":"LONG","entry":"3703.22","sl":"3685.16",
            "tp1":"3721.28","tp2":"3739.34","triggered_at":"2026-12-14T12:30:00Z"
        }));
        let parsed = read(&batch).unwrap();
        assert_eq!(parsed.orders[0].side, Side::Sell);
        assert_eq!(parsed.orders[0].entry, 10_496_300);
        assert_eq!(parsed.orders[1].side, Side::Buy);
        assert_eq!(parsed.orders[1].tp2, 373_934_000);
    }

    #[test]
    fn prices_are_positive_exact_and_in_range() {
        for invalid in [
            "NaN",
            "inf",
            "0",
            "-1",
            "1e1",
            ".1",
            "1.",
            "1.000001",
            "92233720368547.75808",
        ] {
            assert!(price(invalid).is_err(), "{invalid}");
        }
        assert_eq!(price("0.000010").unwrap(), 1);
        assert_eq!(price("92233720368547.75807").unwrap(), i64::MAX);
    }

    #[test]
    fn rejects_wrong_scope_or_geometry() {
        for (field, bad) in [
            ("id", json!("a/b")),
            ("account", json!(42)),
            ("environment", json!("LIVE")),
            ("volume_per_leg", json!("2")),
            ("quantity", json!(1)),
            ("expires_at", json!("2026-12-14T14:00:00Z")),
        ] {
            let mut batch = raw();
            batch[field] = bad;
            assert!(read(&batch).is_err(), "{field}");
        }
        for (field, bad) in [
            ("symbol", json!("BTCUSD")),
            ("side", json!("LONG")),
            ("sl", json!("104.963")),
            ("tp2", json!("104.752")),
            ("tp1", json!(104.752)),
            ("units", json!(1)),
            ("triggered_at", json!("2026-12-14T14:00:01Z")),
            ("triggered_at", json!("2026-12-14T09:29:59Z")),
        ] {
            let mut batch = raw();
            batch["orders"][0][field] = bad;
            assert!(read(&batch).is_err(), "{field}");
        }
    }

    #[test]
    fn requires_unique_nonempty_tickets() {
        let mut batch = raw();
        let ticket = batch["orders"][0].clone();
        batch["orders"] = json!([ticket, ticket]);
        assert!(read(&batch).is_err());
        batch["orders"] = json!([]);
        assert!(read(&batch).is_err());
    }
}
