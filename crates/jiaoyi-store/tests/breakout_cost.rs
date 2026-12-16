use jiaoyi_store::{sqlx, trading, MIGRATOR};
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test(migrator = "MIGRATOR")]
async fn costs_attributes_breakout_exits_to_their_own_open_and_market(pool: PgPool) {
    let open_key = "s3:orb1:17:8:1";
    for (key, kind, detail, slip) in [
        (
            open_key,
            "open",
            json!({"setup":{"session":{"open":"2026-11-27T08:00:00Z"}}}),
            1.,
        ),
        (
            "stop1",
            "broker_exit",
            json!({"open_entry_key":open_key,"reason":"stop_loss"}),
            2.,
        ),
        ("legacy", "open", json!({}), 12.),
    ] {
        sqlx::query("INSERT INTO strategy3_orders(account_id,entry_key,label,prereg_hash,kind,symbol,symbol_id,decided_at,detail) VALUES(17,$1,'jiaoyi-s3','hash',$2,'XAUUSD',8,now(),$3)")
        .bind(key).bind(kind).bind(detail).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy3_fills(account_id,entry_key,label,prereg_hash,kind,symbol,outcome,sent_at,decision_price,slippage) VALUES(17,$1,'jiaoyi-s3','hash',$2,'XAUUSD','filled',now(),1000,$3)")
        .bind(key).bind(kind).bind(slip).execute(&pool).await.unwrap();
    }
    let report = trading::costs(&pool).await.unwrap();
    let groups = &report["rows"][0]["opening_range_slippage_by_session_and_order_type"];
    assert_eq!(groups.as_array().unwrap().len(), 2);
    assert_eq!(groups[0]["order_type"], "broker_stop");
    assert_eq!(groups[0]["p95_signed_slippage_bps"], 20.);
    assert_eq!(groups[1]["opening_session"], "london");
    assert_eq!(groups[1]["mean_signed_slippage_bps"], 10.);
    assert_eq!(groups[1]["priced_fills"], 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn entry_reserve_requires_thirty_dates_and_matching_broker_deals(pool: PgPool) {
    sqlx::query("INSERT INTO strategy3_orders(account_id,entry_key,label,prereg_hash,kind,symbol,symbol_id,side,decided_at,volume,detail)
        SELECT 17, 's3:orb1:17:8:'||n, 'jiaoyi-s3','p','open','JPN225',8,'buy', now()-n*interval '1 day',100,
        jsonb_build_object('setup',jsonb_build_object('session',jsonb_build_object('open',to_char((now() AT TIME ZONE 'UTC')::date-n,'YYYY-MM-DD')||'T03:30:00Z')))
        FROM generate_series(1,30) n").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO strategy3_fills(account_id,entry_key,label,prereg_hash,kind,symbol,outcome,sent_at,decision_price)
        SELECT account_id,entry_key,label,prereg_hash,kind,symbol,'filled',decided_at,100 FROM strategy3_orders").execute(&pool).await.unwrap();
    let insert = "INSERT INTO trading_events(account_id,entry_key,payload_type,kind,deal_id,symbol_id,price,volume,raw,received_at)
        SELECT account_id,entry_key,1,'ORDER_FILLED',id,8,100.02,100,''::bytea,decided_at FROM strategy3_orders WHERE id BETWEEN $1 AND $2";
    sqlx::query(insert)
        .bind(1i64)
        .bind(29i64)
        .execute(&pool)
        .await
        .unwrap();
    let sample =
        trading::breakout_entry_profiles(&pool, 17).await.unwrap()[&("JPN225".into(), "tokyo_pm")];
    assert_eq!(
        (
            sample.sample_days_utc,
            sample.priced_fills,
            sample.measured_bps
        ),
        (29, 29, None)
    );
    assert!(trading::breakout_entry_reserves(&pool, 17)
        .await
        .unwrap()
        .is_empty());
    sqlx::query(insert)
        .bind(30i64)
        .bind(30i64)
        .execute(&pool)
        .await
        .unwrap();
    let r = trading::breakout_entry_reserves(&pool, 17).await.unwrap();
    assert!((r[&("JPN225".into(), "tokyo_pm")] - 2.).abs() < 1e-8);
    assert!(trading::breakout_entry_reserves(&pool, 18)
        .await
        .unwrap()
        .is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn sydney_reconciles_late_deals_once_without_borrowing_other_positions(pool: PgPool) {
    sqlx::query("INSERT INTO strategy3_orders(account_id,entry_key,label,prereg_hash,kind,symbol,symbol_id,side,decided_at,volume,detail)
        VALUES(17,'s3:orb1:17:8:1','jiaoyi-s3','p','open','AUS200',8,'sell',now(),100,
        '{\"setup\":{\"session\":{\"open\":\"2026-12-16T23:00:00Z\"}}}')").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO strategy3_fills(account_id,entry_key,label,prereg_hash,kind,symbol,outcome,sent_at,decision_price,position_id)
        SELECT account_id,entry_key,label,prereg_hash,kind,symbol,'filled',decided_at,100,14 FROM strategy3_orders").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO trading_events(account_id,entry_key,payload_type,kind,position_id,order_id,deal_id,symbol_id,price,volume,raw,received_at)
        SELECT account_id,entry_key,1,'ORDER_PARTIAL_FILL',14,15,30,8,99.95,40,''::bytea,now() FROM strategy3_orders").execute(&pool).await.unwrap();
    let add = "INSERT INTO deals(account_id,deal_id,order_id,position_id,broker_symbol_id,volume,filled_volume,trade_side,deal_status,created_at,executed_at,execution_price,is_closing,raw,fetched_at)
        VALUES(17,$1,15,$2,8,100,$3,'SELL','FILLED',now(),now(),99.95,$4,''::bytea,now())";
    for (id, position, volume, closing) in [
        (30_i64, 14_i64, 40_i64, false),
        (31, 99, 60, false),
        (32, 14, 60, true),
    ] {
        sqlx::query(add)
            .bind(id)
            .bind(position)
            .bind(volume)
            .bind(closing)
            .execute(&pool)
            .await
            .unwrap();
    }
    assert!(trading::breakout_entry_profiles(&pool, 17)
        .await
        .unwrap()
        .is_empty());
    sqlx::query(add)
        .bind(33_i64)
        .bind(14_i64)
        .bind(60_i64)
        .bind(false)
        .execute(&pool)
        .await
        .unwrap();
    let sample =
        trading::breakout_entry_profiles(&pool, 17).await.unwrap()[&("AUS200".into(), "sydney")];
    assert_eq!(sample.priced_fills, 1);
    assert_eq!(sample.orders_completed_from_deal_history, 1);
    assert_eq!(sample.measured_bps, None);
    // A contradictory repeat of a deal is never admissible evidence.
    sqlx::query("INSERT INTO trading_events(account_id,entry_key,payload_type,kind,position_id,order_id,deal_id,symbol_id,price,volume,raw,received_at)
        SELECT account_id,entry_key,1,'ORDER_FILLED',14,15,33,8,95.0,60,''::bytea,now() FROM strategy3_orders").execute(&pool).await.unwrap();
    assert!(trading::breakout_entry_profiles(&pool, 17)
        .await
        .unwrap()
        .is_empty());
}
