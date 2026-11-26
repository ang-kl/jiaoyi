use super::CANDIDATES;
use chrono::{TimeZone, Utc};
use jiaoyi_store::sqlx::{self, postgres::PgRow, PgConnection, PgPool, Row};
use serde_json::{json, Value};

const MIGRATION: &str =
    include_str!("../../../../migrations/20261126000025_stop_loss_exit_indexes.sql");
const INDEXES: [&str; 5] = [
    "strategy1_fills_stop_loss_exits",
    "strategy3_fills_stop_loss_exits",
    "trading_decisions_s3_skip_session",
    "trading_decisions_s3_armed_pullback",
    "strategy3_orders_open_session_symbol",
];

async fn run(connection: &mut PgConnection, sql: &str) -> Vec<PgRow> {
    sqlx::query(sql)
        .bind([701_i64, 702].as_slice())
        .bind(Utc.with_ymd_and_hms(2024, 1, 15, 0, 0, 0).unwrap())
        .bind(Utc.with_ymd_and_hms(2024, 1, 16, 0, 0, 0).unwrap())
        .bind("v6")
        .bind("v7")
        .bind("pullback")
        .bind("18380")
        .bind("18392")
        .persistent(false)
        .fetch_all(connection)
        .await
        .unwrap()
}

async fn candidates(connection: &mut PgConnection) -> Vec<Value> {
    // Preserve every projected field (including NULLs), row and duplicate.
    let sql =
        format!("SELECT to_jsonb(c) FROM ({CANDIDATES}) c ORDER BY c.closed_at DESC, c.id DESC");
    run(connection, &sql)
        .await
        .iter()
        .map(|r| r.get(0))
        .collect()
}

async fn explain(connection: &mut PgConnection) -> (f64, String) {
    let sql = format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT) {CANDIDATES}");
    let lines: Vec<String> = run(connection, &sql)
        .await
        .iter()
        .map(|r| r.get(0))
        .collect();
    let ms = lines
        .iter()
        .find_map(|s| s.strip_prefix("Execution Time: "))
        .and_then(|s| s.strip_suffix(" ms"))
        .expect("PostgreSQL execution time")
        .parse::<f64>()
        .unwrap();
    (ms, lines.join("\n"))
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn stop_loss_exit_indexes_preserve_candidates_and_bound_latency(pool: PgPool) {
    let mut tx = pool.begin().await.unwrap();
    for index in INDEXES {
        sqlx::query(&format!("DROP INDEX {index}"))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::raw_sql(include_str!("index_fixture.sql"))
        .execute(&mut *tx)
        .await
        .unwrap();
    let before = candidates(&mut tx).await;
    let [gold, yen] = before.as_slice() else {
        panic!("expected two eligible exits, received {}", before.len());
    };
    assert_eq!(gold["strategy"], "s3");
    assert_eq!(gold["account_id"], 702);
    assert_eq!(gold["environment"], "live");
    assert_eq!(gold["position_id"], 3003);
    assert_eq!(gold["detail"]["deal_id"], 303);
    assert_eq!(gold["entry_key"], "s3:gold");
    assert_eq!(gold["owner_count"], 1);
    assert_eq!(
        gold["armed_receipt"],
        json!({"prereg_hash": "18392", "state": {"level": 26}})
    );
    assert_eq!(gold["dispatch_receipt"], r"\x03");
    assert_eq!(gold["original_label"], "jiaoyi-s3");
    assert_eq!(yen["strategy"], "s1");
    assert_eq!(yen["account_id"], 701);
    assert_eq!(yen["environment"], "demo");
    assert_eq!(yen["position_id"], 1001);
    assert_eq!(yen["detail"]["deal_id"], 101);
    assert_eq!(yen["entry_key"], "s1:yen");
    assert_eq!(yen["owner_count"], 1);
    assert_eq!(yen["setup"]["marker"], "s1-entry");
    assert_eq!(yen["dispatch_receipt"], r"\x01");
    for (field, expected) in [
        ("prior_cost_veto", true),
        ("same_time_cost_veto", false),
        ("unknown_window_cost_veto", false),
        ("prior_open", true),
        ("unknown_window_open", false),
    ] {
        assert_eq!(gold[field], json!(expected), "{field}");
        assert_eq!(yen.get(field), Some(&Value::Null), "{field}");
    }
    // The prior open has no refusal event. Its nullable refused_at feeds bool_or.
    for row in [gold, yen] {
        assert_eq!(row.get("same_time_open"), Some(&Value::Null));
    }
    let (_, baseline_plan) = explain(&mut tx).await;
    println!("BEFORE EXPLAIN BEGIN\n{baseline_plan}\nBEFORE EXPLAIN END");

    sqlx::raw_sql(MIGRATION).execute(&mut *tx).await.unwrap();
    sqlx::query("ANALYZE strategy1_fills, strategy3_fills, trading_decisions, strategy3_orders")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(candidates(&mut tx).await, before);

    // Compare PostgreSQL execution times, excluding client transport and planning.
    // Use the median of three warm measurements to tolerate one scheduling outlier.
    let mut samples = Vec::new();
    for _ in 0..3 {
        samples.push(explain(&mut tx).await);
    }
    samples.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (ms, plan) = &samples[1];
    println!("AFTER EXPLAIN BEGIN\n{plan}\nAFTER EXPLAIN END");
    println!(
        "Post-index execution times (ms): {:?}",
        samples.iter().map(|s| s.0).collect::<Vec<_>>()
    );
    for index in INDEXES {
        assert!(
            plan.lines()
                .any(|l| l.contains(index) && l.contains("actual time=")),
            "index was not executed: {index}"
        );
    }
    assert!(*ms < 50.0, "median post-index execution took {ms} ms");
    tx.rollback().await.unwrap();
}
