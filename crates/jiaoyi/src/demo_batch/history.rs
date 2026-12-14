use anyhow::{anyhow, ensure, Context, Result};
use chrono::{DateTime, Utc};
use jiaoyi_core::research::s3_ticks::Tick;
use jiaoyi_ctrader::{tickdata::QuoteSide, trading::Side, AccountSession};

use super::input::Ticket;
use crate::broker_backtest::{bounded_ticks, TickBudget};

// Include the five-minute bar whose close triggered the setup, so an unchanged
// executable quote is carried into the window even without a tick at its open.
const TRIGGER_BAR_MS: i64 = 5 * 60 * 1_000;

fn exit_quote(side: Side) -> QuoteSide {
    match side {
        Side::Buy => QuoteSide::Bid,
        Side::Sell => QuoteSide::Ask,
    }
}

pub(super) async fn validate(
    session: &AccountSession<'_>,
    symbol_id: i64,
    ticket: &Ticket,
    now: DateTime<Utc>,
) -> Result<()> {
    let start = ticket.triggered_at.timestamp_millis();
    let end = now.timestamp_millis();
    ensure!(end >= start, "trigger is in the future");
    let quote = exit_quote(ticket.side);
    // The reader returns ticks oldest first and refuses unresolved truncation,
    // decode failures and exhausted page/row budgets. Empty complete windows
    // between price updates are legitimate, particularly on commodity feeds.
    let ticks = bounded_ticks(
        session,
        symbol_id,
        quote,
        start - TRIGGER_BAR_MS,
        end,
        &mut TickBudget::default(),
    )
    .await
    .map_err(|reason| anyhow!("{} {} history: {reason}", ticket.symbol, quote.as_str()))?;
    check_path(&ticks, start, ticket.side, ticket.sl, ticket.tp1)
        .with_context(|| format!("{} {} history", ticket.symbol, quote.as_str()))
}

fn check_path(ticks: &[Tick], start: i64, side: Side, sl: i64, tp1: i64) -> Result<()> {
    let first = ticks.partition_point(|tick| tick.ts_ms < start);
    // If the broker updated exactly at the trigger, inspect every update in
    // that millisecond. Otherwise the most recent earlier quote was in force.
    let begin = if ticks.get(first).is_some_and(|tick| tick.ts_ms == start) {
        first
    } else {
        first
            .checked_sub(1)
            .context("missing executable quote at trigger")?
    };
    for tick in &ticks[begin..] {
        let (stop, target) = match side {
            Side::Buy => (tick.price_e5 <= sl, tick.price_e5 >= tp1),
            Side::Sell => (tick.price_e5 >= sl, tick.price_e5 <= tp1),
        };
        ensure!(
            !stop,
            "SL reached at {} (price_e5 {})",
            tick.ts_ms.max(start),
            tick.price_e5
        );
        ensure!(
            !target,
            "TP1 reached at {} (price_e5 {})",
            tick.ts_ms.max(start),
            tick.price_e5
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick(ts_ms: i64, price_e5: i64) -> Tick {
        Tick { ts_ms, price_e5 }
    }

    #[test]
    fn executable_quote_and_inclusive_levels_follow_the_exit_side() {
        assert_eq!(exit_quote(Side::Buy), QuoteSide::Bid);
        assert_eq!(exit_quote(Side::Sell), QuoteSide::Ask);
        for (side, sl, tp1) in [(Side::Buy, 90, 110), (Side::Sell, 110, 90)] {
            for (price, level) in [(sl, "SL"), (tp1, "TP1")] {
                let err =
                    check_path(&[tick(99, 100), tick(120, price)], 100, side, sl, tp1).unwrap_err();
                assert!(err.to_string().contains(level));
            }
        }
    }

    #[test]
    fn path_requires_a_known_quote_at_the_trigger() {
        assert!(check_path(&[], 100, Side::Buy, 90, 110).is_err());
        assert!(check_path(&[tick(101, 100)], 100, Side::Buy, 90, 110).is_err());
        assert!(check_path(&[tick(99, 90)], 100, Side::Buy, 90, 110).is_err());
        assert!(check_path(&[tick(100, 110), tick(100, 100)], 100, Side::Buy, 90, 110).is_err());
    }

    #[test]
    fn quiet_intervals_keep_the_last_quote_and_pretrigger_crossings_do_not_count() {
        let ticks = [tick(85, 85), tick(99, 100), tick(600_000, 101)];
        assert!(check_path(&ticks, 100, Side::Buy, 90, 110).is_ok());
        assert!(check_path(&[tick(99, 89), tick(100, 100)], 100, Side::Buy, 90, 110).is_ok());
    }
}
