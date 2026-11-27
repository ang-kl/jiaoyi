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

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn opening_range_yields_to_same_symbol_manual_gold(pool: PgPool) {
    let (mut f, _) = metal_fixture(&pool).await;
    f.grant.as_mut().unwrap()[0].is_live = Some(true);
    store::upsert_account(&pool, DEMO, Environment::Live)
        .await
        .unwrap();
    let mut manual = s3_position(9091, 1, OPEN);
    manual.trade_data.label = None;
    f.positions.lock().unwrap().push(manual);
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
        assert_eq!(why, "yield_to_human_position_or_order");
    });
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
