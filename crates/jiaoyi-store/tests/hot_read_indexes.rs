//! Regression tests for No.18571 hot read-path indexes, CTE materialization,
//! `ticks::stats` partition index lookups, and `history::record_window` UNNEST batching.

use std::collections::BTreeSet;

use chrono::{Duration, TimeZone, Utc};
use jiaoyi_core::allowlist::Environment;
use jiaoyi_store::{
    self as store,
    goals::{self, AssessmentState},
    history::{self, FetchRecord, HistoryTick},
    ticks,
    trading::FILL_KINDS,
};
use serde_json::json;
use sqlx::{postgres::PgPoolOptions, PgPool};

const ACCOUNT: i64 = 46130058;

const FACTS_SQL: &str = include_str!("../src/outcomes_facts.sql");
const LEGACY_FACTS_SQL: &str = include_str!("fixtures/outcomes_facts_before_fill_index.sql");

fn sample_fetch(ticks: i32) -> FetchRecord {
    FetchRecord {
        account_id: ACCOUNT,
        broker_symbol_id: 1,
        side: "bid",
        kind: "download",
        window_from: Utc.with_ymd_and_hms(2026, 11, 10, 0, 0, 0).unwrap(),
        window_to: Utc.with_ymd_and_hms(2026, 11, 10, 23, 59, 59).unwrap(),
        complete: true,
        ticks,
        pages: 2,
        first_tick: None,
        last_tick: None,
        delta_signs: vec!["add".into()],
        error: None,
        session_ended: false,
    }
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn record_window_unnest_batches_chunks_skips_duplicates_and_preserves_fetch_counts(
    pool: PgPool,
) {
    let base = Utc.with_ymd_and_hms(2026, 11, 10, 9, 0, 0).unwrap();
    let mut ticks: Vec<HistoryTick> = (0..5_005i64)
        .map(|i| HistoryTick {
            ts: base + Duration::milliseconds(i / 2),
            price_e5: 108_500 + (i / 2),
            dup: (i % 2) as i32,
        })
        .collect();

    let (_, stored_initial) = history::record_window(&pool, &sample_fetch(5_005), &ticks)
        .await
        .unwrap();
    assert_eq!(stored_initial, 5_005);

    for extra in 5_005..5_008i64 {
        ticks.push(HistoryTick {
            ts: base + Duration::milliseconds(extra),
            price_e5: 108_500 + extra,
            dup: 0,
        });
    }
    let (_, stored_overlap) = history::record_window(&pool, &sample_fetch(5_008), &ticks)
        .await
        .unwrap();
    assert_eq!(stored_overlap, 3);

    let (_, stored_duplicate) = history::record_window(&pool, &sample_fetch(5_008), &ticks)
        .await
        .unwrap();
    assert_eq!(stored_duplicate, 0);

    let total_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ticks_history")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(total_rows, 5_008);

    let fetch_counts: Vec<(i32, i32)> =
        sqlx::query_as("SELECT ticks, stored FROM history_fetches ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(fetch_counts, vec![(5_005, 5_005), (5_008, 3), (5_008, 0)]);
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn hot_read_queries_use_targeted_indexes_and_preserve_outcomes_parity(pool: PgPool) {
    store::upsert_account(&pool, ACCOUNT, Environment::Demo)
        .await
        .unwrap();
    ticks::ensure_partitions(&pool, Utc::now().date_naive() - Duration::days(2), 3)
        .await
        .unwrap();

    let now = Utc::now();
    for seq in 0..20i64 {
        let received = if seq < 10 {
            now - Duration::minutes(seq * 3)
        } else {
            now - Duration::hours(2 + seq)
        };
        sqlx::query(
            "INSERT INTO ticks (account_id, session_id, seq, broker_symbol_id, received_at, bid_e5)
             VALUES ($1, 'idx-fixture', $2, 1, $3, 100000)",
        )
        .bind(ACCOUNT)
        .bind(seq)
        .bind(received)
        .execute(&pool)
        .await
        .unwrap();
    }

    let base = now - Duration::days(1);
    for id in 1..=20i64 {
        let key = format!("s3:{ACCOUNT}:1:{id}");
        let open_at = base + Duration::minutes(id * 2);
        let close_at = open_at + Duration::minutes(1);
        let r = if id <= 15 { 2.0 } else { -1.0 };
        let gross = (r * 100.0_f64).round() as i64 + 40;

        sqlx::query(
            "INSERT INTO trading_intents (account_id, entry_key, client_msg_id, kind, symbol_id, side, volume, relative_stop, risk, max_risk)
             VALUES ($1, $2, $2, 'open', 1, 'buy', 100, 100000, 1.0, 1.0)",
        )
        .bind(ACCOUNT)
        .bind(&key)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO trading_events (account_id, entry_key, client_msg_id, payload_type, kind, position_id, order_id, deal_id, symbol_id, volume, raw, received_at)
             VALUES ($1, $2, $2, 2126, 'ORDER_FILLED', $3, $4, $5, 1, 100, ''::bytea, $6)",
        )
        .bind(ACCOUNT)
        .bind(&key)
        .bind(id)
        .bind(id * 10)
        .bind(id * 100)
        .bind(open_at)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO deals (account_id, deal_id, order_id, position_id, broker_symbol_id, volume, filled_volume, trade_side, deal_status, created_at, executed_at, money_digits, is_closing, raw, fetched_at)
             VALUES ($1, $2, $3, $4, 1, 100, 100, 'BUY', 'FILLED', $5, $5, 2, false, ''::bytea, now())",
        )
        .bind(ACCOUNT)
        .bind(id * 100)
        .bind(id * 10)
        .bind(id)
        .bind(open_at)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO deals (account_id, deal_id, order_id, position_id, broker_symbol_id, volume, filled_volume, trade_side, deal_status, created_at, executed_at, money_digits, is_closing, close_gross_profit, close_swap, close_commission, close_pnl_conversion_fee, close_money_digits, close_closed_volume, raw, fetched_at)
             VALUES ($1, $2, $3, $4, 1, 100, 100, 'SELL', 'FILLED', $5, $5, 2, true, $6, 0, -40, 0, 2, 100, ''::bytea, now())",
        )
        .bind(ACCOUNT)
        .bind(id * 100 + 1)
        .bind(id * 10 + 1)
        .bind(id)
        .bind(close_at)
        .bind(gross)
        .execute(&pool)
        .await
        .unwrap();

        let exit_key = format!("s3-broker:{ACCOUNT}:{id}:{}", id * 100 + 1);
        sqlx::query(
            "INSERT INTO strategy3_orders (account_id, entry_key, label, prereg_hash, kind, symbol, symbol_id, position_id, side, decided_at, volume)
             VALUES ($1, $2, 'jiaoyi-s3', 'hash-live', 'broker_exit', 'XAUUSD', 1, $3, 'sell', $4, 100)",
        )
        .bind(ACCOUNT)
        .bind(&exit_key)
        .bind(id)
        .bind(close_at)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO strategy3_fills (account_id, entry_key, label, prereg_hash, kind, symbol, position_id, side, outcome, sent_at, answered_at, volume)
             VALUES ($1, $2, 'jiaoyi-s3', 'hash-live', 'broker_exit', 'XAUUSD', $3, 'sell', 'filled', $4, $4, 100)",
        )
        .bind(ACCOUNT)
        .bind(&exit_key)
        .bind(id)
        .bind(close_at)
        .execute(&pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO deal_fetches (account_id, window_from, window_to, fetched_at, status, complete)
         VALUES ($1, $2, $3, now(), 'ok', false)",
    )
    .bind(ACCOUNT)
    .bind(now - Duration::days(7))
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();

    for i in 0..100i64 {
        sqlx::query(
            "INSERT INTO trading_decisions (account_id, symbol, kind, reason, detail)
             VALUES ($1, 'XAUUSD', 's3_skip', 'waiting', $2)",
        )
        .bind(ACCOUNT)
        .bind(json!({ "seq": i }))
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO trading_decisions (account_id, symbol, kind, reason, detail)
         VALUES ($1, 'XAUUSD', 's3_preopen', 'ready', $2)",
    )
    .bind(ACCOUNT)
    .bind(json!({
        "prereg_hash": "hash-live",
        "session": { "open": "2026-11-23T01:00:00Z" }
    }))
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query("ANALYZE").execute(&pool).await.unwrap();

    let assessment = goals::assess(&pool, ACCOUNT, "s3").await.unwrap();
    assert_eq!(assessment.measured_closed_positions, 20);
    assert_eq!(
        assessment.state,
        AssessmentState::WindowMeetsNumericReference
    );

    let tick_stats = ticks::stats(&pool).await.unwrap();
    assert_eq!(tick_stats.len(), 1);
    assert_eq!(tick_stats[0].account_id, ACCOUNT);
    assert_eq!(tick_stats[0].last_hour, 10);

    for idx in [
        "deals_account_position",
        "strategy3_fills_account_position",
        "strategy1_fills_account_position",
        "trading_intents_open_prefix",
        "trading_decisions_s3_preopen_lookup",
        "ticks_account_received_at",
    ] {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = 'public' AND indexname = $1)",
        )
        .bind(idx)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(present, "missing expected index {idx}");
    }

    let child_tick_indexes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_inherits WHERE inhparent = 'ticks_account_received_at'::regclass",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(child_tick_indexes >= 3);

    let planner = PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    sqlx::query("BEGIN").execute(&planner).await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&planner)
        .await
        .unwrap();

    let facts_plan = sqlx::query_scalar::<_, String>(&format!(
        "EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT) {FACTS_SQL}"
    ))
    .bind(ACCOUNT)
    .bind("s3")
    .fetch_all(&planner)
    .await
    .unwrap()
    .join("\n");
    assert!(
        facts_plan.contains("deals_account_position"),
        "FACTS_SQL plan did not use deals_account_position:\n{facts_plan}"
    );
    assert!(
        facts_plan.contains("trading_intents_open_prefix"),
        "FACTS_SQL plan did not use trading_intents_open_prefix:\n{facts_plan}"
    );
    assert!(
        facts_plan.contains("CTE Scan on owned")
            && facts_plan.contains("CTE Scan on grouped_receipts"),
        "FACTS_SQL plan did not materialize multi-consumer CTEs:\n{facts_plan}"
    );

    let money_plan = sqlx::query_scalar::<_, String>(
        "EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)
         SELECT position_id, is_closing, filled_volume, executed_at, money_digits,
                close_gross_profit, close_swap, close_commission, close_pnl_conversion_fee,
                close_money_digits
         FROM deals WHERE account_id = $1 AND position_id = ANY($2) AND filled_volume > 0
         ORDER BY position_id, executed_at, deal_id",
    )
    .bind(ACCOUNT)
    .bind(vec![1_i64, 2, 3])
    .fetch_all(&planner)
    .await
    .unwrap()
    .join("\n");
    assert!(
        money_plan.contains("deals_account_position"),
        "outcomes::money plan did not use deals_account_position:\n{money_plan}"
    );

    let preopen_plan = sqlx::query_scalar::<_, String>(
        "EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)
         SELECT latest.detail
         FROM unnest($2::text[], $3::text[]) WITH ORDINALITY AS requested(symbol, session_open, ordinal)
         LEFT JOIN LATERAL (
           SELECT detail FROM trading_decisions
           WHERE account_id=$1 AND symbol=requested.symbol AND kind='s3_preopen'
             AND detail->>'prereg_hash'=ANY($4) AND detail->'session'->>'open'=requested.session_open
           ORDER BY id DESC LIMIT 1
         ) latest ON true ORDER BY requested.ordinal",
    )
    .bind(ACCOUNT)
    .bind(vec!["XAUUSD"])
    .bind(vec!["2026-11-23T01:00:00Z"])
    .bind(vec!["hash-live", "hash-18407"])
    .fetch_all(&planner)
    .await
    .unwrap()
    .join("\n");
    assert!(
        preopen_plan.contains("trading_decisions_s3_preopen_lookup"),
        "preopen::stored_many plan did not use trading_decisions_s3_preopen_lookup:\n{preopen_plan}"
    );

    let stats_plan = sqlx::query_scalar::<_, String>(
        "EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)
         SELECT a.account_id,
                (SELECT t.received_at FROM ticks t
                 WHERE t.account_id = a.account_id
                   AND t.received_at > now() - interval '2 days'
                 ORDER BY t.received_at DESC LIMIT 1) AS last,
                (SELECT count(*) FROM ticks t
                 WHERE t.account_id = a.account_id
                   AND t.received_at > now() - interval '1 hour') AS n
         FROM accounts a
         WHERE a.enabled
         ORDER BY a.account_id",
    )
    .fetch_all(&planner)
    .await
    .unwrap()
    .join("\n");
    assert!(
        stats_plan.contains("_account_id_received_at_idx"),
        "ticks::stats plan did not use partitioned ticks_account_received_at index:\n{stats_plan}"
    );

    sqlx::query("ROLLBACK").execute(&planner).await.unwrap();
    planner.close().await;
}

#[test]
fn facts_and_fill_index_track_the_broker_fill_kinds() {
    let expected = FILL_KINDS.iter().copied().collect::<BTreeSet<_>>();
    let migration =
        include_str!("../../../migrations/20261122000023_trading_events_fill_index.sql");
    for sql in [FACTS_SQL, migration] {
        let (_, predicate) = sql.split_once("kind IN").expect("literal fill predicate");
        let values = predicate
            .trim_start()
            .strip_prefix('(')
            .unwrap()
            .split_once(')')
            .unwrap()
            .0;
        let kinds = values
            .split(',')
            .map(|v| v.trim().trim_matches('\''))
            .collect::<BTreeSet<_>>();
        assert_eq!(kinds, expected);
    }
}

async fn facts_rows(pool: &PgPool, strategy: &str, legacy: bool) -> Vec<serde_json::Value> {
    let statement = if legacy { LEGACY_FACTS_SQL } else { FACTS_SQL };
    let sql = format!("SELECT to_jsonb(f) FROM ({statement}) f ORDER BY f.position_id");
    let mut query = sqlx::query_scalar(&sql).bind(777_i64).bind(strategy);
    if legacy {
        query = query.bind(FILL_KINDS);
    }
    query.fetch_all(pool).await.unwrap()
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn fill_index_bounds_event_probes_and_preserves_position_evidence(pool: PgPool) {
    const S3_POSITIONS: usize = 200;
    const INDEX: &str = "trading_events_fills_account_position";
    sqlx::raw_sql(include_str!("fixtures/outcomes_fill_histories.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ANALYZE").execute(&pool).await.unwrap();

    // Exercise both strategy branches, all four fill kinds, and every returned
    // Facts column, including NULLs. The legacy query is frozen at c90b588.
    for (strategy, expected_positions) in [("s3", S3_POSITIONS), ("s1", 1)] {
        let reference = facts_rows(&pool, strategy, true).await;
        let actual = facts_rows(&pool, strategy, false).await;
        assert_eq!(actual.len(), expected_positions);
        assert_eq!(actual.len(), reference.len());
        for (row, expected) in actual.iter().zip(&reference) {
            assert_eq!(row, expected, "{strategy} position {}", row["position_id"]);
        }
    }

    // Also exercise the public reader, which scales R to the filled share
    // and excludes contradictory histories, missing costs, and missing deals.
    let (trades, unmeasured) = store::trading::closed_trades(&pool, 777, "s3:")
        .await
        .unwrap();
    let excluded = [2, 3, 6, 7, 9, 11, 12, 16];
    let complete: Vec<i64> = (1..=S3_POSITIONS as i64)
        .filter(|p| !excluded.contains(p))
        .collect();
    assert_eq!(unmeasured, excluded.len());
    assert_eq!(
        trades.iter().map(|t| t.position_id).collect::<Vec<_>>(),
        complete
    );
    let closed_at = Utc.with_ymd_and_hms(2024, 1, 15, 0, 10, 0).unwrap();
    for t in trades {
        let key = if t.position_id == 15 {
            "s3:15-positive".to_owned()
        } else {
            format!("s3:{}", t.position_id)
        };
        assert_eq!(t.entry_key, key);
        assert_eq!(t.closed_at, closed_at);
        // Position 13 filled half of its requested volume, so the same net money earns 2R.
        assert_eq!(t.r, if t.position_id == 13 { 2.0 } else { 1.0 });
    }

    let assessment = goals::assess(&pool, 777, "s3").await.unwrap();
    assert_eq!(assessment.latest_observed_exit_at, Some(closed_at));
    let position_reasons: Vec<_> = assessment
        .missing_reasons
        .iter()
        .filter(|reason| reason.starts_with("position "))
        .map(String::as_str)
        .collect();
    assert_eq!(position_reasons, [
        "position 11: terminal exit receipts await complete broker history",
        "position 12: positive-volume history has an unsupported deal status",
        "position 16: an opening increment lacks original owned-order provenance",
        "position 16: no positive owned opening receipt",
        "position 2: an opening increment lacks original owned-order provenance",
        "position 3: closing costs or monetary precision missing",
        "position 6: closing history exceeds proven opening quantity",
        "position 6: opening history trails confirmed opening receipt quantity or deal identity",
        "position 7: unclassified owned fill awaits authoritative history",
        "position 9: terminal exit receipts await complete broker history",
    ]);

    let index_present: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = 'public' AND indexname = $1)",
    )
    .bind(INDEX)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(index_present, "missing {INDEX}");

    // Use a planner-generated generic plan, as a long-lived sqlx connection
    // can do after repeated executions. Let PostgreSQL choose its own scans.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL plan_cache_mode = force_generic_plan")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::raw_sql(&format!("PREPARE outcome_plan(bigint,text) AS {FACTS_SQL}"))
        .execute(&mut *tx)
        .await
        .unwrap();
    let explain = "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) EXECUTE outcome_plan(777, 's3')";
    let plan: serde_json::Value = sqlx::query_scalar(explain)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DEALLOCATE outcome_plan")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();

    let root = &plan[0]["Plan"];
    let n = S3_POSITIONS as f64;
    assert_eq!(root["Actual Rows"].as_f64(), Some(n));
    let mut stack = vec![root];
    let mut fill_index_read = false;
    let mut discarded_join_pairs = 0.0;
    while let Some(node) = stack.pop() {
        let loops = node["Actual Loops"].as_f64().unwrap();
        let rows = node["Actual Rows"].as_f64().unwrap();
        if node["Index Name"].as_str() == Some(INDEX) && loops > 0.0 && rows > 0.0 {
            fill_index_read = true;
        }
        // A correlated probe per position can be linear. A probe per pair of
        // positions, or a repeated scan of all event rows, is the regression.
        if node["Parent Relationship"] == "SubPlan" || node["Relation Name"] == "trading_events" {
            assert!(loops <= 2.0 * n, "excessive probe loops: {node}");
        }
        let scanned = (rows + node["Rows Removed by Filter"].as_f64().unwrap_or(0.0)) * loops;
        if node["Relation Name"] == "trading_events" {
            assert!(scanned <= 8.0 * n, "excessive event rows scanned: {node}");
        }
        if node["Node Type"] == "CTE Scan" && loops > 1.0 {
            assert!(scanned <= 32.0 * n, "repeated full CTE scans: {node}");
        }
        // EXPLAIN gives per-loop averages. A nested loop over two
        // materialized CTEs may discard N² pairs with "Actual Loops" of one.
        discarded_join_pairs += loops * node["Rows Removed by Join Filter"].as_f64().unwrap_or(0.0);
        if let Some(children) = node["Plans"].as_array() {
            stack.extend(children);
        }
    }
    // Allow ordinary fixed fan-out across all joins. A single 200×200
    // position comparison exceeds this budget by more than a factor of six.
    assert!(
        discarded_join_pairs <= 32.0 * n,
        "join filters discarded {discarded_join_pairs} pairs for {n} positions"
    );
    assert!(
        fill_index_read,
        "expected a nonempty scan of {INDEX}: {plan}"
    );
}
