use super::*;

fn crossing() -> (FeedEvent, Quote) {
    let at: DateTime<Utc> = "2026-11-05T08:05:00.123Z".parse().unwrap();
    let ms = at.timestamp_millis();
    let session = orb::window("XAGUSD", at, RangeLength::Five).unwrap();
    (
        FeedEvent {
            id: 42,
            name: "XAGUSD".into(),
            session,
            received: None,
            detected: Instant::now(),
            revision: None,
            recross_of: None,
            side: Some(Dir::Sell),
            trigger_at: Some(at),
            signal: Err("spread_over_quarter_r"),
        },
        Quote {
            bid: 5_200_000,
            ask: 5_203_000,
            bid_ms: ms,
            ask_ms: ms - 100,
        },
    )
}

#[test]
fn quote_latency_proxy_uses_first_eligible_entry_side_once_and_is_never_a_fill() {
    let (event, q) = crossing();
    let (tx, mut rx) = mpsc::channel(8);
    let mut m = Markouts::new(12, &tx);
    let at = event.trigger_at.unwrap();
    m.start(&event, q, 5, None);
    rx.try_recv().unwrap();
    for (delay, bid) in [
        (999, 5_199_990),
        (1001, 5_199_480),
        (1500, 5_190_000),
        (5000, 5_199_000),
        (30000, 5_200_000),
    ] {
        let now = at + chrono::Duration::milliseconds(delay);
        let t = now.timestamp_millis();
        m.observe(
            42,
            "XAGUSD",
            5,
            Quote {
                bid,
                ask: q.ask + 5000,
                bid_ms: t,
                ask_ms: t,
            },
            now,
        );
    }
    let first = rx.try_recv().unwrap().detail;
    assert_eq!(first["entry_latency_proxy"]["delay_ms"], 1001);
    assert_eq!(first["entry_latency_proxy"]["adverse_bps"], 1.0);
    assert_eq!(
        first["entry_latency_proxy"]["basis"],
        "same_side_quote_only"
    );
    assert!(rx.try_recv().unwrap().detail["entry_latency_proxy"].is_null());
}

#[test]
fn no_signal_does_not_create_a_hypothetical_trade() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut recorder = Markouts::new(11, &tx);
    let (mut event, q) = crossing();
    event.trigger_at = None;
    event.side = None;
    event.signal = Err("incomplete_opening_range");
    recorder.start(&event, q, 3, None);
    assert!(rx.try_recv().is_err());
    assert!(recorder.pending.is_empty());
}

#[test]
fn late_quote_cannot_backfill_and_a_lost_feed_finishes_the_rest() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut recorder = Markouts::new(11, &tx);
    let (event, q) = crossing();
    let at = event.trigger_at.unwrap();
    recorder.start(&event, q, 3, None);
    let trigger = rx.try_recv().unwrap();
    assert_eq!(trigger.detail["quote"]["ask_age_ms"], 100);
    assert_eq!(trigger.detail["quote"]["spread_e5"], 3_000);
    assert_ne!(event.signal_id(11), event.signal_id(12));
    // Exactly two seconds of grace. An invalid two-sided book is still ineligible.
    let mut book = Quote {
        bid_ms: q.at() + 7000,
        ask_ms: q.at() + 7000,
        ask: q.bid - 1,
        ..q
    };
    recorder.observe(42, "XAGUSD", 3, book, at + chrono::Duration::seconds(7));
    assert!(rx.try_recv().is_err());
    book.ask = q.ask;
    book.ask_ms = q.at() + 32_000;
    book.bid_ms = q.at() + 30_000;
    recorder.observe(42, "XAGUSD", 3, book, at + chrono::Duration::seconds(32));
    let late = rx.try_recv().unwrap().detail;
    assert_eq!(late["status"], "no_fresh_quote");
    assert_eq!(late["horizon_s"], 5);
    assert!(late["quote"].is_null() && late["executable_move_bps"].is_null());
    let right = rx.try_recv().unwrap().detail;
    assert_eq!(right["horizon_s"], 30);
    assert_eq!(right["delay_ms"], 2000);
    assert_eq!(right["status"], "observed");
    recorder.advance(
        at + chrono::Duration::seconds(33),
        Some("quote_stream_lagged"),
    );
    let lost = rx.try_recv().unwrap().detail;
    assert_eq!(lost["horizon_s"], 60);
    assert_eq!(lost["status"], "quote_stream_lagged");
    assert!(lost["signed_mid_move_bps"].is_null());
    assert!(recorder.pending.is_empty());
}

#[test]
fn saturated_and_closed_evidence_queues_do_not_keep_or_retry_samples() {
    let (tx, rx) = mpsc::channel(1);
    let mut recorder = Markouts::new(11, &tx);
    let (event, q) = crossing();
    recorder.start(&event, q, 3, None);
    recorder.advance(event.session.close, None);
    assert!(recorder.pending.is_empty());
    assert_eq!(rx.len(), 1);
    drop(rx);
    recorder.start(&event, q, 3, None);
    recorder.advance(event.session.close, None);
    assert!(recorder.pending.is_empty());
}

#[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
async fn report_joins_out_of_order_receipts_and_preserves_missing_samples(pool: PgPool) {
    const QUERY: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../ops/monitoring/orb_markouts.sql"
    ));
    let (tx, rx) = mpsc::channel(8);
    let (event, q) = crossing();
    let at = event.trigger_at.unwrap();
    {
        let mut recorder = Markouts::new(11, &tx);
        recorder.start(&event, q, 3, None);
        recorder.observe(
            42,
            "XAGUSD",
            3,
            Quote {
                bid_ms: q.at() + 5000,
                ask_ms: q.at() + 5000,
                ..q
            },
            at + chrono::Duration::seconds(5),
        );
        recorder.advance(at + chrono::Duration::seconds(33), None);
        // End this connection early, leaving no sixty-second receipt.
    }
    drop(tx);
    let id = event.signal_id(11).unwrap();
    for account in [11_i64, 12] {
        jiaoyi_store::upsert_account(&pool, account, Environment::Demo)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO trading_decisions(account_id,symbol,kind,reason,at,detail)
            VALUES ($1,'XAGUSD','opening_range_decision','spread_over_quarter_r',$2,$3)",
        )
        .bind(account)
        .bind(at)
        .bind(json!({"signal_id":id,"trigger_at":at,"side":"sell"}))
        .execute(&pool)
        .await
        .unwrap();
    }
    Evidence::persist(&pool, 11, rx).await;
    // A repeated delivery must not count as a second opportunity.
    sqlx::query(
        "INSERT INTO trading_decisions(account_id,symbol,kind,reason,at,detail)
         SELECT account_id,symbol,kind,reason,at,detail FROM trading_decisions
         WHERE account_id=11 AND kind='opening_range_markout'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let rows = sqlx::query(QUERY)
        .bind(11_i64)
        .bind(at)
        .bind(at + chrono::Duration::milliseconds(1))
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(!rows[0].get::<bool, _>("conflicting_receipts"));
    assert_eq!(rows[2].get::<&str, _>("side"), "sell");
    assert_eq!(rows[0].get::<&str, _>("decision"), "spread_over_quarter_r");
    assert!(rows[0].get::<Option<String>, _>("broker_outcome").is_none());
    assert_eq!(rows[0].get::<Value, _>("trigger_quote")["bid_e5"], q.bid);
    assert_eq!(rows[0].get::<i32, _>("horizon_s"), 5);
    assert!(rows[0].get::<f64, _>("executable_move_bps") < 0.);
    assert_eq!(rows[1].get::<&str, _>("observation"), "no_fresh_quote");
    assert!(rows[2].get::<Option<String>, _>("observation").is_none());
    for row in &rows[1..] {
        assert!(row.get::<Option<f64>, _>("executable_move_bps").is_none());
    }
    let outside = sqlx::query(QUERY)
        .bind(11_i64)
        .bind(event.session.open)
        .bind(at)
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(outside.is_empty());

    // Conflicting decisions cannot be promoted to a submission or a fill.
    sqlx::query(
        "INSERT INTO trading_decisions(account_id,symbol,kind,reason,at,detail)
         SELECT account_id,symbol,kind,'sent',at,detail FROM trading_decisions
         WHERE account_id=11 AND kind='opening_range_decision'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let ambiguous = sqlx::query(QUERY)
        .bind(11_i64)
        .bind(at)
        .bind(at + chrono::Duration::milliseconds(1))
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ambiguous.len(), 3);
    for row in ambiguous {
        assert!(row.get::<bool, _>("conflicting_receipts"));
        assert!(row.get::<Option<String>, _>("decision").is_none());
    }
}

#[test]
fn recross_cannot_jump_gaps_or_retry_a_second_wide_spread() {
    let (event, t) = crossing();
    let at = t.at();
    let quote = |ms, bid, ask| Quote {
        bid,
        ask,
        bid_ms: at + ms,
        ask_ms: at + ms,
    };
    for (delay, expected) in [
        (2201, "incomplete_evidence"),
        (200, "spread_over_quarter_r"),
    ] {
        let mut probe = Recross {
            session: event.session,
            bounds: (100_000, 101_000),
            digits: 5,
            previous: at,
            inside: None,
            outcome: None,
        };
        for q in [
            quote(100, 100_001, 100_002),
            quote(delay, 101_002, 102_500),
            quote(delay + 10, 101_002, 101_003),
        ] {
            probe.observe(Dir::Buy, at, q, q.at(), 5);
        }
        assert_eq!(probe.outcome.unwrap()["status"], expected);
    }
}
