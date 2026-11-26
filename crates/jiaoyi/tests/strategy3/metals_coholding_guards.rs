use super::metals_coholding::{pair_fixture, GOLD as PRIMARY, SILVER as SIBLING};
use super::*;

const RESERVED: &str = "pair_risk_reservation_active";

fn peer_position(label: Option<&str>) -> ProtoOaPosition {
    let mut p = s3_position(9087, 1, OPEN);
    p.trade_data.symbol_id = SIBLING;
    p.trade_data.label = label.map(str::to_owned);
    p
}

async fn touch_and_turn(t: &mut WireTrader<'_, '_>, symbol: i64, at: DateTime<Utc>) {
    t.on_quote(
        symbol,
        Some(60_380.885),
        Some(60_385.885),
        at + Duration::milliseconds(10),
    )
    .await
    .unwrap();
    t.on_quote(
        symbol,
        Some(60_455.0),
        Some(60_460.0),
        at + Duration::milliseconds(20),
    )
    .await
    .unwrap();
}

async fn check_durable_cancellation(
    pool: &PgPool,
    names: [&str; 2],
    class: AssetClass,
    env: Environment,
    label: Option<&str>,
) {
    let (mut f, window) = pair_fixture(pool, names, class).await;
    f.grant.as_mut().unwrap()[0].is_live = Some(env == Environment::Live);
    store::upsert_account(pool, DEMO, env).await.unwrap();
    let now = window.open + Duration::minutes(30);
    with_trader!(pool, f, env, |t, log| {
        t.on_quote(PRIMARY, Some(60_912.5), Some(60_917.5), now)
            .await
            .unwrap();
        assert!(
            t.syms[&PRIMARY].pullback.is_some(),
            "{:?}",
            decisions(pool).await
        );
        if label == Some(strategy3::LABEL) {
            // For the unchanged crude/index pairs, establish genuine S3 ownership.
            // The subsequent refusal must survive even complete sibling fill evidence.
            t.on_quote(SIBLING, Some(60_912.5), Some(60_917.5), now)
                .await
                .unwrap();
            touch_and_turn(&mut t, SIBLING, now).await;
        } else {
            f.positions.lock().unwrap().push(peer_position(label));
        }
        t.reconcile(now + Duration::seconds(1)).await.unwrap();
        if label == Some(strategy3::LABEL) {
            assert!(
                t.own.values().any(|p| p.symbol_id == SIBLING),
                "{:?}",
                decisions(pool).await
            );
        }
        t.on_quote(
            PRIMARY,
            Some(60_455.0),
            Some(60_460.0),
            now + Duration::seconds(2),
        )
        .await
        .unwrap();
        assert!(t.syms[&PRIMARY].pullback.is_none());
        let latest: (String, bool) = sqlx::query_as(
            "SELECT reason, detail->'state' = 'null'::jsonb FROM trading_decisions
             WHERE account_id = $1 AND symbol = $2 AND kind = 's3_pullback_state'
             ORDER BY id DESC LIMIT 1",
        )
        .bind(DEMO)
        .bind(names[0])
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(latest, (RESERVED.to_owned(), true));
        let report = t.trigger_status(PRIMARY, now + Duration::seconds(2));
        assert!(report["entry_gates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gate| gate["code"] == RESERVED));
        let broker = log.lock().unwrap();
        assert_eq!(
            broker.orders.len(),
            usize::from(label == Some(strategy3::LABEL))
        );
        assert!(broker.orders.iter().all(|order| order.symbol_id == SIBLING));
    });
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn live_manual_silver_position_cancels_gold_arm(pool: PgPool) {
    check_durable_cancellation(
        &pool,
        ["XAUUSD", "XAGUSD"],
        AssetClass::Metal,
        Environment::Live,
        None,
    )
    .await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn demo_s1_silver_position_cancels_gold_arm(pool: PgPool) {
    check_durable_cancellation(
        &pool,
        ["XAUUSD", "XAGUSD"],
        AssetClass::Metal,
        Environment::Demo,
        Some("jiaoyi-s1"),
    )
    .await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn s3_brent_position_cancels_crude_arm(pool: PgPool) {
    check_durable_cancellation(
        &pool,
        ["SpotCrude", "SpotBrent"],
        AssetClass::Energy,
        Environment::Demo,
        Some(strategy3::LABEL),
    )
    .await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn s3_nas100_position_cancels_us500_arm(pool: PgPool) {
    check_durable_cancellation(
        &pool,
        ["US500", "NAS100"],
        AssetClass::EquityIndex,
        Environment::Live,
        Some(strategy3::LABEL),
    )
    .await;
}

// First fill and adopt silver with normal broker protection. Change the book
// after that reconcile to check that a new gold entry uses fresh risk and margin.
async fn assert_live_gold_refused(
    pool: &PgPool,
    change_book: impl FnOnce(&mut Vec<ProtoOaPosition>),
    expected: &[&str],
) {
    let (mut f, window) = pair_fixture(pool, ["XAUUSD", "XAGUSD"], AssetClass::Metal).await;
    f.grant.as_mut().unwrap()[0].is_live = Some(true);
    store::upsert_account(pool, DEMO, Environment::Live)
        .await
        .unwrap();
    // A permissive general margin setting cannot relax the metals co-holding floor.
    settings::change(
        pool,
        "trading.margin_level_floor_pct",
        None,
        Some(json!(200)),
        "test",
        "co-holding on an account with a lower general floor",
    )
    .await
    .unwrap();
    with_trader!(pool, f, Environment::Live, |t, log| {
        let now = window.open + Duration::minutes(30);
        // Arm gold before silver fills. Silver's impulse supplies gold's required
        // peer hold and the gold impulse supplies silver's.
        for id in [PRIMARY, SIBLING] {
            t.on_quote(id, Some(60_912.5), Some(60_917.5), now)
                .await
                .unwrap();
            assert!(
                t.syms[&id].pullback.is_some(),
                "{:?}",
                decisions(pool).await
            );
        }
        touch_and_turn(&mut t, SIBLING, now).await;
        t.reconcile(now + Duration::milliseconds(21)).await.unwrap();
        assert!(t.own.values().any(|p| p.symbol_id == SIBLING));
        assert_eq!(orders(&log).len(), 1, "{:?}", decisions(pool).await);
        change_book(&mut f.positions.lock().unwrap());
        touch_and_turn(&mut t, PRIMARY, now + Duration::milliseconds(100)).await;
        let reasons: Vec<String> = sqlx::query_scalar(
            "SELECT reason FROM trading_decisions WHERE account_id=$1 AND symbol='XAUUSD'
             AND kind IN ('s3_skip','s3_refused') ORDER BY id",
        )
        .bind(DEMO)
        .fetch_all(pool)
        .await
        .unwrap();
        assert!(
            reasons
                .iter()
                .any(|r| expected.iter().all(|fragment| r.contains(fragment))),
            "expected {expected:?}; {reasons:?}"
        );
        let broker = log.lock().unwrap();
        assert_eq!(broker.orders.len(), 1);
        assert_eq!(broker.orders[0].symbol_id, SIBLING);
    });
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn live_gold_refuses_two_occupied_s3_slots(pool: PgPool) {
    assert_live_gold_refused(
        &pool,
        |positions| {
            let mut other = positions[0].clone();
            other.position_id += 1;
            other.trade_data.symbol_id = 24;
            positions.push(other);
        },
        &["2 Strategy 3 position(s)/unresolved open(s) are active"],
    )
    .await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn live_gold_refuses_silver_risk_over_five_percent(pool: PgPool) {
    assert_live_gold_refused(
        &pool,
        |positions| {
            // The simulated account buys one broker minimum (0.01 unit).
            let silver = &mut positions[0];
            assert_eq!(silver.trade_data.volume, 1);
            silver.stop_loss = Some(50.0);
        },
        &["(5% of equity)"],
    )
    .await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn live_gold_refuses_silver_margin_below_250_percent(pool: PgPool) {
    assert_live_gold_refused(
        &pool,
        |positions| {
            positions[0].used_margin = Some(410_000); // USD 4,100 used against USD 10,000 equity.
        },
        &["margin", "250"],
    )
    .await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn live_gold_refuses_stressed_margin_even_with_projected_margin_above_250(pool: PgPool) {
    assert_live_gold_refused(
        &pool,
        |positions| {
            let silver = &mut positions[0];
            // USD 10,000 equity and USD 3,970 used give about 252% before stress;
            // silver risks USD 200 to its stop, bringing stress below 247%.
            assert_eq!(silver.trade_data.volume, 1);
            silver.used_margin = Some(397_000);
            silver.stop_loss = Some(silver.price.unwrap() - 20_000.0);
        },
        &["projected 251.", "stressed 246.", "250"],
    )
    .await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn late_s3_label_without_owned_silver_fill_refuses_gold(pool: PgPool) {
    let (f, window) = pair_fixture(&pool, ["XAUUSD", "XAGUSD"], AssetClass::Metal).await;
    with_trader!(&pool, f, Environment::Live, |t, log| {
        f.positions
            .lock()
            .unwrap()
            .push(peer_position(Some(strategy3::LABEL)));
        t.enter_pullback(
            PRIMARY,
            Some(60_455.0),
            Some(60_460.0),
            window.open + Duration::minutes(30),
        )
        .await
        .unwrap();
        assert!(
            orders(&log).is_empty(),
            "a newly seen label alone must not authorize co-holding"
        );
        let reasons = decisions(&pool).await;
        assert!(
            reasons.iter().any(|(k, r)| k == "s3_skip"
                && (r.contains("ownership")
                    || r.contains("authority")
                    || r.contains("unaccounted"))),
            "{reasons:?}"
        );
    });
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn externally_enlarged_silver_waits_for_ownership_before_gold_entry(pool: PgPool) {
    assert_live_gold_refused(
        &pool,
        |positions| {
            // A matching position ID and label do not establish who added volume.
            positions[0].trade_data.volume += 1;
        },
        &["authority"],
    )
    .await;
}
