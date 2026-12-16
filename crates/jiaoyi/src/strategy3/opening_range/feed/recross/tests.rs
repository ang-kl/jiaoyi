use super::*;

fn fixture() -> (FeedEvent, Quote, Metadata) {
    let at: DateTime<Utc> = "2026-12-16T00:05:01Z".parse().unwrap();
    let event = FeedEvent {
        id: 15,
        name: "USDJPY".to_string(),
        session: cash_session("USDJPY", at).unwrap(),
        received: Some(Instant::now()),
        trigger_at: Some(at),
        detected: Instant::now(),
        side: Some(Dir::Buy),
        revision: Some(7),
        recross_of: None,
        signal: Err("spread_over_quarter_r"),
    };
    let q = quote(at.timestamp_millis(), 16_020_100, 16_030_100);
    let metadata = (event.name.clone(), 3, 1000);
    assert!(Candidate::after_veto(1, &event, &metadata, Some(BOUNDS), q).is_some());
    (event, q, metadata)
}
const BOUNDS: (i64, i64) = (16_000_000, 16_020_000);
fn quote(ms: i64, bid: i64, ask: i64) -> Quote {
    Quote {
        bid,
        ask,
        bid_ms: ms,
        ask_ms: ms,
    }
}
fn at(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap()
}

#[test]
fn only_a_proven_cash_detector_spread_failure_is_eligible() {
    let (mut first, q, metadata) = fixture();
    for code in [
        "ENTRY_EXPIRED",
        "incomplete_opening_range",
        "rejected",
        "timeout",
        "cost_ge_r",
        "unresolved_open",
    ] {
        first.signal = Err(code);
        assert!(Candidate::after_veto(1, &first, &metadata, Some(BOUNDS), q).is_none());
    }
    first.signal = Err("spread_over_quarter_r");
    let narrow = quote(q.at(), 16_020_100, 16_020_200);
    assert!(Candidate::after_veto(1, &first, &metadata, Some(BOUNDS), narrow).is_none());
    assert!(Candidate::after_veto(1, &first, &metadata, None, q).is_none());
    first.recross_of = Some("old".into());
    assert!(Candidate::after_veto(1, &first, &metadata, Some(BOUNDS), q).is_none());
    first.recross_of = None;
    first.name = "BTCUSD".to_string();
    assert!(
        Candidate::after_veto(1, &first, &(first.name.clone(), 3, 1), Some(BOUNDS), q).is_none()
    );
}

#[test]
fn context_gaps_opposite_break_and_second_wide_cross_end_the_opportunity() {
    let (first, q, metadata) = fixture();
    let start = q.at();
    let inside = quote(start + 100, 16_010_100, 16_010_200);
    let outside = quote(start + 200, 16_020_100, 16_020_200);
    let mut other = metadata.clone();
    other.2 += 100;
    for (next, spec, rev, ms, expected) in [
        (outside, &metadata, 8, start + 200, "context_changed"),
        (
            Quote {
                ask_ms: start + 99,
                ..outside
            },
            &metadata,
            7,
            start + 200,
            "incomplete_evidence",
        ),
        (outside, &other, 7, start + 200, "context_changed"),
        (outside, &metadata, 7, start + 2201, "incomplete_evidence"),
        (
            quote(start + 2101, outside.bid, outside.ask),
            &metadata,
            7,
            start + 2101,
            "incomplete_evidence",
        ),
        (
            quote(start + 200, 15_999_000, 15_999_100),
            &metadata,
            7,
            start + 200,
            "opposite_break",
        ),
        (
            quote(start + 200, q.bid, q.ask),
            &metadata,
            7,
            start + 200,
            "spread_over_quarter_r",
        ),
        (
            quote(start + 100, outside.bid, outside.ask),
            &metadata,
            7,
            start + 100,
            "ambiguous_or_expired_cross",
        ),
        (outside, &metadata, 7, start + 60_000, "window_ended"),
    ] {
        let mut c = Candidate::after_veto(1, &first, &metadata, Some(BOUNDS), q).unwrap();
        assert!(c
            .observe(&metadata, inside, at(inside.at()), Instant::now(), 7)
            .is_none());
        let outcome = c.observe(spec, next, at(ms), Instant::now(), rev).unwrap();
        assert_eq!(outcome.err(), Some(expected));
    }
}

#[test]
fn oldest_side_and_window_expiry_cap_dispatch_time() {
    let (first, q, metadata) = fixture();
    for (delay, remaining) in [(1_200, 1_100), (59_900, 100)] {
        let mut c = Candidate::after_veto(1, &first, &metadata, Some(BOUNDS), q).unwrap();
        for ms in (100..delay - 900).step_by(1_000) {
            let inside = quote(q.at() + ms, 16_010_100, 16_010_200);
            assert!(c
                .observe(&metadata, inside, at(inside.at()), Instant::now(), 7)
                .is_none());
        }
        // Ask leads the bid by 900ms. A later bid completes the crossing.
        let ask_first = quote(q.at() + delay - 900, 16_010_100, 16_020_200);
        assert!(c
            .observe(&metadata, ask_first, at(ask_first.at()), Instant::now(), 7)
            .is_none());
        let mut cross = quote(q.at() + delay, 16_020_100, 16_020_200);
        cross.ask_ms = q.at() + delay - 900;
        let checked = Instant::now();
        let event = c
            .observe(&metadata, cross, at(cross.at()), checked, 7)
            .unwrap()
            .unwrap();
        let (setup, _, deadline) = event.signal.unwrap();
        assert_eq!(deadline - checked, Duration::from_millis(remaining));
        assert_eq!(setup.side, Dir::Buy);
        assert_eq!(setup.entry, cross.ask);
    }
}
