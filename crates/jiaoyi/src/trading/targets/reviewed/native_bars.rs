//! The reviewed target uses M15 high/low/close for ATR, and actual recent
//! M5 closes for direction. A missing older M5 need not be reconstructed
//! if the broker supplies the entire closed M15 series directly.
use super::{classify, AccountSession, Job, Side, Trend};
use anyhow::Context;
use chrono::{DateTime, Duration, Utc};
use jiaoyi_ctrader::{decode_bar, messages::ProtoOaTrendbarPeriod::M15, DailyBar};
use rust_decimal::prelude::ToPrimitive;

struct Window {
    gap: DateTime<Utc>,
    start: DateTime<Utc>,
    until: DateTime<Utc>,
}

fn valid(b: &DailyBar) -> bool {
    b.low > rust_decimal::Decimal::ZERO
        && b.low <= b.open.min(b.close)
        && b.high >= b.open.max(b.close)
        && b.tick_volume > 0
}

fn window(bars: &[DailyBar], slots: &[DateTime<Utc>], end: DateTime<Utc>) -> Option<Window> {
    if slots.len() != 72
        || bars.len() != 71
        || end.timestamp().rem_euclid(300) != 0
        || slots.windows(2).any(|w| w[0] >= w[1])
        || bars.windows(2).any(|w| w[0].open_time >= w[1].open_time)
        || bars
            .iter()
            .any(|b| !valid(b) || slots.binary_search(&b.open_time).is_err())
    {
        return None;
    }
    // Both completed-hour boundaries and the short horizon must be
    // directly observed. Never use the slower series to cover a recent gap.
    for (i, b) in bars.iter().rev().take(24).enumerate() {
        if b.open_time != end - Duration::minutes(5 * (i as i64 + 1)) {
            return None;
        }
    }
    let gap = *slots
        .iter()
        .find(|&&t| bars.binary_search_by_key(&t, |b| b.open_time).is_err())?;
    let start = DateTime::from_timestamp((slots[0].timestamp() + 899).div_euclid(900) * 900, 0)?;
    let until = DateTime::from_timestamp(end.timestamp().div_euclid(900) * 900, 0)?;
    (gap >= start && gap < end - Duration::hours(2) && until - start <= Duration::hours(7))
        .then_some(Window { gap, start, until })
}

fn checked_trend(
    window: &Window,
    bars: &[DailyBar],
    slots: &[DateTime<Utc>],
    m15: &[DailyBar],
    end: DateTime<Utc>,
    side: Side,
) -> Option<(Trend, f64)> {
    if (window.until - window.start) != Duration::minutes(15 * m15.len() as i64) {
        return None;
    }
    let (mut h, mut l, mut c) = (vec![], vec![], vec![]);
    for (i, b) in m15.iter().enumerate() {
        let at = window.start + Duration::minutes(15 * i as i64);
        let until = at + Duration::minutes(15);
        if b.open_time != at || !valid(b) {
            return None;
        }
        let group = &bars[bars.partition_point(|m| m.open_time < at)
            ..bars.partition_point(|m| m.open_time < until)];
        let first = group.first()?;
        let last = group.last()?;
        // Every observable price must agree, including both boundaries
        // wherever they exist. Reject a feed change or an inconsistent bar.
        if (first.open_time == at && first.open != b.open)
            || (last.open_time + Duration::minutes(5) == until && last.close != b.close)
            || group.iter().any(|m| m.high > b.high || m.low < b.low)
            || (group.len() == 3
                && (group.iter().map(|m| m.high).max()? != b.high
                    || group.iter().map(|m| m.low).min()? != b.low))
        {
            return None;
        }
        // Match the normal ATR seed exactly. Groups straddling a full
        // scheduled closure were never part of that seed.
        if slots.partition_point(|s| *s < until) - slots.partition_point(|s| *s < at) == 3 {
            h.push(b.high.to_f64()?);
            l.push(b.low.to_f64()?);
            c.push(b.close.to_f64()?);
        }
    }
    classify(bars, end, side, &h, &l, &c)
}

pub(super) async fn review(
    session: &AccountSession<'_>,
    job: &Job,
    bars: &[DailyBar],
    slots: &[DateTime<Utc>],
) -> anyhow::Result<(Trend, f64)> {
    let span = window(bars, slots, job.end)
        .context("M5 review requires intact recent bars and a single older gap")?;
    let raw = session
        .review_m15_bars(job.id, span.start, span.until)
        .await?;
    let mut native = raw
        .iter()
        .map(|b| decode_bar(b, M15))
        .collect::<Result<Vec<_>, _>>()?;
    native.sort_by_key(|b| b.open_time);
    let result =
        checked_trend(&span, bars, slots, &native, job.end, job.side).with_context(|| {
            format!(
                "incomplete or conflicting broker M15 series for M5 gap at {}",
                span.gap
            )
        })?;
    tracing::info!(symbol=%job.ticket.symbol(),gap=%span.gap,end=%job.end,
        bars=native.len(),"reviewed TP2 verified with closed broker M15 history");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::{review_slots, session_trend};
    use super::*;

    fn fixture(end: DateTime<Utc>) -> (Vec<DateTime<Utc>>, Vec<DailyBar>, Vec<DailyBar>) {
        let slots = review_slots(None, end).unwrap();
        let m5: Vec<_> = slots
            .iter()
            .enumerate()
            .map(|(i, &open_time)| {
                let p = 100 + i as i64;
                DailyBar {
                    open_time,
                    date: open_time.date_naive(),
                    open: p.into(),
                    close: (p + 1).into(),
                    low: (p - 1).into(),
                    high: (p + 2).into(),
                    tick_volume: 40,
                }
            })
            .collect();
        let m15 = m5
            .windows(3)
            .filter(|g| g[0].open_time.timestamp().rem_euclid(900) == 0)
            .map(|g| DailyBar {
                high: g[2].high,
                close: g[2].close,
                tick_volume: 120,
                ..g[0].clone()
            })
            .collect();
        (slots, m5, m15)
    }

    #[test]
    fn native_atr_and_direction_equal_the_full_series_for_every_hour_phase() {
        let start = "2025-01-06T14:00:00Z".parse::<DateTime<Utc>>().unwrap();
        for phase in 0..12 {
            let end = start + Duration::minutes(5 * phase);
            let (slots, all, m15) = fixture(end);
            for side in [Side::Buy, Side::Sell] {
                let expected = session_trend(&all, end, side, &slots).unwrap();
                for missing in 3..48 {
                    let mut bars = all.clone();
                    bars.remove(missing);
                    assert!(session_trend(&bars, end, side, &slots).is_none());
                    let span = window(&bars, &slots, end).unwrap();
                    assert_eq!(span.gap, slots[missing]);
                    assert_eq!(
                        checked_trend(&span, &bars, &slots, &m15, end, side),
                        Some(expected)
                    );
                }
            }
        }
    }

    #[test]
    fn missing_recent_or_repeated_bars_and_invalid_five_minute_prices_stay_held() {
        let end = "2025-01-06T14:05:00Z".parse::<DateTime<Utc>>().unwrap();
        let (slots, all, _) = fixture(end);
        for i in 48..72 {
            let mut bars = all.clone();
            bars.remove(i);
            assert!(window(&bars, &slots, end).is_none());
        }
        let mut bars = all.clone();
        bars.remove(29);
        assert!(window(&bars[..70], &slots, end).is_none());
        bars[30] = bars[29].clone();
        assert!(window(&bars, &slots, end).is_none());
        bars[30] = all[31].clone();
        bars[30].low = bars[30].high;
        assert!(window(&bars, &slots, end).is_none());
    }

    #[test]
    fn require_every_closed_quarter_and_exact_overlap_on_both_sides_of_the_gap() {
        let end = "2025-01-06T14:10:00Z".parse::<DateTime<Utc>>().unwrap();
        let (slots, mut bars, m15) = fixture(end);
        bars.remove(32);
        let span = window(&bars, &slots, end).unwrap();
        let check = |b: &[DailyBar]| checked_trend(&span, &bars, &slots, b, end, Side::Buy);
        assert!(check(&m15).is_some());
        assert!(check(&m15[1..]).is_none());
        for n in 0..7 {
            let mut bad = m15.clone();
            match n {
                0 => bad[10].high = bad[10].close,
                1 => bad[2].high += rust_decimal::Decimal::ONE,
                2 => bad[10].open += rust_decimal::Decimal::ONE,
                3 => bad[10].close -= rust_decimal::Decimal::ONE,
                4 => bad[11] = bad[10].clone(),
                5 => bad.last_mut().unwrap().open_time = span.until,
                _ => bad[14].tick_volume = 0,
            }
            assert!(check(&bad).is_none(), "case {n}");
        }
    }
}
