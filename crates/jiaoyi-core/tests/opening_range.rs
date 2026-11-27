use chrono::{DateTime, Utc};
use jiaoyi_core::{
    opening_range::{window, OpeningRange, Quote, RangeLength},
    strategy3::targets::Dir,
};

fn start() -> DateTime<Utc> {
    "2026-11-27T14:30:00Z".parse().unwrap()
}
fn quote(t: i64, bid: i64, ask: i64) -> Quote {
    Quote {
        bid,
        ask,
        bid_ms: t,
        ask_ms: t,
    }
}
fn warmed(length: RangeLength) -> (OpeningRange, i64) {
    let open = start();
    let mut r = OpeningRange::new(window("NAS100", open, length).unwrap(), length);
    let freeze = open.timestamp_millis() + length.minutes() * 60_000;
    for t in (open.timestamp_millis()..freeze).step_by(1_000) {
        let (bid, ask) = if t == open.timestamp_millis() {
            (100_000, 100_010)
        } else {
            (100_990, 101_000)
        };
        assert!(r.observe(t, quote(t, bid, ask), 5).is_none());
    }
    (r, freeze)
}
#[test]
fn both_sides_use_the_completed_range_and_send_once() {
    for length in [RangeLength::Five, RangeLength::Fifteen] {
        for (side, bid, ask) in [(Dir::Buy, 101_020, 101_030), (Dir::Sell, 99_970, 99_980)] {
            let (mut r, t) = warmed(length);
            let s = r.observe(t, quote(t, bid, ask), 5).unwrap().unwrap();
            assert_eq!(s.side, side);
            assert_eq!((s.low, s.high), (100_000, 101_000));
            assert_eq!((s.stop_distance, s.target_distance), (280, 420));
            assert_eq!(s.exit_at.timestamp_millis(), t + 45 * 60_000);
            assert!(r.observe(t + 1, quote(t + 1, bid, ask), 5).is_none());
        }
    }
}
#[test]
fn requires_both_sides_and_rejects_a_first_cross_after_a_gap() {
    let (mut r, t) = warmed(RangeLength::Five);
    assert!(r
        .observe(
            t,
            Quote {
                bid_ms: t - 2001,
                ..quote(t, 101_020, 101_030)
            },
            5
        )
        .is_none());
    assert!(
        r.observe(t, quote(t, 101_000, 101_500), 5).is_none(),
        "ask alone above range"
    );
    assert!(
        r.observe(t + 1, quote(t + 2, 101_020, 101_030), 5)
            .is_none(),
        "future quote"
    );
    assert_eq!(
        r.observe(t + 2001, quote(t + 2001, 101_020, 101_030), 5)
            .unwrap()
            .unwrap_err(),
        "cross_after_quote_gap"
    );
}
#[test]
fn rejects_partial_range_and_wide_spread_and_expires_without_a_trade() {
    let s = window("NAS100", start(), RangeLength::Five).unwrap();
    let mut late = OpeningRange::new(s, RangeLength::Five);
    let ts = s.open.timestamp_millis() + 12_000;
    assert_eq!(
        late.observe(ts, quote(ts, 100, 105), 5)
            .unwrap()
            .unwrap_err(),
        "incomplete_opening_range"
    );
    let (mut wide, t) = warmed(RangeLength::Five);
    assert_eq!(
        wide.observe(t, quote(t, 101_001, 102_500), 5)
            .unwrap()
            .unwrap_err(),
        "spread_over_quarter_r"
    );
    let (mut expire, t) = warmed(RangeLength::Five);
    let end = t + 90 * 60_000;
    assert_eq!(
        expire
            .observe(end, quote(end, 101_001, 101_010), 5)
            .unwrap()
            .unwrap_err(),
        "window_expired_without_cross"
    );
}
#[test]
fn uses_local_exchange_opens_during_mismatched_dst_weeks() {
    let check =
        |name, at: &str| window(name, at.parse().unwrap(), RangeLength::Five).map(|s| s.open);
    for (symbol, t) in [
        ("XAUUSD", "2026-03-16T08:00:00Z"),
        ("XAGUSD", "2026-03-16T13:30:00Z"),
        ("NAS100", "2026-11-27T14:30:00Z"),
    ] {
        assert_eq!(check(symbol, t), Some(t.parse().unwrap()));
    }
    assert_eq!(check("NAS100", "2026-03-16T08:00:00Z"), None);
    assert_eq!(check("XAUUSD", "2026-11-28T08:00:00Z"), None);
    assert_eq!(check("BTCUSD", "2026-11-27T14:30:00Z"), None);
}
