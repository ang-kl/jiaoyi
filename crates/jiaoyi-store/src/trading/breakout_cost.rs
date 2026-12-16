//! Breakout cost reporting and broker-deal-based entry reserves.
use chrono::{DateTime, NaiveDate, Utc};
use jiaoyi_core::strategy3::macro_pullback::LIVE_SLIPPAGE_BPS_PER_SIDE;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Sample {
    outcomes: BTreeMap<String, usize>,
    days: BTreeSet<NaiveDate>,
    values: Vec<f64>,
    from_history: usize,
}

#[derive(Default)]
pub(super) struct Groups(BTreeMap<(&'static str, String), Sample>);

impl Groups {
    pub(super) fn record(
        &mut self,
        session: &'static str,
        at: DateTime<Utc>,
        kind: &str,
        reason: Option<&str>,
        outcome: &str,
        bps: Option<f64>,
    ) {
        let class = match kind {
            "open" => "market_entry",
            "broker_exit" => match reason {
                Some("stop_loss") => "broker_stop",
                Some("take_profit") => "broker_target",
                _ => "broker_exit_unknown",
            },
            "session_end" => "market_time_exit",
            _ => return,
        };
        let sample = self.0.entry((session, class.to_string())).or_default();
        *sample.outcomes.entry(outcome.to_string()).or_default() += 1;
        if matches!(outcome, "filled" | "partly_filled") {
            if let Some(bps) = bps.filter(|v| v.is_finite()) {
                sample.days.insert(at.date_naive());
                sample.values.push(bps);
            }
        }
    }
    pub(super) fn rows(self) -> Vec<Value> {
        self.0.into_iter().map(|((session,class),mut sample)| {
            sample.values.sort_by(f64::total_cmp);
            let n=sample.values.len();
            let mean=(n>0).then(|| sample.values.iter().sum::<f64>()/n as f64);
            let tail=(n>0).then(||sample.values[(n*95).div_ceil(100)-1]);
            json!({"opening_session":session,"order_type":class,"recorded_outcomes":sample.outcomes,
                "sample_days_utc":sample.days.len(),"priced_fills":n,
                "mean_signed_slippage_bps":mean,"p95_signed_slippage_bps":tail,
                "live_fallback_round_trip_bps":2.*LIVE_SLIPPAGE_BPS_PER_SIDE,
                "basis":if class.starts_with("broker_") {"broker exit versus inferred protective level"} else {"executed side versus decision quote"}})
        }).collect()
    }
}

/// Preserve sample coverage even when a cohort cannot set a reserve.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct EntrySlippage {
    pub sample_days_utc: usize,
    pub priced_fills: usize,
    pub measured_bps: Option<f64>,
    pub orders_completed_from_deal_history: usize,
}

pub type EntryProfiles = BTreeMap<(String, &'static str), EntrySlippage>;

/// Only fully priced, terminal orders contribute. Decision-to-fill includes
/// the movement during admission. Raw protective-exit estimates are proxies
/// and are kept out of this entry-side reserve.
pub async fn breakout_entry_profiles(
    pool: &sqlx::PgPool,
    account: i64,
) -> Result<EntryProfiles, sqlx::Error> {
    use sqlx::Row;
    // A delayed fill can be absent from the execution stream. Only recover
    // it via a single correlated broker order AND the exact filled position.
    // Collapse duplicates by deal ID, rejecting conflicting evidence.
    let rows = sqlx::query("SELECT o.symbol, o.detail #>> '{setup,session,open}' AS opened,
               o.side, f.decision_price, fills.vwap, f.sent_at, fills.recovered
        FROM strategy3_orders o
        JOIN LATERAL (SELECT decision_price, sent_at, position_id FROM strategy3_fills
            WHERE account_id=o.account_id AND entry_key=o.entry_key AND symbol=o.symbol
              AND kind='open' AND outcome='filled' AND decision_price>0
              AND sent_at BETWEEN now()-interval '90 days' AND now() ORDER BY id LIMIT 1) f ON true
        JOIN LATERAL (
            WITH events AS (
                SELECT deal_id, volume, price, order_id, position_id, symbol_id
                  FROM trading_events
                 WHERE account_id=o.account_id AND entry_key=o.entry_key
                   AND kind IN ('ORDER_FILLED','ORDER_PARTIAL_FILL','ORDER_ACCEPTED')
            ), evidence AS (
                SELECT deal_id, volume, price, false AS archived FROM events
                 WHERE deal_id IS NOT NULL AND symbol_id=o.symbol_id
                UNION ALL
                SELECT d.deal_id,d.filled_volume,d.execution_price,true FROM deals d
                 WHERE d.account_id=o.account_id AND d.position_id=f.position_id
                   AND d.order_id=(SELECT min(order_id) FROM events
                                    HAVING count(DISTINCT order_id)=1 AND min(order_id)>0)
                   AND d.broker_symbol_id=o.symbol_id AND d.trade_side=upper(o.side)
                   AND NOT d.is_closing AND d.deal_status IN ('FILLED','PARTIALLY_FILLED')
            ), unique_deals AS (
                SELECT deal_id,min(volume) AS volume,min(price) AS price,
                       bool_and(archived) AS recovered,
                       count(DISTINCT volume)=1 AND count(DISTINCT price)=1 AS consistent
                  FROM evidence GROUP BY deal_id
            )
            SELECT SUM(volume * price) / NULLIF(SUM(volume),0) AS vwap, bool_or(recovered) AS recovered
              FROM unique_deals
            HAVING bool_and(consistent AND volume>0 AND price>0 AND price<'Infinity'::float8)
               AND SUM(volume)=o.volume
               AND (SELECT count(DISTINCT order_id) FROM events)<=1
               AND NOT EXISTS (SELECT FROM events WHERE symbol_id<>o.symbol_id OR position_id<>f.position_id)
        ) fills ON true
        WHERE o.account_id=$1 AND o.kind='open' AND o.entry_key LIKE 's3:orb1:%'
          AND o.decided_at BETWEEN now()-interval '90 days' AND now()
")
        .bind(account).fetch_all(pool).await?;
    let mut samples = BTreeMap::<_, Sample>::new();
    for row in rows {
        let symbol: String = row.get("symbol");
        let Some(open) = row
            .get::<Option<String>, _>("opened")
            .and_then(|x| x.parse().ok())
        else {
            continue;
        };
        let session = jiaoyi_core::opening_range::execution_session(&symbol, open);
        let sign = match row.get::<Option<&str>, _>("side") {
            Some("buy") => 1.,
            Some("sell") => -1.,
            _ => continue,
        };
        let price: f64 = row.get("decision_price");
        let fill: f64 = row.get("vwap");
        let adverse = 10_000. * sign * (fill - price) / price;
        if session != "unclassified" && adverse.is_finite() {
            let sample = samples.entry((symbol, session)).or_default();
            sample
                .days
                .insert(row.get::<DateTime<Utc>, _>("sent_at").date_naive());
            sample.values.push(adverse);
            sample.from_history += usize::from(row.get::<bool, _>("recovered"));
        }
    }
    Ok(samples
        .into_iter()
        .map(|(key, mut s)| {
            let sample_days_utc = s.days.len();
            let priced_fills = s.values.len();
            let measured_bps = (sample_days_utc >= 30).then(|| {
                s.values.sort_by(f64::total_cmp);
                s.values[(priced_fills * 95).div_ceil(100) - 1].max(0.)
            });
            (
                key,
                EntrySlippage {
                    sample_days_utc,
                    priced_fills,
                    measured_bps,
                    orders_completed_from_deal_history: s.from_history,
                },
            )
        })
        .collect())
}

pub async fn breakout_entry_reserves(
    pool: &sqlx::PgPool,
    account: i64,
) -> Result<BTreeMap<(String, &'static str), f64>, sqlx::Error> {
    Ok(breakout_entry_profiles(pool, account)
        .await?
        .into_iter()
        .filter_map(|(key, sample)| sample.measured_bps.map(|v| (key, v)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn breakouts_keep_adverse_tail_separate_from_mean_and_count_unpriced_receipts() {
        let at = "2026-11-24T14:30:00Z".parse().unwrap();
        let mut g = Groups::default();
        for v in [-1., 0., 1., 4.] {
            g.record("london", at, "open", None, "filled", Some(v));
        }
        g.record("london", at, "open", None, "rejected", None);
        g.record(
            "london",
            at,
            "broker_exit",
            Some("stop_loss"),
            "filled",
            None,
        );
        let a = g.rows();
        assert_eq!(a[1]["mean_signed_slippage_bps"], 1.);
        assert_eq!(a[1]["p95_signed_slippage_bps"], 4.);
        assert_eq!(a[1]["recorded_outcomes"]["rejected"], 1);
        assert_eq!(a[1]["sample_days_utc"], 1);
        assert!(a[0]["p95_signed_slippage_bps"].is_null());
    }
}
