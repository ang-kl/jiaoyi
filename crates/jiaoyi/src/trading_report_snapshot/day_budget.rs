//! Retain a Singapore opening equity only when independent broker marks prove
//! the same flat USD cash balance on both sides of midnight.
use super::*;
use chrono_tz::Asia::Singapore;

pub(super) async fn observe(
    pool: &PgPool,
    session: &AccountSession<'_>,
    read: &Read,
    detail: &Value,
    market: &Market,
) -> anyhow::Result<()> {
    let account = session.account().id();
    let expected = if account == 43002148 {
        ("live", 1251442)
    } else {
        ("demo", 5203012)
    };
    if detail["environment"] != expected.0
        || read.trader.trader_login != Some(expected.1)
        || read.trader.access_rights != Some(0)
        || read.trader.ctid_trader_account_id != account
        || detail["currency"] != "USD"
        || detail["source_complete"] != true
    {
        return Ok(());
    }
    let Some(version) = read.trader.balance_version else {
        return Ok(());
    };
    let day = read.observed.with_timezone(&Singapore).date_naive();
    let midnight = Singapore
        .from_local_datetime(&day.and_time(NaiveTime::MIN))
        .single()
        .context("Singapore midnight")?
        .with_timezone(&Utc);
    if read.started >= midnight
        && read.observed <= midnight + chrono::Duration::seconds(90)
        && read.book.position.is_empty()
        && read.book.order.is_empty()
    {
        sqlx::query(
            "INSERT INTO day_budget_opening(account_id,sgt_day,equity_usd,source)
            SELECT account_id,$2,(detail->>'equity')::numeric,'broker_flat_marks_across_midnight'
            FROM report_account_snapshots WHERE account_id=$1 AND sample_key='latest'
              AND observed_at >= $3::timestamptz - interval '90 seconds' AND observed_at < $3
              AND detail->>'source_complete'='true' AND detail->>'currency'='USD'
              AND detail->>'environment'=$6 AND detail->>'open_positions'='0'
              AND detail->>'pending_orders'='0' AND (detail->>'balance_version')::bigint=$4
              AND (detail->>'equity')::float8=$5 AND (detail->>'balance')::float8=$5
            ON CONFLICT DO NOTHING",
        )
        .bind(account)
        .bind(day)
        .bind(midnight)
        .bind(version)
        .bind(detail["equity"].as_f64())
        .bind(expected.0)
        .execute(pool)
        .await?;
    }
    let anchored: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM day_budget_opening WHERE account_id=$1 AND sgt_day=$2)",
    )
    .bind(account)
    .bind(day)
    .fetch_one(pool)
    .await?;
    if !anchored {
        return Ok(());
    }
    let flows = session
        .cash_flow_history(
            midnight.timestamp_millis(),
            read.observed.timestamp_millis(),
        )
        .await?;
    let (net, _, _) = flow_totals(&flows).context("unknown broker funding operation")?;
    // Conservative observed commission per actual instrument and account.
    // Unknown commission or FX leaves that instrument without a cost estimate.
    let rows = sqlx::query("SELECT broker_symbol_id,
        max(abs(commission::numeric)/power(10::numeric,money_digits)/(filled_volume::numeric/100))::float8 AS fee
        FROM deals WHERE account_id=$1 AND executed_at BETWEEN $2::timestamptz-interval '30 days' AND $2
        AND commission IS NOT NULL AND money_digits BETWEEN 0 AND 18 AND filled_volume>0
        GROUP BY broker_symbol_id")
        .bind(account).bind(read.observed).fetch_all(pool).await?;
    let mut rates = HashMap::new();
    for row in rows {
        let id = row.get("broker_symbol_id");
        if let (Some(mid), Some(spread), Some(fx)) = (
            market.mid.get(&id),
            market.spread.get(&id),
            market.symbol_rate(id, read.trader.deposit_asset_id),
        ) {
            let slip = jiaoyi_core::strategy3::macro_pullback::LIVE_SLIPPAGE_BPS_PER_SIDE;
            let costs =
                2.0 * row.get::<f64, _>("fee") + (spread + 2.0 * mid * slip / 10_000.0) * fx;
            if costs.is_finite() && costs >= 0.0 {
                rates.insert(id, costs);
            }
        }
    }
    sqlx::query("INSERT INTO day_budget_observations VALUES($1,$2,$3,$4,$5::float8,$6)
        ON CONFLICT(account_id) DO UPDATE SET sgt_day=excluded.sgt_day, observed_at=excluded.observed_at,
        balance_version=excluded.balance_version, net_external_flow=excluded.net_external_flow,
        costs_per_unit=excluded.costs_per_unit WHERE day_budget_observations.observed_at<excluded.observed_at")
        .bind(account).bind(day).bind(read.observed).bind(version).bind(net).bind(json!(rates)).execute(pool).await?;
    Ok(())
}
