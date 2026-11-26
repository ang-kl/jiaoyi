//! Simulated broker book and wire quotes through S3 and the shadow observer.
use super::*;
use crate::breakout_shadow::{
    test_support::{wait_for_closed_feed, Captured},
    Observer,
};
use chrono::Duration as TimeDelta;
use jiaoyi_core::{secret::Secret, universe::Resolution};
use jiaoyi_ctrader::{messages as pb, testkit::FakeBroker};

#[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
async fn open_silver_reserves_gold_while_shadow_records_one_buy_and_broker_gets_no_orders(
    pool: PgPool,
) {
    const ACCOUNT: i64 = 71;
    const GOLD: i64 = 4;
    const SILVER: i64 = 5;
    const FLAT: u64 = 350_000_000;
    const SPREAD: u64 = 10_000;

    jiaoyi_store::upsert_account(&pool, ACCOUNT, Environment::Demo)
        .await
        .unwrap();
    let run = jiaoyi_store::start_run(&pool, ACCOUNT).await.unwrap();
    for (id, symbol) in [(GOLD, "XAUUSD"), (SILVER, "XAGUSD")] {
        jiaoyi_store::record_resolution(
            &pool,
            run,
            ACCOUNT,
            symbol,
            AssetClass::Metal,
            &Resolution::Resolved { symbol_id: id },
        )
        .await
        .unwrap();
    }
    jiaoyi_store::finish_run(&pool, run, "ok", &Default::default())
        .await
        .unwrap();

    // 17 flat minutes, a break, a two-second hold and the next executable
    // quote. Repeat the entry quote at the same receipt time to exercise dedup.
    let path: Vec<_> = (-1020..0)
        .step_by(10)
        .map(|sec| (sec, FLAT))
        .chain([0, 2, 3, 3, 4, 5].map(|sec| (sec, FLAT + 100_000)))
        .collect();
    let fake = FakeBroker {
        account_id: ACCOUNT,
        quotes: HashMap::from([(
            GOLD,
            path.iter()
                .map(|&(_, bid)| (Some(bid), Some(bid + SPREAD)))
                .collect(),
        )]),
        ..Default::default()
    };
    let positions = fake.positions.clone();
    let (conn, broker_log) = fake.spawn();
    let allowlist = Allowlist::parse(Some("71")).unwrap();
    let session = conn
        .account_auth(&allowlist.permit(ACCOUNT).unwrap(), &Secret::new("test"))
        .await
        .unwrap();
    let mut trader = Trader::with_entry_policy(
        &pool,
        &allowlist,
        Environment::Demo,
        &session,
        crate::config::EntryPolicy::default(),
    )
    .await
    .unwrap();
    trader.reconcile(Utc::now()).await.unwrap();
    assert_eq!(trader.peer_id(GOLD), Some(SILVER));
    assert_eq!(trader.pair_entry_refusal(GOLD), None);
    positions.lock().unwrap().push(pb::ProtoOaPosition {
        position_id: 87,
        position_status: 1,
        trade_data: pb::ProtoOaTradeData {
            symbol_id: SILVER,
            trade_side: 2,
            volume: 100,
            label: Some("jiaoyi-s1".into()),
            ..Default::default()
        },
        price: Some(50.0),
        stop_loss: Some(51.0),
        ..Default::default()
    });
    trader.reconcile(Utc::now()).await.unwrap();
    assert_eq!(trader.pair_entry_refusal(GOLD), Some(PAIR_OCCUPANCY));

    let (signals, _capture) = Captured::install();
    let (replay, receiver) = tokio::sync::broadcast::channel(256);
    let (_stop, shutdown) = crate::shutdown::channel();
    trader.breakout_shadow = Some(Observer::start(
        receiver,
        ACCOUNT,
        Environment::Demo,
        conn.entry_generation(),
        trader
            .syms
            .values()
            .map(|s| (s.id, s.name.clone()))
            .collect(),
        shutdown,
    ));

    let mut wire = conn.spot_events();
    session.subscribe_spots(&[GOLD]).await.unwrap();
    trader.sample_shadow_reservations(trader.book_is_current());
    // Anchor the replay to the actor's actual sample. Scheduler delays cannot
    // make the entry stale or place it before the sample when rounding to us.
    let sampled_at = trader
        .breakout_shadow
        .as_ref()
        .unwrap()
        .reservations()
        .at(GOLD, Utc::now())
        .sampled_at
        .unwrap();
    let entry_at = sampled_at + TimeDelta::milliseconds(100);
    let breach_at = entry_at - TimeDelta::seconds(3);
    // Drive S3 in an open London metals window even when CI runs on a weekend.
    let session_clock: DateTime<Utc> = "2026-11-09T09:00:00Z".parse().unwrap();
    let actor_offset = session_clock - entry_at;
    tokio::time::timeout(Duration::from_secs(10), async {
        for (offset, _) in path {
            let mut spot = wire.recv().await.unwrap();
            // The fake sends real protobuf events in a burst. Replay the receipt
            // clock for both consumers so the test need not run for 17 minutes.
            spot.received_at = breach_at + TimeDelta::seconds(offset);
            let ev = &spot.event;
            trader
                .on_quote(
                    ev.symbol_id,
                    ev.bid.map(|p| p as f64 / 100_000.0),
                    ev.ask.map(|p| p as f64 / 100_000.0),
                    spot.received_at + actor_offset,
                )
                .await
                .unwrap();
            replay.send(spot).unwrap();
        }
    })
    .await
    .expect("broker must deliver every scripted quote");
    drop(replay);
    wait_for_closed_feed(trader.breakout_shadow.as_mut().unwrap()).await;

    let refused: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM trading_decisions
         WHERE account_id = $1 AND symbol = 'XAUUSD' AND kind = 's3_skip' AND reason = $2)",
    )
    .bind(ACCOUNT)
    .bind(PAIR_OCCUPANCY)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        refused,
        "the order-capable trader must reach the metals reservation gate"
    );

    let log = signals.text();
    let rows: Vec<_> = log
        .lines()
        .filter(|line| line.contains("breakout shadow signal"))
        .collect();
    assert_eq!(rows.len(), 1, "{log}");
    let signal = rows[0];
    for field in [
        "symbol=\"XAUUSD\"",
        "side=\"buy\"",
        "reservation_state=\"peer_occupied_at_sample\"",
        "price_basis=\"hypothetical_next_quote\"",
    ] {
        assert!(signal.contains(field), "missing {field}: {signal}");
    }
    assert!(
        signal.contains(&format!("entry_us={}", entry_at.timestamp_micros())),
        "{signal}"
    );
    let session_id = signal
        .split("session_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .trim_matches('"');
    let event_id = format!(
        "event_id={ACCOUNT}/{session_id}/{GOLD}/{}/high/continuation",
        breach_at.timestamp_micros()
    );
    assert!(signal.contains(&event_id), "{signal}");
    let broker = broker_log.lock().unwrap();
    assert!(broker
        .payload_types
        .contains(&(pb::ProtoOaPayloadType::ProtoOaReconcileReq as u32)));
    assert!(!broker
        .payload_types
        .contains(&(pb::ProtoOaPayloadType::ProtoOaNewOrderReq as u32)));
    assert!(broker
        .payload_types
        .contains(&(pb::ProtoOaPayloadType::ProtoOaSubscribeSpotsReq as u32)));
    assert!(broker.orders.is_empty());
    assert!(broker.amends.is_empty() && broker.closes.is_empty());
}
