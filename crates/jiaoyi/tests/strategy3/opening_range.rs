use super::metals_coholding::{metal_fixture, GOLD, SILVER};
use super::*;

const ORB: EntryPolicy = EntryPolicy {
    opening_range_account: Some(DEMO),
    ..ALL_ENTRIES
};

async fn cross(t: &mut WireTrader<'_, '_>, open: DateTime<Utc>) {
    // Alternate through a 455-point range and finish just inside its high.
    for sec in (0..300).step_by(10).chain([299]) {
        let bid = if sec == 0 { OPEN } else { 60_450. };
        t.on_quote(
            GOLD,
            Some(bid),
            Some(bid + 5.),
            open + Duration::seconds(sec),
        )
        .await
        .unwrap();
    }
    t.on_quote(
        GOLD,
        Some(60_456.),
        Some(60_461.),
        open + Duration::minutes(5),
    )
    .await
    .unwrap();
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_live_protected_manual_silver_gold_fill_and_time_exit(pool: PgPool) {
    let (mut f, _) = metal_fixture(&pool).await;
    f.grant.as_mut().unwrap()[0].is_live = Some(true);
    store::upsert_account(&pool, DEMO, Environment::Live)
        .await
        .unwrap();
    let mut manual = s3_position(9090, 1, OPEN);
    manual.trade_data.label = None;
    manual.trade_data.symbol_id = SILVER;
    f.positions.lock().unwrap().push(manual);
    f.fill_quotes.insert(GOLD, (60_456., 60_461.));
    let open: DateTime<Utc> = "2026-11-27T08:00:00Z".parse().unwrap();
    with_trader!(&pool, f, Environment::Live, ORB, |t, log| {
        cross(&mut t, open).await;
        let why: Vec<String> = sqlx::query_scalar(
            "SELECT reason FROM trading_decisions WHERE kind='opening_range_decision' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(orders(&log).len(), 1, "{why:?}");
        let row: (String,String,i64) = sqlx::query_as("SELECT o.entry_key,o.prereg_hash,i.relative_stop FROM strategy3_orders o JOIN trading_intents i USING(entry_key) WHERE o.kind='open'")
            .fetch_one(&pool).await.unwrap();
        assert!(row.0.starts_with("s3:orb1:"));
        let timing: serde_json::Value = sqlx::query_scalar("SELECT detail->'execution_timing' FROM strategy3_fills WHERE kind='open' AND entry_key=$1")
            .bind(&row.0).fetch_one(&pool).await.unwrap();
        assert_eq!(timing["origin"], "detection");
        assert_eq!(timing["arrival_price"], 60_461.0);
        let offsets = &timing["offsets_ms"];
        for stage in [
            "detected",
            "actor_admission",
            "frame_written",
            "first_broker_response",
            "first_positive_fill",
        ] {
            assert!(offsets[stage].is_u64(), "{stage}: {timing}");
        }
        assert_ne!(row.1, strategy3::prereg_hash());
        assert!(row.2 > 0);
        let order = orders(&log).remove(0);
        assert_eq!(order.relative_stop_loss, Some(row.2));
        assert!(order.relative_take_profit.unwrap() >= row.2 * 3 / 2);
        t.reconcile(open + Duration::minutes(6)).await.unwrap();
        let own = t.own.values().find(|p| p.symbol_id == GOLD).unwrap();
        let gold_position = own.position_id;
        assert_eq!(
            own.recorded_session_close,
            Some(open + Duration::minutes(50))
        );
        t.session_end(open + Duration::minutes(49)).await.unwrap();
        assert!(log.lock().unwrap().closes.is_empty());
        t.session_end(open + Duration::minutes(50)).await.unwrap();
        assert_eq!(log.lock().unwrap().closes[0].position_id, gold_position);
        t.reconcile(open + Duration::minutes(51)).await.unwrap();
        t.on_quote(
            GOLD,
            Some(60_456.),
            Some(60_461.),
            open + Duration::minutes(52),
        )
        .await
        .unwrap();
        assert_eq!(orders(&log).len(), 1);
        assert!(f
            .positions
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.position_id == 9090));
        let hashes: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT prereg_hash FROM strategy3_fills WHERE position_id=$1",
        )
        .bind(gold_position)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(hashes, [row.1]);
    });
}

async fn same_symbol_manual(pool: PgPool, env: Environment, hedged: bool) {
    let (mut f, _) = metal_fixture(&pool).await;
    f.grant.as_mut().unwrap()[0].is_live = Some(env == Environment::Live);
    f.trader.as_mut().unwrap().account_type = Some(if hedged { 0 } else { 1 });
    store::upsert_account(&pool, DEMO, env).await.unwrap();
    let mut manual = s3_position(9091, 1, OPEN);
    manual.trade_data.label = None;
    f.positions.lock().unwrap().push(manual.clone());
    let open: DateTime<Utc> = "2026-11-27T01:00:00Z".parse().unwrap();
    let policy = EntryPolicy {
        demo_opening_range_account: Some(DEMO),
        ..ORB
    };
    with_trader!(&pool, f, env, policy, |t, log| {
        cross(&mut t, open).await;
        let why: Vec<String> = sqlx::query_scalar(
            "SELECT reason FROM trading_decisions WHERE kind='opening_range_decision' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(orders(&log).len(), usize::from(hedged), "{why:?}");
        if hedged {
            t.reconcile(open + Duration::minutes(7)).await.unwrap();
            t.session_end(open + Duration::minutes(50)).await.unwrap();
            assert_eq!(log.lock().unwrap().closes.len(), 1);
            assert_ne!(
                log.lock().unwrap().closes[0].position_id,
                manual.position_id
            );
        } else {
            assert!(why.iter().any(|s| s.contains("NETTED")), "{why:?}");
        }
        assert!(f.positions.lock().unwrap().iter().any(|p| p == &manual));
    });
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_live_trades_alongside_manual_gold(pool: PgPool) {
    same_symbol_manual(pool, Environment::Live, true).await;
}
#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_demo_trades_alongside_manual_gold(pool: PgPool) {
    same_symbol_manual(pool, Environment::Demo, true).await;
}
#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_netted_keeps_manual_gold_separate(pool: PgPool) {
    same_symbol_manual(pool, Environment::Live, false).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_rechecks_sibling_margin_at_the_writer(pool: PgPool) {
    let (mut f, _) = metal_fixture(&pool).await;
    f.grant.as_mut().unwrap()[0].is_live = Some(true);
    store::upsert_account(&pool, DEMO, Environment::Live)
        .await
        .unwrap();
    // A protected manual silver position is allowed only if all real margin is funded.
    let mut silver = s3_position(9092, 1, OPEN);
    silver.trade_data.symbol_id = SILVER;
    silver.trade_data.label = None;
    silver.used_margin = Some(999_900);
    f.positions.lock().unwrap().push(silver);
    let open = "2026-11-27T08:00:00Z".parse().unwrap();
    with_trader!(&pool, f, Environment::Live, ORB, |t, log| {
        cross(&mut t, open).await;
        assert!(orders(&log).is_empty());
        let why: String = sqlx::query_scalar(
            "SELECT reason FROM trading_decisions WHERE kind='opening_range_decision'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(why.contains("margin"), "{why}");
    });
}

async fn verify_opening_range_disabled(pool: PgPool, env: Environment, policy: EntryPolicy) {
    let (mut f, _) = metal_fixture(&pool).await;
    let open = "2026-11-27T08:00:00Z".parse().unwrap();
    f.grant.as_mut().unwrap()[0].is_live = Some(env == Environment::Live);
    store::upsert_account(&pool, DEMO, env).await.unwrap();
    with_trader!(&pool, f, env, policy, |t, log| {
        cross(&mut t, open).await;
        assert!(orders(&log).is_empty());
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM trading_decisions WHERE kind='opening_range_decision'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 0);
    });
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_ignores_demo(pool: PgPool) {
    verify_opening_range_disabled(pool, Environment::Demo, ORB).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_explicitly_disabled_on_live(pool: PgPool) {
    verify_opening_range_disabled(pool, Environment::Live, ALL_ENTRIES).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_ignores_other_live_accounts(pool: PgPool) {
    let policy = EntryPolicy {
        opening_range_account: Some(DEMO + 1),
        ..ORB
    };
    verify_opening_range_disabled(pool, Environment::Live, policy).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_respects_live_pause(pool: PgPool) {
    let policy = EntryPolicy {
        live_execution: false,
        ..ORB
    };
    verify_opening_range_disabled(pool, Environment::Live, policy).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_tokyo_reopen_closes_only_owned_jpn225(pool: PgPool) {
    let (mut f, _) = super::metals_coholding::market_fixture(
        &pool,
        ["JPN225", "AUS200"],
        AssetClass::EquityIndex,
        false,
    )
    .await;
    f.grant.as_mut().unwrap()[0].is_live = Some(true);
    store::upsert_account(&pool, DEMO, Environment::Live)
        .await
        .unwrap();
    let open: DateTime<Utc> = "2026-11-27T03:30:00Z".parse().unwrap();
    let mut manual = s3_position(9093, 1, OPEN);
    manual.trade_data.label = None;
    f.positions.lock().unwrap().push(manual.clone());
    with_trader!(&pool, f, Environment::Live, ORB, |t, log| {
        cross(&mut t, open).await;
        assert_eq!(orders(&log).len(), 1, "{:?}", decisions(&pool).await);
        t.reconcile(open + Duration::minutes(6)).await.unwrap();
        let position = t
            .own
            .values()
            .find(|p| p.symbol_id == GOLD)
            .unwrap()
            .position_id;
        t.session_end(open + Duration::minutes(50)).await.unwrap();
        assert_eq!(log.lock().unwrap().closes[0].position_id, position);
        assert!(f.positions.lock().unwrap().contains(&manual));
    });
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_rolling_crypto_dispatches_once_on_completed_break(pool: PgPool) {
    rolling_crypto_replay(pool, AdmissionCase::Cold, 0).await
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn orb_warmed_account_dispatches_before_two_second_deadline(pool: PgPool) {
    rolling_crypto_replay(pool, AdmissionCase::Warm, 800).await
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn orb_cold_delayed_admission_never_writes_expired_order(pool: PgPool) {
    rolling_crypto_replay(pool, AdmissionCase::Cold, 800).await
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn orb_prepared_account_refuses_changed_balance_before_writing(pool: PgPool) {
    rolling_crypto_replay(pool, AdmissionCase::ChangedBalance, 0).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdmissionCase {
    Cold,
    Warm,
    ChangedBalance,
}

async fn rolling_crypto_replay(pool: PgPool, case: AdmissionCase, delay_ms: u64) {
    let warmed = case != AdmissionCase::Cold;
    // The process-wide actor lock is per broker account. Independent timing
    // fixtures must not contend for the other tests' simulated account.
    let account = match case {
        AdmissionCase::Warm => 1862901,
        AdmissionCase::Cold if delay_ms > 0 => 1862902,
        AdmissionCase::Cold => 1862903,
        AdmissionCase::ChangedBalance => 1862904,
    };
    let (mut f, _) = super::metals_coholding::market_fixture_for_account(
        &pool,
        ["BTCUSD", "ETHUSD"],
        AssetClass::Crypto,
        false,
        account,
    )
    .await;
    f.grant.as_mut().unwrap()[0].is_live = Some(true);
    store::upsert_account(&pool, account, Environment::Live)
        .await
        .unwrap();
    let open: DateTime<Utc> = "2026-11-27T00:00:00Z".parse().unwrap();
    let policy = EntryPolicy {
        opening_range_account: Some(account),
        crypto_4h: false,
        ..ORB
    };

    let delays = f.trader_reply_delays.clone();
    with_trader!(&pool, f, Environment::Live, policy, |t, log| {
        for sec in (0..=62 * 60).step_by(10) {
            let mut started = None;
            if sec == 62 * 60 {
                delays.lock().unwrap().extend(std::iter::repeat_n(
                    std::time::Duration::from_millis(delay_ms),
                    3,
                ));
                if warmed {
                    let ledger = trading::PgLedger {
                        pool: &pool,
                        settings_version: None,
                    };
                    let min = t.syms[&GOLD].limits.unwrap().min;
                    let prep = jiaoyi_ctrader::trading::orb::prepare_orb(
                        t.session,
                        &ledger,
                        &[(GOLD, min)],
                    )
                    .await
                    .unwrap();
                    let (_tx, rx) = tokio::sync::watch::channel(Some(std::sync::Arc::new(prep)));
                    t.attach_orb_preparation(rx);
                    if case == AdmissionCase::ChangedBalance {
                        let mut changed = f.trader.clone().unwrap();
                        changed.balance -= 100;
                        f.scripted_traders.lock().unwrap().push_back(changed);
                    }
                }
                started = Some((Utc::now(), std::time::Instant::now()));
            }
            let bid = match sec / 60 {
                30 => 63_000.,
                61.. => 60_456.,
                _ if sec % 20 == 0 => OPEN,
                _ => 60_450.,
            };
            t.on_quote(
                GOLD,
                Some(bid),
                Some(bid + 5.),
                open + Duration::seconds(sec),
            )
            .await
            .unwrap();
            if let Some((started, injected)) = started {
                let reasons: Vec<String> = sqlx::query_scalar(
                    "SELECT reason FROM trading_decisions WHERE kind='opening_range_decision' ORDER BY id"
                ).fetch_all(&pool).await.unwrap();
                let count = orders(&log).len();
                if case == AdmissionCase::ChangedBalance {
                    assert_eq!(count, 0);
                    assert!(
                        reasons
                            .iter()
                            .any(|s| s.contains("account state changed during margin admission")),
                        "{reasons:?}"
                    );
                    return;
                }
                let used: bool = sqlx::query_scalar(
                    "SELECT (detail->>'orb_admission_prepared')::boolean FROM strategy3_orders WHERE kind='open'"
                ).fetch_one(&pool).await.unwrap();
                assert_eq!(used, warmed);
                let expired = !warmed && delay_ms > 0;
                let event_kind = if expired {
                    "REFUSED_BEFORE_SEND"
                } else {
                    "ENTRY_VALIDATED_BEFORE_SEND"
                };
                let raw: Vec<u8> =
                    sqlx::query_scalar("SELECT raw FROM trading_events WHERE kind=$1")
                        .bind(event_kind)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                let evidence: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                let guard = if expired {
                    &evidence["evidence"]
                } else {
                    &evidence
                };
                let checked: DateTime<Utc> = guard["checked_at"].as_str().unwrap().parse().unwrap();
                let dispatch_ms = (checked - started).num_milliseconds();
                if expired {
                    assert_eq!(count, 0, "{reasons:?}");
                    assert_eq!(evidence["code"], "ENTRY_EXPIRED");
                    assert!(dispatch_ms >= 2_000);
                    eprintln!("ORB_BENCH cold dispatch_ms={dispatch_ms} delay_ms={delay_ms}");
                } else {
                    assert_eq!(count, 1, "{reasons:?}");
                    assert!((0..2000).contains(&dispatch_ms), "{dispatch_ms}");
                    let written_ms: i64 = sqlx::query_scalar(
                        "SELECT (detail->'execution_timing'->'offsets_ms'->>'frame_written')::bigint FROM strategy3_fills WHERE kind='open'"
                    ).fetch_one(&pool).await.unwrap();
                    let received = log.lock().unwrap().last_new_order_received_at.unwrap();
                    let injection_ms = received.duration_since(injected).as_millis();
                    eprintln!("ORB_FRAME warm={warmed} detection_to_frame_ms={written_ms} injection_to_broker_ms={injection_ms}");
                    let order = orders(&log).remove(0);
                    assert!(
                        order.relative_stop_loss.unwrap() > 0
                            && order.relative_take_profit.unwrap() > 0
                    );
                    eprintln!(
                        "ORB_BENCH warm={warmed} dispatch_ms={dispatch_ms} delay_ms={delay_ms}"
                    );
                }
            } else {
                assert!(orders(&log).is_empty())
            }
        }
    });
}

/// A resting, fully protected manual order is part of gross expected margin,
/// even when its label is blank and it occupies the same metal.
#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_hedged_accepts_protected_manual_working_order(pool: PgPool) {
    use jiaoyi_ctrader::messages::{ProtoOaOrder, ProtoOaReconcileRes, ProtoOaTradeData};
    let (mut broker, _) = metal_fixture(&pool).await;
    broker.grant.as_mut().unwrap()[0].is_live = Some(true);
    store::upsert_account(&pool, DEMO, Environment::Live)
        .await
        .unwrap();
    let book = ProtoOaReconcileRes {
        ctid_trader_account_id: DEMO,
        order: vec![ProtoOaOrder {
            order_id: 55,
            order_type: 2,
            order_status: 1,
            limit_price: Some(OPEN - 100.),
            stop_loss: Some(OPEN - 200.),
            executed_volume: Some(0),
            trade_data: ProtoOaTradeData {
                symbol_id: GOLD,
                volume: 1,
                trade_side: 1,
                ..Default::default()
            },
            ..Default::default()
        }],
        ..Default::default()
    };
    broker.scripted_books.lock().unwrap().extend(vec![book; 32]);
    let open = "2026-11-27T08:00:00Z".parse().unwrap();
    with_trader!(&pool, broker, Environment::Live, ORB, |t, log| {
        cross(&mut t, open).await;
        assert_eq!(orders(&log).len(), 1, "{:?}", decisions(&pool).await);
    });
}
