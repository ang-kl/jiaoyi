use chrono::Utc;
use jiaoyi_store::{self as store, strategy3 as s3, trading as ts};
use sqlx::PgPool;

async fn rows(pool: &PgPool, key: &str) -> (ts::IntentRow, s3::OrderRow) {
    let version = sqlx::query_scalar("SELECT version FROM settings_version")
        .fetch_one(pool)
        .await
        .unwrap();
    let at = Utc::now();
    (
        ts::IntentRow {
            day_budget_proof: None,
            account_id: 7,
            entry_key: key.into(),
            client_msg_id: format!("t-{key}"),
            kind: "open".into(),
            symbol_id: Some(9),
            position_id: None,
            side: Some("buy".into()),
            volume: Some(10),
            relative_stop: Some(100000),
            stop_price: None,
            take_profit: None,
            risk: Some(0.1),
            max_risk: 1.0,
            settings_version: Some(version),
        },
        s3::OrderRow {
            account_id: 7,
            entry_key: key.into(),
            label: "jiaoyi-s3".into(),
            prereg_hash: "owner-18392".into(),
            kind: "open".into(),
            symbol: "BTCUSD".into(),
            symbol_id: 9,
            position_id: None,
            side: Some("buy".into()),
            session_date: Some(at.date_naive()),
            decided_at: at,
            bid: Some(100.),
            ask: Some(101.),
            volume: Some(10),
            detail: serde_json::json!({"prepared_admission":{}}),
        },
    )
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn prepared_pair_is_atomic_idempotent_and_rejects_stale_settings(pool: PgPool) {
    let (intent, order) = rows(&pool, "prepared-once").await;
    assert!(s3::prepared_intent_and_order(&pool, &intent, &order)
        .await
        .unwrap());
    assert!(!s3::prepared_intent_and_order(&pool, &intent, &order)
        .await
        .unwrap());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM strategy3_orders WHERE entry_key=$1")
        .bind(&intent.entry_key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    let (mut stale, stale_order) = rows(&pool, "prepared-stale").await;
    stale.settings_version = stale.settings_version.map(|v| v - 1);
    assert!(s3::prepared_intent_and_order(&pool, &stale, &stale_order)
        .await
        .is_err());
    assert!(!ts::intent_exists(&pool, &stale.entry_key).await.unwrap());

    let (broken, broken_order) = rows(&pool, "prepared-order-conflict").await;
    s3::record_order(&pool, &broken_order).await.unwrap();
    assert!(s3::prepared_intent_and_order(&pool, &broken, &broken_order)
        .await
        .is_err());
    assert!(
        !ts::intent_exists(&pool, &broken.entry_key).await.unwrap(),
        "a failed evidence write must not leave an orphan intent"
    );
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn settings_update_winning_the_row_lock_prevents_stale_prepared_intent(pool: PgPool) {
    let (intent, order) = rows(&pool, "prepared-racing-pause").await;
    let mut owner = pool.begin().await.unwrap();
    sqlx::query("UPDATE settings_version SET version=version+1")
        .execute(&mut *owner)
        .await
        .unwrap();
    let other = pool.clone();
    let mut task =
        tokio::spawn(async move { s3::prepared_intent_and_order(&other, &intent, &order).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(80), &mut task)
            .await
            .is_err(),
        "admission must not read past an uncommitted owner settings update"
    );
    owner.commit().await.unwrap();
    assert!(task.await.unwrap().is_err());
    assert!(!ts::intent_exists(&pool, "prepared-racing-pause")
        .await
        .unwrap());
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn ordinary_and_prepared_share_durable_singapore_day_headroom(pool: PgPool) {
    for sql in [
        "INSERT INTO day_budget_opening SELECT account_id,(now() AT TIME ZONE 'Asia/Singapore')::date,2000,'test' FROM day_budget_policy",
        r#"INSERT INTO day_budget_observations SELECT account_id,sgt_day,now(),7,0,'{"9":1}' FROM day_budget_opening"#,
        "UPDATE day_budget_policy SET enabled=true",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let (mut a, _) = rows(&pool, "daily-s1").await;
    a.account_id = 43002148;
    a.risk = Some(49.);
    a.volume = Some(100);
    a.day_budget_proof = Some(
        serde_json::json!({"started":Utc::now(),"balance_version":7,"access_rights":0,
        "equity":1990,"balance":1990,"stop_loss":49,"gross_volume":{"9":100}}),
    );
    let (mut b, mut order) = rows(&pool, "daily-orb").await;
    b = ts::IntentRow {
        entry_key: b.entry_key,
        client_msg_id: b.client_msg_id,
        ..a.clone()
    };
    order.account_id = a.account_id;
    order.volume = b.volume;
    let (ordinary, prepared) = tokio::join!(
        ts::record_intent(&pool, &a),
        s3::prepared_intent_and_order(&pool, &b, &order)
    );
    assert_ne!(ordinary.is_ok(), prepared.is_ok());
    let (winner, refused) = if ordinary.is_ok() {
        (&a, prepared.unwrap_err())
    } else {
        (&b, ordinary.unwrap_err())
    };
    assert!(refused.to_string().contains("DAY_LOSS_BUDGET"), "{refused}");
    let restarted = PgPool::connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    assert!(!ts::record_intent(&restarted, winner).await.unwrap());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM day_budget_reservations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
    // A definitive broker refusal predating a new account-book read releases
    // the unsent risk, including on a fresh application connection.
    sqlx::query(
        "INSERT INTO trading_events(account_id,entry_key,payload_type,kind,raw,received_at)
                 VALUES($1,$2,0,'ORDER_ERROR','',clock_timestamp())",
    )
    .bind(a.account_id)
    .bind(&winner.entry_key)
    .execute(&restarted)
    .await
    .unwrap();
    let mut next = ts::IntentRow {
        entry_key: "after-refusal".into(),
        ..a.clone()
    };
    let clock: chrono::DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&restarted)
        .await
        .unwrap();
    next.day_budget_proof.as_mut().unwrap()["started"] = serde_json::json!(clock);
    assert!(ts::record_intent(&restarted, &next).await.unwrap());

    let mut demo = ts::IntentRow {
        account_id: 46130058,
        entry_key: "demo-entry".into(),
        ..a.clone()
    };
    assert!(ts::record_intent(&pool, &demo)
        .await
        .unwrap_err()
        .to_string()
        .contains("DAY_LOSS_BUDGET"));
    demo.risk = Some(29.);
    demo.day_budget_proof.as_mut().unwrap()["stop_loss"] = serde_json::json!(29);
    assert!(ts::record_intent(&pool, &demo).await.unwrap());
    let mut stale = ts::IntentRow {
        entry_key: "stale".into(),
        ..a.clone()
    };
    stale.day_budget_proof.as_mut().unwrap()["balance_version"] = serde_json::json!(8);
    assert!(ts::record_intent(&pool, &stale)
        .await
        .unwrap_err()
        .to_string()
        .contains("DAY_BUDGET_UNVERIFIED"));
    stale.kind = "close".into();
    stale.day_budget_proof = None;
    assert!(ts::record_intent(&pool, &stale).await.unwrap());
}
