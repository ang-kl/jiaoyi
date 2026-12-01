//! One read-only observation for the offline JPN225 study. The Python driver owns the clock and files.
use std::str::FromStr;

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Duration, Utc};
use jiaoyi_core::allowlist::Environment;
use jiaoyi_ctrader::{market_hours::ContractCalendar, messages::ProtoOaSymbol, trading::Side};
use jiaoyi_store::sqlx::{self, postgres::PgConnectOptions, postgres::PgPoolOptions, PgPool, Row};
use prost::Message;
use serde_json::{json, Value};

const ROW_LIMIT: i64 = 250_000;

fn intervals(c: &ContractCalendar, op: DateTime<Utc>, side: Side) -> Vec<[i64; 2]> {
    let mut windows: Vec<[i64; 2]> = Vec::new();
    for second in 0..150 * 60 {
        let at = op + Duration::seconds(second);
        if c.validate(at, side).is_err() {
            continue;
        }
        let ms = at.timestamp_millis();
        if let Some(last) = windows.last_mut().filter(|last| last[1] == ms) {
            last[1] += 1000;
        } else {
            windows.push([ms, ms + 1000]);
        }
    }
    windows
}

async fn recorded(pool: &PgPool, account: i64, id: i64, op: DateTime<Utc>) -> Result<Value> {
    let lo = op - Duration::minutes(25);
    let hi = op + Duration::minutes(150);
    let edge = Duration::seconds(10);
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let db_now: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut *tx)
        .await?;
    ensure!(db_now >= hi + edge, "morning export is still open");
    let ticks = sqlx::query("SELECT received_at,broker_timestamp,session_id,seq,bid_e5,ask_e5
        FROM ticks WHERE account_id=$1 AND broker_symbol_id=$2 AND received_at >= $3 AND received_at < $4
        ORDER BY received_at,session_id,seq LIMIT $5")
        .bind(account).bind(id).bind(lo-edge).bind(hi+edge).bind(ROW_LIMIT+1)
        .fetch_all(&mut *tx).await?;
    ensure!(
        ticks.len() <= ROW_LIMIT as usize,
        "recorded tick row cap reached"
    );
    let start: Option<String> = sqlx::query_scalar(
        "SELECT detail->>'session_id' FROM trading_decisions
        WHERE account_id=$1 AND kind='tick_recording_started' AND detail->>'marker_version'='1'
        AND at <= $2 ORDER BY at DESC,id DESC LIMIT 1",
    )
    .bind(account)
    .bind(lo)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    // Include delayed durable writes for events observed inside the window.
    let interrupted: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM trading_decisions
        WHERE account_id=$1 AND kind IN ('tick_recording_gap','tick_recording_started')
          AND at >= $2 AND COALESCE((detail->>'observed_at')::timestamptz,at) >= $2
          AND COALESCE((detail->>'observed_at')::timestamptz,at) < $3)",
    )
    .bind(account)
    .bind(lo)
    .bind(hi)
    .fetch_one(&mut *tx)
    .await?;
    let before: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ticks WHERE account_id=$1
        AND broker_symbol_id=$2 AND session_id=$3 AND received_at >= $4 AND received_at < $5)",
    )
    .bind(account)
    .bind(id)
    .bind(&start)
    .bind(lo - Duration::hours(1))
    .bind(lo)
    .fetch_one(&mut *tx)
    .await?;
    // Another subscribed instrument can witness the end during a quiet JPN225 interval.
    let after: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ticks WHERE account_id=$1
        AND session_id=$2 AND received_at >= $3 AND received_at < $4)",
    )
    .bind(account)
    .bind(&start)
    .bind(hi)
    .bind(hi + edge)
    .fetch_one(&mut *tx)
    .await?;
    let rows: Vec<_> = ticks
        .iter()
        .map(|r| {
            json!([
                r.get::<DateTime<Utc>, _>("received_at").timestamp_millis(),
                r.get::<Option<i64>, _>("broker_timestamp"),
                r.get::<Option<String>, _>("session_id"),
                r.get::<Option<i64>, _>("seq"),
                r.get::<Option<i64>, _>("bid_e5"),
                r.get::<Option<i64>, _>("ask_e5")
            ])
        })
        .collect();
    tx.rollback().await?;
    Ok(
        json!({"source":"jiaoyi.ticks","from_ms":lo.timestamp_millis(),"to_ms":hi.timestamp_millis(),
        "recorder_session":start,"interrupted":interrupted,"subscribed_before":before,"recorder_after":after,"rows":rows}),
    )
}

async fn observe(pool: &PgPool, phase: &str, account: i64, op: DateTime<Utc>) -> Result<Value> {
    let (env, expected_login) = match account {
        43002148 => ("live", 1251442_i64),
        46130058 => ("demo", 5203012_i64),
        _ => anyhow::bail!("unregistered capture account"),
    };
    let symbols = sqlx::query(
        "SELECT s.broker_symbol_id,s.raw,s.read_at FROM accounts a JOIN symbols s USING(account_id)
        WHERE a.account_id=$1 AND a.environment=$2 AND a.login=$3 AND a.enabled AND s.name='JPN225'
        AND s.listed_enabled IS DISTINCT FROM FALSE LIMIT 2",
    )
    .bind(account)
    .bind(env)
    .bind(expected_login)
    .fetch_all(pool)
    .await?;
    ensure!(
        symbols.len() == 1,
        "exact enabled account/instrument missing or ambiguous"
    );
    let trader = sqlx::query(
        "SELECT broker_name,trader_login,access_rights,read_at FROM trader_reads
         WHERE account_id=$1 ORDER BY id DESC LIMIT 1",
    )
    .bind(account)
    .fetch_optional(pool)
    .await?
    .context("Pepperstone trader identity unverified")?;
    let broker: Option<String> = trader.get("broker_name");
    ensure!(
        broker.is_some_and(|s| s
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w.eq_ignore_ascii_case("Pepperstone")))
            && trader.get::<Option<i64>, _>("trader_login") == Some(expected_login),
        "Pepperstone trader identity unverified"
    );
    let id: i64 = symbols[0].get("broker_symbol_id");
    let raw = ProtoOaSymbol::decode(symbols[0].get::<Vec<u8>, _>("raw").as_slice())?;
    ensure!(
        raw.symbol_id == id && id > 0,
        "contract instrument mismatch"
    );
    let contract = json!({"digits":raw.digits,"min_volume":raw.min_volume,"lot_size":raw.lot_size,"step_volume":raw.step_volume});
    let mut out = json!({"account":account,"environment":env,"venue":"Pepperstone","symbol":"JPN225","instrument":id,
      "session_open_ms":op.timestamp_millis(),"contract":contract,"contract_read_ms":symbols[0].get::<DateTime<Utc>,_>("read_at").timestamp_millis()});
    if phase == "export" {
        let mut tape = recorded(pool, account, id, op).await?;
        tape.as_object_mut()
            .unwrap()
            .extend(out.as_object().unwrap().clone());
        return Ok(tape);
    }
    if phase == "start" {
        return Ok(out);
    }
    let started = Utc::now();
    let db_time: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(pool)
        .await?;
    let finished = Utc::now();
    out["clock_ok"] = json!(
        db_time >= started - Duration::seconds(1)
            && db_time <= finished + Duration::seconds(1)
            && finished - started <= Duration::seconds(1)
    );
    if phase == "prepare" || phase == "ready" {
        if phase == "prepare" {
            out["spread_median_points_and_samples"] =
                json!(jiaoyi_store::strategy3::median_spread(pool, account, id).await?);
        }
        if let Ok(c) = ContractCalendar::from_symbol(&raw) {
            out["broker_open_intervals_ms"] = json!(intervals(&c, op, Side::Buy));
            out["broker_short_intervals_ms"] = json!(intervals(&c, op, Side::Sell));
        }
        out["commission_rate"] = json!(raw.precise_trading_commission_rate);
        out["commission_type"] = json!(raw.commission_type);
        out["minimum_commission"] = json!(raw.precise_min_commission);
        let sides=sqlx::query("SELECT side, price, broker_ms FROM (SELECT bid_e5 AS price,broker_timestamp AS broker_ms,'bid' AS side FROM ticks
            WHERE account_id=$1 AND broker_symbol_id=$2 AND received_at BETWEEN now()-interval '5 seconds' AND now()
            AND bid_e5 IS NOT NULL ORDER BY received_at DESC,seq DESC LIMIT 1) b UNION ALL
            SELECT 'ask',ask_e5,broker_timestamp FROM (SELECT ask_e5,broker_timestamp FROM ticks WHERE account_id=$1
            AND broker_symbol_id=$2 AND received_at BETWEEN now()-interval '5 seconds' AND now()
            AND ask_e5 IS NOT NULL ORDER BY received_at DESC,seq DESC LIMIT 1) a")
            .bind(account).bind(id).fetch_all(pool).await?;
        for r in sides {
            out[r.get::<&str, _>("side")] = json!([
                r.get::<i64, _>("price"),
                r.get::<Option<i64>, _>("broker_ms")
            ]);
        }
    } else {
        ensure!(phase == "entry", "unknown phase");
        let mode = if env == "live" {
            Environment::Live
        } else {
            Environment::Demo
        };
        let calendar = ContractCalendar::from_symbol(&raw).ok();
        for (field, side) in [
            ("broker_buy_open", Side::Buy),
            ("broker_sell_open", Side::Sell),
        ] {
            out[field] = json!(calendar.as_ref().map(|c| c.validate(db_time, side).is_ok()));
        }
        let rules = jiaoyi::strategy3::rules(pool, account, mode).await?;
        out["unpaused"] = json!(!rules.paused);
        out["approved_open_risk_pct"] = json!(rules.open_risk_pct);
        out["settings_version"] = json!(rules.version);
        out["unresolved_for_instrument"] = json!(jiaoyi_store::trading::open_intents_unresolved(
            pool, account
        )
        .await?
        .iter()
        .filter(|i| i.symbol_id.is_none() || i.symbol_id == Some(id))
        .count());
        out["permissions_read_ms"] =
            json!(trader.get::<DateTime<Utc>, _>("read_at").timestamp_millis());
        out["access_rights"] = json!(trader.get::<Option<i32>, _>("access_rights"));
        out["book"]=sqlx::query_scalar::<_,Value>("SELECT jsonb_build_object('at_ms',floor(extract(epoch from observed_at)*1000)::bigint,
            'complete',detail->'source_complete','stable',detail->'book_stable','positions',detail->'open_positions',
            'orders',detail->'pending_orders','used_margin',detail->'used_margin','margin_pct',detail->'margin_level')
            FROM report_account_snapshots WHERE account_id=$1 AND sample_key='latest'")
            .bind(account).fetch_optional(pool).await?.unwrap_or(Value::Null);
    }
    Ok(out)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    ensure!(
        args.len() == 3,
        "usage: jpn225_capture PHASE ACCOUNT TOKYO_OPEN_EPOCH_MS"
    );
    let op =
        DateTime::from_timestamp_millis(args[2].parse()?).context("invalid opening instant")?;
    // Frozen prospective dates only. 09:00 Tokyo corresponds to exactly 00:00 UTC.
    let day = op.date_naive().to_string();
    use chrono::Datelike;
    ensure!(
        ("2026-12-02"..="2026-12-30").contains(&day.as_str())
            && op.timestamp_millis() % 86_400_000 == 0
            && op.weekday().num_days_from_monday() < 5,
        "outside the frozen JPX capture window"
    );
    let options = PgConnectOptions::from_str(&std::env::var("JIAOYI_FADE_READONLY_DATABASE_URL")?)
        .context("invalid read-only connection options")?
        .options([
            ("default_transaction_read_only", "on"),
            ("statement_timeout", "8000"),
            ("lock_timeout", "1000"),
        ]);
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_with(options)
        .await?;
    let mode: String = sqlx::query_scalar("SHOW transaction_read_only")
        .fetch_one(&pool)
        .await?;
    ensure!(mode == "on", "read-only session unverified");
    println!("{}", observe(&pool, &args[0], args[1].parse()?, op).await?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_ctrader::messages::ProtoOaInterval;
    const DEMO: i64 = 46130058;
    const ID: i64 = 321;

    async fn seed(pool: &PgPool, op: DateTime<Utc>) -> Result<()> {
        sqlx::query("INSERT INTO accounts(account_id,environment,login,currency,role,enabled) VALUES($1,'demo',5203012,'USD','research',true)")
            .bind(DEMO).execute(pool).await?;
        let symbol = ProtoOaSymbol {
            symbol_id: ID,
            digits: 1,
            lot_size: Some(1000),
            min_volume: Some(100),
            step_volume: Some(100),
            schedule_time_zone: Some("Asia/Tokyo".into()),
            schedule: vec![ProtoOaInterval {
                start_second: 0,
                end_second: 604800,
            }],
            enable_short_selling: Some(false),
            ..Default::default()
        };
        sqlx::query("INSERT INTO symbols(account_id,broker_symbol_id,name,asset_class,digits,pip_position,raw,read_at)
            VALUES($1,$2,'JPN225','index',1,0,$3,now())").bind(DEMO).bind(ID).bind(symbol.encode_to_vec()).execute(pool).await?;
        sqlx::query("INSERT INTO trader_reads(account_id,balance,deposit_asset_id,broker_name,trader_login,access_rights)
            VALUES($1,0,1,'Pepperstone Limited',5203012,0)").bind(DEMO).execute(pool).await?;
        let lo = op - Duration::minutes(25);
        jiaoyi_store::ticks::ensure_partitions(pool, lo.date_naive(), 2).await?;
        sqlx::query("INSERT INTO trading_decisions(account_id,at,kind,reason,detail)
            VALUES($1,$2,'tick_recording_started','test',$3)").bind(DEMO).bind(lo-Duration::seconds(10))
            .bind(json!({"marker_version":1,"session_id":"test-session","observed_at":lo-Duration::seconds(10)})).execute(pool).await?;
        for (n, id, at) in [
            (1, ID, lo - Duration::seconds(1)),
            (2, ID, lo),
            (4, ID, lo + Duration::milliseconds(20)),
            (7, ID, op - Duration::milliseconds(300)),
            (12, ID, op + Duration::milliseconds(275)),
            (24, ID, op + Duration::minutes(30)),
            (50, 888, op + Duration::minutes(150)),
        ] {
            sqlx::query("INSERT INTO ticks(account_id,broker_symbol_id,received_at,broker_timestamp,session_id,seq,bid_e5,ask_e5)
                VALUES($1,$2,$3,$4,'test-session',$5,$6,$7)")
                .bind(DEMO).bind(id).bind(at).bind(at.timestamp_millis()-5).bind(n as i64).bind(100000_i64+n*1000).bind(100010_i64+n*1000).execute(pool).await?;
        }
        Ok(())
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn capture_reads_account_contract_calendar_and_recorded_sides(
        pool: PgPool,
    ) -> Result<()> {
        let op = "2026-11-30T00:00:00Z".parse()?;
        seed(&pool, op).await?;
        let prep = observe(&pool, "prepare", DEMO, op).await?;
        assert_eq!(prep["contract"]["min_volume"], 100);
        assert_eq!(
            prep["broker_open_intervals_ms"],
            json!([[
                op.timestamp_millis(),
                (op + Duration::minutes(150)).timestamp_millis()
            ]])
        );
        assert_eq!(prep["broker_short_intervals_ms"], json!([]));
        let tape = observe(&pool, "export", DEMO, op).await?;
        assert_eq!(tape["subscribed_before"], true);
        assert_eq!(tape["recorder_after"], true);
        assert_eq!(tape["rows"].as_array().unwrap().len(), 6);
        assert_eq!(
            tape["rows"][1][1],
            (op - Duration::minutes(25)).timestamp_millis() - 5
        );
        assert_eq!(tape["interrupted"], false);
        assert_eq!(tape["recorder_session"], "test-session");
        // Pass the SQL export straight to the actual offline Python tape/signal reader.
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        let mut child = Command::new("python3")
            .current_dir(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ops/research"),
            )
            .args([
                "-B",
                "-c",
                r#"import json,sys
from datetime import date
from jpn225_fade_capture import recorded_tape
from jpn225_fade import opening,signal
source=json.load(sys.stdin)
day=date(2026,11,30)
t=recorded_tape(source,source["account"],day,"disposable-pg-fixture")
s=signal(t,opening(day))
assert (s["open_bid"],s["last_bid"])==(1.04,1.07)
assert any(q.at==opening(day)+275 and q.bid==1.12 for q in t.quotes)
"#,
            ])
            .stdin(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&tape)?)?;
        assert!(child.wait()?.success());
        assert!(observe(&pool, "start", 43002148, op).await.is_err());
        let entry = observe(&pool, "entry", DEMO, op).await?;
        assert_eq!(entry["access_rights"], 0);
        assert!(entry["book"].is_null());
        sqlx::query(
            "INSERT INTO trading_decisions(account_id,at,kind,reason,detail)
            VALUES($1,$2,'tick_recording_gap','test',$3)",
        )
        .bind(DEMO)
        .bind(op + Duration::minutes(155))
        .bind(json!({"marker_version":1,"session_id":"test-session","observed_at":op}))
        .execute(&pool)
        .await?;
        assert_eq!(
            observe(&pool, "export", DEMO, op).await?["interrupted"],
            true
        );
        sqlx::query("UPDATE symbols SET name='JPN225-FUT' WHERE account_id=$1")
            .bind(DEMO)
            .execute(&pool)
            .await?;
        assert!(observe(&pool, "ready", DEMO, op).await.is_err());
        Ok(())
    }
}
