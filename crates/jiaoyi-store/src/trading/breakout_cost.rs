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
    let rows = sqlx::query("SELECT o.symbol, o.detail #>> '{setup,session,open}' AS opened,
               o.side, f.decision_price, fills.vwap, f.sent_at
        FROM strategy3_orders o
        JOIN LATERAL (SELECT decision_price, sent_at FROM strategy3_fills
            WHERE account_id=o.account_id AND entry_key=o.entry_key AND kind='open' AND outcome='filled'
            AND decision_price>0 ORDER BY id LIMIT 1) f ON true
        JOIN LATERAL (
            SELECT SUM(e.volume * e.price) / NULLIF(SUM(e.volume),0) AS vwap
            FROM (SELECT DISTINCT ON (deal_id) volume, price FROM trading_events
                  WHERE account_id=o.account_id AND entry_key=o.entry_key AND symbol_id=o.symbol_id
                    AND kind IN ('ORDER_FILLED','ORDER_PARTIAL_FILL') AND deal_id IS NOT NULL
                  ORDER BY deal_id, id) e
            HAVING bool_and(e.volume IS NOT NULL AND e.volume > 0 AND e.price IS NOT NULL AND e.price > 0)
               AND SUM(e.volume)=o.volume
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
