//! Private per-position readbacks. Never infer broker protection from an
//! accepted amendment or let a previous snapshot verify a changed position.
use super::*;

fn issues(row: &Value) -> [(&'static str, bool, &'static str); 2] {
    let valid = |p: &Value| p.as_f64().is_some_and(|n| n.is_finite() && n > 0.);
    let missing = !valid(&row["broker_tp"]);
    let mismatch = row["expected_broker_tp"]
        .as_f64()
        .zip(row["broker_tp"].as_f64())
        .is_some_and(|(a, b)| (a - b).abs() > 1e-8);
    let status = row["native_status"]
        .as_str()
        .or_else(|| row["target_status"].as_str());
    let sl_alert = !valid(&row["stop_loss"])
        || matches!(
            status,
            Some(
                "repair_stop_unverified"
                    | "native_stop_mismatch"
                    | "native_stop_and_target_mismatch"
            )
        );
    let tp_alert = (missing && row["target_required"] == true)
        || mismatch
        || row["recovery_hold"].is_string()
        || matches!(
            status,
            Some(
                "repair_identity_unverified"
                    | "repair_target_unverified"
                    | "native_target_mismatch"
                    | "native_stop_and_target_mismatch"
                    | "native_tp_identity_unverified"
            )
        );
    [
        ("SL", sl_alert, "Stop loss missing or inconsistent. Review the broker position immediately."),
        ("TP", tp_alert,"Take profit missing, inconsistent or recovery held. Check broker protection and close receipts."),
    ]
}

pub(crate) fn publish(
    live: &LivenessMap,
    account: i64,
    env: Environment,
    strategy: &'static str,
    at: DateTime<Utc>,
    rows: impl Iterator<Item = Value>,
) {
    let mut next = HashMap::new();
    for mut row in rows {
        let Some(pid) = row["position_id"].as_i64() else {
            continue;
        };
        row["observed_at"] = json!(at);
        let mut alerts = Vec::new();
        for (field, active, reason) in issues(&row) {
            let scope = format!("protection/{pid}/{field}");
            if active {
                alerts.push(field);
                crate::human_alerts::blocked(env, account, strategy, &scope, reason);
            } else {
                crate::human_alerts::cleared(env, account, strategy, &scope);
            }
        }
        row["alerts"] = json!(alerts);
        next.insert(pid, row);
    }
    beat(live, account, |l| {
        for (&id, row) in &next {
            if row["alerts"].as_array().is_some_and(|a| !a.is_empty())
                && l.protection
                    .get(&id)
                    .is_none_or(|old| old["alerts"] != row["alerts"])
            {
                tracing::warn!(account, strategy, position=id, fields=%row["alerts"],"unresolved cTrader position protection");
            }
        }
        l.protection = next;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_stop_target_and_review_alerts_respect_opt_out() {
        for (status, expected) in [
            ("native_stop_mismatch", [true, false]),
            ("native_target_mismatch", [false, true]),
            ("native_stop_and_target_mismatch", [true, true]),
        ] {
            let row = json!({"stop_loss":1.,"broker_tp":2.,"target_required":true,"native_status":status});
            assert_eq!(issues(&row).map(|(_, active, _)| active), expected);
        }
        let row = json!({"stop_loss":1.,"broker_tp":null,"target_required":false});
        let flags = |row: &Value| issues(row).map(|(_, active, _)| active);
        assert_eq!(flags(&row), [false, false]);
        assert_eq!(
            flags(&json!({"broker_tp":2.,"expected_broker_tp":2.})),
            [true, false]
        );
        assert_eq!(
            flags(&json!({"stop_loss":1.,"broker_tp":2.,"expected_broker_tp":3.})),
            [false, true]
        );
        assert_eq!(flags(&json!({"target_required":true})), [true, true]);
        assert_eq!(
            flags(&json!({"stop_loss":1.,"broker_tp":2.,"recovery_hold":"conflict"})),
            [false, true]
        );
    }
}
