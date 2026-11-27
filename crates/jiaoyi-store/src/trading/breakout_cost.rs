//! Descriptive samples beside the operational fallback. Never an entry/exit gate.
use chrono::{DateTime, NaiveDate, Timelike, Utc};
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
        open: DateTime<Utc>,
        at: DateTime<Utc>,
        kind: &str,
        reason: Option<&str>,
        outcome: &str,
        bps: Option<f64>,
    ) {
        // Historical v1 London/New York clocks in UTC, including both DST offsets.
        let session = match (open.hour(), open.minute()) {
            (7 | 8, 0) => "london",
            (13 | 14, 30) => "new_york",
            _ => "unclassified",
        };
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn breakouts_keep_adverse_tail_separate_from_mean_and_count_unpriced_receipts() {
        let at = "2026-11-24T14:30:00Z".parse().unwrap();
        let mut g = Groups::default();
        for v in [-1., 0., 1., 4.] {
            g.record(at, at, "open", None, "filled", Some(v));
        }
        g.record(at, at, "open", None, "rejected", None);
        g.record(at, at, "broker_exit", Some("stop_loss"), "filled", None);
        let a = g.rows();
        assert_eq!(a[1]["mean_signed_slippage_bps"], 1.);
        assert_eq!(a[1]["p95_signed_slippage_bps"], 4.);
        assert_eq!(a[1]["recorded_outcomes"]["rejected"], 1);
        assert_eq!(a[1]["sample_days_utc"], 1);
        assert!(a[0]["p95_signed_slippage_bps"].is_null());
    }
}
