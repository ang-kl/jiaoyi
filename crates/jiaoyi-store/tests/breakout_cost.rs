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
