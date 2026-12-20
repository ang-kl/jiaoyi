//! Authenticated owner projection. The evaluator never grants order authority.
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub struct OwnerAccess {
    digest: Option<[u8; 32]>,
    profile: crate::http_access::Profile,
    audit_digest: Option<[u8; 32]>,
    research_digest: Option<[u8; 32]>,
}

impl OwnerAccess {
    pub fn from_env() -> Self {
        let profile = match std::env::var("JIAOYI_HTTP_PROFILE") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            // Invalid configuration disables private access, never the process.
            Err(std::env::VarError::NotUnicode(_)) => Some(String::new()),
        };
        Self::with_profile(
            profile.as_deref(),
            std::env::var("JIAOYI_UI_PASSWORD").ok().as_deref(),
            std::env::var("JIAOYI_AUDIT_BEARER_TOKEN").ok().as_deref(),
            std::env::var("JIAOYI_RESEARCH_BEARER_TOKEN")
                .ok()
                .as_deref(),
        )
    }

    pub fn new(password: Option<&str>) -> Self {
        Self::with_profile(None, password, None, None)
    }

    pub(crate) fn with_profile(
        profile: Option<&str>,
        password: Option<&str>,
        audit_token: Option<&str>,
        research_token: Option<&str>,
    ) -> Self {
        let profile = match profile {
            None | Some("legacy") => crate::http_access::Profile::Legacy,
            Some("private") => crate::http_access::Profile::Private,
            Some(_) => crate::http_access::Profile::Disabled,
        };
        // Machine secrets are opaque, high-entropy bearer tokens. Reject spaces,
        // control characters and accidentally identical role credentials.
        let token_digest = |token: Option<&str>| {
            token
                .filter(|value| {
                    (32..=4000).contains(&value.len())
                        && value.bytes().all(|b| b.is_ascii_graphic())
                })
                .map(|value| Sha256::digest(value.as_bytes()).into())
        };
        let audit_digest = token_digest(audit_token);
        let research_digest = token_digest(research_token);
        Self {
            digest: password
                .filter(|s| !s.trim().is_empty())
                .map(|s| Sha256::digest(s.as_bytes()).into()),
            profile,
            audit_digest,
            research_digest,
        }
    }

    pub(crate) fn profile(&self) -> crate::http_access::Profile {
        self.profile
    }

    pub fn authorise(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        if self.profile != crate::http_access::Profile::Legacy {
            return self.machine_authorise(headers, self.audit_digest);
        }
        self.legacy_authorise(headers)
    }

    pub(crate) fn authorise_research(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        if self.profile != crate::http_access::Profile::Legacy {
            return self.machine_authorise(headers, self.research_digest);
        }
        self.legacy_authorise(headers)
    }

    fn machine_authorise(
        &self,
        headers: &HeaderMap,
        expected: Option<[u8; 32]>,
    ) -> Result<(), StatusCode> {
        if self.profile != crate::http_access::Profile::Private
            || self.audit_digest.is_none()
            || self.research_digest.is_none()
            || self.audit_digest == self.research_digest
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let expected = expected.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        // Multiple Authorization headers are ambiguous; do not pick the first.
        if headers.get_all("authorization").iter().count() != 1 {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let header = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .filter(|value| value.len() <= 4096)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let (scheme, token) = header.split_once(' ').ok_or(StatusCode::UNAUTHORIZED)?;
        if !scheme.eq_ignore_ascii_case("Bearer") {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let actual: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let difference = expected
            .iter()
            .zip(actual)
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b));
        if difference == 0 {
            Ok(())
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    }

    fn legacy_authorise(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let expected = self.digest.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let header = headers
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .filter(|h| h.len() <= 4096)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let (scheme, credentials) = header.split_once(' ').ok_or(StatusCode::UNAUTHORIZED)?;
        let password = if scheme.eq_ignore_ascii_case("Bearer") {
            credentials.as_bytes().to_vec()
        } else if scheme.eq_ignore_ascii_case("Basic") {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(credentials)
                .map_err(|_| StatusCode::UNAUTHORIZED)?;
            decoded
                .strip_prefix(b"owner:")
                .ok_or(StatusCode::UNAUTHORIZED)?
                .to_vec()
        } else {
            return Err(StatusCode::UNAUTHORIZED);
        };
        let actual: [u8; 32] = Sha256::digest(&password).into();
        // Compare fixed-length digests without stopping at the first mismatch.
        let difference = expected
            .iter()
            .zip(actual)
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b));
        if difference == 0 {
            Ok(())
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

pub fn private_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert("cache-control", "no-store".parse().unwrap());
    headers.insert("vary", "Authorization".parse().unwrap());
    headers.insert("referrer-policy", "no-referrer".parse().unwrap());
    headers.insert("x-robots-tag", "noindex, nofollow".parse().unwrap());
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert(
        "content-security-policy",
        "default-src 'none'; script-src 'self'; connect-src 'self'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'"
            .parse()
            .unwrap(),
    );
    response
}

pub fn refusal(status: StatusCode) -> Response {
    let message = if status == StatusCode::SERVICE_UNAVAILABLE {
        "Owner access is not configured."
    } else {
        "Owner authentication required."
    };
    let mut response = (status, message).into_response();
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            "www-authenticate",
            "Basic realm=\"Jiaoyi owner\", charset=\"UTF-8\""
                .parse()
                .unwrap(),
        );
    }
    private_response(response)
}

fn text(value: &Value) -> String {
    use crate::status_page::esc;
    match value {
        Value::Null => "unknown".into(),
        Value::String(s) => esc(s),
        _ => esc(&value.to_string()),
    }
}

fn checks(value: &Value) -> String {
    let mut out = String::new();
    for check in value.as_array().into_iter().flatten() {
        out.push_str(&format!(
            "<div><b>{}: {}</b> — {}</div>",
            text(&check["name"]),
            text(&check["state"]),
            text(&check["reason"])
        ));
    }
    if out.is_empty() {
        "Awaiting assessment".into()
    } else {
        out
    }
}

fn incidents(value: &Value) -> String {
    let Some(rows) = value.as_array() else {
        return "Observer incident state unavailable".into();
    };
    if rows.is_empty() {
        return "No observer incident reported".into();
    }
    rows.iter()
        .take(3)
        .map(|item| {
            format!(
                "<div><b>{}: {}</b> — {} <small>(opened {})</small></div>",
                text(&item["kind"]),
                text(&item["state"]),
                text(&item["reason"]),
                text(&item["opened_at"])
            )
        })
        .collect()
}

pub const SCRIPT: &str = include_str!("owner_assessments.mjs");

fn current_book(account: &Value) -> bool {
    let now = chrono::Utc::now();
    let recent = |field: &str, seconds: i64| {
        account[field]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .is_some_and(|at| {
                let age = now.signed_duration_since(at);
                age.num_milliseconds() >= 0 && age.num_milliseconds() < seconds * 1000
            })
    };
    account["evidence_complete"] == true && recent("assessed_at", 15) && recent("book_at", 120)
}

/// Join the active strategy session to the private book only. Both the
/// initial snapshot and subsequent owner updates use this same projection.
pub(crate) fn attach_tp1(report: &mut Value, live: &crate::trading::LivenessMap) {
    for account in report["accounts"].as_array_mut().into_iter().flatten() {
        let Some(id) = account["account_id"].as_i64() else {
            continue;
        };
        if !current_book(account) {
            continue;
        }
        let Some(rows) = live
            .lock()
            .unwrap()
            .get(&id)
            .map(|l| l.adaptive_tp1.clone())
        else {
            continue;
        };
        for object in account["objects"].as_array_mut().into_iter().flatten() {
            let Some(row) = object["id"].as_i64().and_then(|id| rows.get(&id)) else {
                continue;
            };
            if object["kind"] == "position"
                && object["strategy"]["entry_key"] == row["entry_key"]
                && object["symbol_id"] == row["symbol_id"]
                && object["side"] == row["side"]
                && object["volume"] == row["volume"]
                && object["entry"] == row["entry"]
                && object["take_profit"] == row["broker_tp"]
                && object["stop_loss"].as_f64().is_some_and(|s| s > 0.)
            {
                // The owner API and rendered cards share one expiring view.
                // Keep internal join keys out of the dashboard payload.
                let key = if row["stage"] == "tp2" {
                    "adaptive_tp2"
                } else {
                    "adaptive_tp1"
                };
                object[key] = if row["state"] == "reviewed" && review_until(row).is_some() {
                    serde_json::json!({"state":"reviewed","level":row["level"],"trend":row["trend"],
                        "lots":row["lots"],"full":row["full"],"until":row["until"]})
                } else if row["state"] == "reviewed" {
                    serde_json::json!({"state":"pending"})
                } else {
                    serde_json::json!({"state": row["state"]})
                };
            }
        }
    }
}

/// Owner-only. A matching id is insufficient after a partial fill, broker
/// amendment or restart. Do not publish stale intent prices as active targets.
pub(crate) fn attach_protection(
    report: &mut Value,
    s1: &crate::trading::LivenessMap,
    s3: &crate::trading::LivenessMap,
) {
    attach_tp1(report, s1);
    let now = chrono::Utc::now();
    for account in report["accounts"].as_array_mut().into_iter().flatten() {
        let Some(id) = account["account_id"]
            .as_i64()
            .filter(|_| current_book(account))
        else {
            continue;
        };
        for o in account["objects"].as_array_mut().into_iter().flatten() {
            if o["kind"] != "position" {
                continue;
            }
            let Some(pid) = o["id"].as_i64() else {
                continue;
            };
            let Some(key) = o["strategy"]["entry_key"].as_str() else {
                continue;
            };
            let live = if key.starts_with("s1:") {
                s1
            } else if key.starts_with("s3:") {
                s3
            } else {
                continue;
            };
            let guard = live.lock().unwrap();
            let Some(r) = guard.get(&id).and_then(|l| l.protection.get(&pid)) else {
                continue;
            };
            let Some(at) = r["observed_at"]
                .as_str()
                .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
            else {
                continue;
            };
            if !(0..60_000).contains(&now.signed_duration_since(at).num_milliseconds())
                || r["open_entry_key"] != key
                || r["broker_tp"] != o["take_profit"]
                || ["symbol_id", "side", "entry", "volume", "stop_loss"]
                    .iter()
                    .any(|k| r[*k] != o[*k])
            {
                continue;
            }
            o["protection"] = serde_json::json!({"observed_at":at,"target_status":r["target_status"],"stop_loss":r["stop_loss"],
                "broker_tp":r["broker_tp"],"expected_broker_tp":r["expected_broker_tp"],
                "tp1":r["tp1"],"tp2":r["tp2"],"remaining_volume":r["volume"],"alerts":r["alerts"],
                "tp1_attempted":r["tp1_attempted"],"recovery_hold":r["recovery_hold"],"close_receipt":r["close_receipt"],
                "repair":r["repair"],"adaptive_comparison":r["adaptive_comparison"]});
            if r["target_status"].as_str().is_some_and(|s| {
                s.ends_with("_armed") && (s.starts_with("live_") || s.starts_with("demo_"))
            }) {
                // Expiring reviewed levels belong only to the adaptive panel.
                o["protection"]["tp1"] = Value::Null;
                o["protection"]["tp2"] = Value::Null;
            }
        }
    }
}

fn protection_html(object: &Value) -> String {
    let r = &object["protection"];
    let mut html = tp1_html(object);
    if object["kind"] != "position" {
        return html;
    }
    if r.is_null() {
        if object["strategy"]["entry_key"].is_string() {
            html.push_str("<small>Protection review unverified</small>")
        }
        return html;
    }
    if let Some(fields) = r["alerts"].as_array().filter(|a| !a.is_empty()) {
        let fields = fields.iter().map(text).collect::<Vec<_>>().join(" / ");
        html.push_str(&format!(
            r#"<div role="alert"><strong>Review {fields} in cTrader</strong></div>"#
        ));
    }
    html.push_str(&format!(
        "<div>Protection check · {}<br><small>{}</small></div>",
        text(&r["target_status"]),
        text(&r["observed_at"])
    ));
    for (name, label) in [
        ("tp1", "Planned TP1"),
        ("tp2", "Planned TP2"),
        ("repair", "Repair"),
        ("recovery_hold", "Hold"),
        ("close_receipt", "Close receipt"),
    ] {
        if !r[name].is_null() {
            html.push_str(&format!("<div>{label} · {}</div>", text(&r[name])))
        }
    }
    if let Some(applied) = r["adaptive_comparison"]["applied"].as_bool() {
        let mode = if applied {
            "Applied at entry"
        } else {
            "Comparison only"
        };
        html.push_str(&format!(
            "<small>Adaptive split · {mode} · {} / {}</small>",
            text(&r["adaptive_comparison"]["tp1"]),
            text(&r["adaptive_comparison"]["tp2"])
        ));
    }
    if r["tp1_attempted"] == true {
        html.push_str("<small>TP1 attempted · check fill receipt</small>")
    }
    html
}

fn review_until(plan: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(plan["until"].as_str()?)
        .ok()
        .filter(|at| *at > chrono::Utc::now())
}

fn tp1_html(object: &Value) -> String {
    let (stage, plan) = if let Some(plan) = object.get("adaptive_tp2") {
        ("TP2", plan)
    } else {
        ("TP1", &object["adaptive_tp1"])
    };
    let label = match plan["state"].as_str() {
        Some("native_unverified") => "Broker TP unverified · check protection",
        Some("cancelled") => "Close cancelled · awaiting broker reconciliation",
        Some("rejected") => "Close rejected · review required",
        Some("unsent") => "Close refused before send",
        Some("uncertain") => "Close unconfirmed · reconciling",
        Some("partial") => "Close partially filled · check remaining volume",
        Some("filled") => "Requested close quantity filled",
        Some("recorded") => "Close recorded · check execution history",
        Some("checking") => "Checking close",
        Some("pending") => "Waiting for review",
        Some("held") => "Review held",
        Some("reviewed") => {
            if let Some(until) = review_until(plan) {
                let exit = if object["side"] == "buy" {
                    "Bid ≥"
                } else {
                    "Ask ≤"
                };
                let close = if plan["full"] == true {
                    "Full close"
                } else {
                    "Partial close"
                };
                return format!(
                    r#"<div class="tp1-panel" data-tp1-until="{}" data-target-stage="{stage}"><b>Jiaoyi {stage} · {}</b><strong>{exit} {}</strong><span>{close} · {} lots</span><small>Software exit · review ends {} SGT</small></div>"#,
                    text(&plan["until"]),
                    text(&plan["trend"]),
                    text(&plan["level"]),
                    text(&plan["lots"]),
                    until
                        .with_timezone(&chrono_tz::Asia::Singapore)
                        .format("%H:%M")
                );
            }
            "Waiting for fresh review"
        }
        _ => return String::new(),
    };
    format!(r#"<div class="tp1-panel"><b>Jiaoyi {stage}</b><span>{label}</span></div>"#)
}

/// All positions remain visible in the initial owner snapshot, independently
/// of eligibility for subsequent live repaint. Public callers receive counts only.
pub fn home_card(report: &Value, health: &Value, owner: bool) -> String {
    let mut out = String::from(
        r#"<details class="dashboard-card open-trades-card" id="open-trades" open><summary><h2>Open trades — all accounts</h2></summary><div class="card-body"><p class="note">Whole-account broker inventory: S1, S3 and manual/external positions. Pending orders are separate. Account counts below are snapshot counts.</p>"#,
    );
    if owner {
        out.push_str(r##"<p id="live-update-status" role="status">Snapshot loaded; checking live-update eligibility.</p><p class="note">Open trades remain visible when markets are closed or their schedules are unknown. Live rows refresh only while this page is visible and focused and their market is verified open. <a href="/?owner=1#open-trades">Recheck all snapshots</a> · <a href="/owner/assessments">Detailed setup checks</a>. External/unattributed positions are observed, not adopted or managed by Jiaoyi.</p>"##);
    } else {
        out.push_str(r##"<p><a class="owner-sign-in" href="/?owner=1#open-trades">Sign in to view all open trades</a></p><p class="note">Use your existing owner login (username: owner). Trade details require sign-in; the counts below do not mean there are no trades.</p>"##);
    }
    let accounts = report["accounts"].as_array();
    if accounts.is_none_or(|a| a.is_empty()) {
        out.push_str("<p>Broker inventory unavailable. No zero-position claim is made.</p>");
    }
    let environment = |account: &Value| {
        health["trading"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(health["strategy3"].as_array().into_iter().flatten())
            .find(|a| a["account_id"] == account["account_id"])
            .map(|a| text(&a["environment"]))
            .unwrap_or_else(|| "unknown environment".into())
    };
    let mut ordered: Vec<&Value> = accounts.into_iter().flatten().collect();
    ordered.sort_by_key(|a| {
        (
            a["position_count"].as_u64().unwrap_or(0) == 0,
            environment(a) != "live",
            a["account_id"].as_i64(),
        )
    });
    for account in ordered {
        let complete = current_book(account);
        let environment = environment(account);
        out.push_str(&format!(r#"<article class="account-card position-account"><h3>Account {} <span class="pill">{environment}</span></h3><p class="note" id="book-{}">{} · {} open positions · Book {} · Assessed {}</p>"#,
            text(&account["account_id"]), text(&account["account_id"]), if complete { "Verified snapshot" } else { "Last observed / source unverified" },
            text(&account["position_count"]), text(&account["book_at"]), text(&account["assessed_at"])));
        if owner {
            let objects: Vec<&Value> = account["objects"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|o| o["kind"] == "position")
                .collect();
            out.push_str(&format!(
                r#"<div class="position-grid" data-position-layout="cards" id="positions-{}">"#,
                text(&account["account_id"])
            ));
            if objects.is_empty() {
                let message = if complete
                    && account["position_count"] == 0
                    && account["objects"].is_array()
                {
                    "No open positions in this verified broker snapshot."
                } else {
                    "Position details unavailable; recheck the broker snapshot."
                };
                out.push_str(&format!("<p data-empty-position>{message}</p>"));
            }
            for object in objects {
                out.push_str(&position_card(account, object));
            }
            out.push_str("</div>");
        }
        out.push_str("</article>");
    }
    out.push_str("</div></details>");
    out
}

fn position_card(account: &Value, object: &Value) -> String {
    let ownership = object["strategy"]["strategy"]
        .as_str()
        .map(crate::status_page::esc)
        .unwrap_or_else(|| "External / unattributed — observed only".into());
    let price = match object["side"].as_str() {
        Some("buy") => &object["bid"],
        Some("sell") => &object["ask"],
        _ => &Value::Null,
    };
    let count = object["checks"].as_array().map_or(0, Vec::len);
    format!(
        r#"<article class="live-trade-card" data-position-key="{}:{}" data-live-eligible="{}" data-market-open-until="{}" data-valid-until="{}" data-bid="{}" data-ask="{}" data-quote-at="{}" data-side="{}" data-assessed-at="{}"><header><h3>{}</h3><span class="pill">Account {}</span></header><p class="note">{} · {} units · {} lots<br>{ownership}</p><div class="position-price"><strong data-current-price>{}</strong><span class="pill" data-update-status>Snapshot</span></div><p data-price-direction data-direction="unknown">Awaiting comparable quote</p><p class="note">Exit-side quote: bid for buys, ask for sells. Arrows compare the previous displayed quote, not profit/loss.</p><dl class="position-levels"><div><dt>Entry</dt><dd>{}</dd></div><div><dt>Stop-loss</dt><dd>{}</dd></div><div><dt>Broker TP</dt><dd>{}</dd></div><div><dt>Bid / ask</dt><dd>{} / {}</dd></div></dl>{}<p class="note">Quote {}<br>Book {}<br>Assessed {}</p><details class="position-checks"><summary>{count} setup checks</summary>{}</details></article>"#,
        text(&account["account_id"]),
        text(&object["id"]),
        object["live_update"]["eligible"] == true,
        text(&object["live_update"]["market_open_until"]),
        text(&object["live_update"]["valid_until"]),
        text(&object["bid"]),
        text(&object["ask"]),
        text(&object["quote_at"]),
        text(&object["side"]),
        text(&account["assessed_at"]),
        text(&object["symbol"]),
        text(&account["account_id"]),
        text(&object["side"]),
        text(&object["units"]),
        text(&object["lots"]),
        text(price),
        text(&object["entry"]),
        text(&object["stop_loss"]),
        text(&object["take_profit"]),
        text(&object["bid"]),
        text(&object["ask"]),
        protection_html(object),
        text(&object["quote_at"]),
        text(&account["book_at"]),
        text(&account["assessed_at"]),
        checks(&object["checks"])
    )
}

fn position_row(account: &Value, object: &Value) -> String {
    let units = object["volume"]
        .as_f64()
        .map(|raw| format!("{:.2}", raw / 100.0))
        .unwrap_or_else(|| "unknown".into());
    let attributes = if object["kind"] == "position" {
        format!(
            " data-position-key=\"{}:{}\" data-live-eligible=\"{}\" data-market-open-until=\"{}\"",
            text(&account["account_id"]),
            text(&object["id"]),
            object["live_update"]["eligible"].as_bool().unwrap_or(false),
            text(&object["live_update"]["market_open_until"])
        )
    } else {
        String::new()
    };
    let ownership = object["strategy"]["strategy"]
        .as_str()
        .map(crate::status_page::esc)
        .unwrap_or_else(|| "External / unattributed — observed only".into());
    let count = object["checks"].as_array().map_or(0, Vec::len);
    format!(
        "<tr{attributes}><td>{}<br><small>{} · {}<br>{ownership}<br>As of {} · <span data-update-status>Snapshot</span></small></td><td>{}<br>{} units<br><small>{} lots</small></td><td>{}<br><small>Bid / ask: {} / {}<br>Quote: {}</small></td><td>SL: {}<br>Broker TP: {}{}</td><td><details class=position-checks><summary>{count} checks</summary>{}</details></td></tr>",
        text(&object["symbol"]), text(&object["kind"]), text(&object["id"]), text(&account["assessed_at"]),
        text(&object["side"]), units, text(&object["lots"]), text(&object["entry"]), text(&object["bid"]), text(&object["ask"]), text(&object["quote_at"]), text(&object["stop_loss"]),
        text(&object["take_profit"]), protection_html(object), checks(&object["checks"]))
}

/// Cheap authenticated browser projection: no pending-entry payloads, account
/// totals, history, database access or broker requests on the refresh path.
pub fn live_positions(report: &Value) -> Value {
    let now = chrono::Utc::now();
    let accounts: Vec<Value> = report["accounts"].as_array().into_iter().flatten().map(|account| {
        let positions: Vec<&Value> = account["objects"].as_array().into_iter().flatten()
            .filter(|o| o["kind"] == "position").collect();
        let complete = current_book(account) && account["objects"].is_array()
            && account["position_count"].as_u64() == Some(positions.len() as u64);
        let ids: Vec<Value> = positions.iter().map(|o| o["id"].clone()).collect();
        let updates: Vec<Value> = positions.into_iter().map(|object| {
            let mut eligibility = object["live_update"].clone();
            let valid = complete && eligibility["eligible"] == true
                && eligibility["valid_until"].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|until| until > now);
            if !valid && eligibility.is_object() { eligibility["eligible"] = Value::Bool(false); }
            let mut row = serde_json::json!({"id":object["id"],"live_update":eligibility});
            if valid {
                row["html"] = Value::String(position_row(account, object));
                row["card_html"] = Value::String(position_card(account, object));
                for key in ["adaptive_tp1", "adaptive_tp2", "protection"] {
                    if let Some(plan) = object.get(key) {
                        row[key] = plan.clone();
                    }
                }
            }
            row
        }).collect();
        serde_json::json!({"account_id":account["account_id"], "assessed_at":account["assessed_at"],"book_at":account["book_at"],
            "evidence_complete":complete, "position_ids":ids, "positions":updates})
    }).collect();
    serde_json::json!({"accounts":accounts})
}

pub fn page(report: &Value) -> String {
    let generated = chrono::Utc::now()
        .with_timezone(&chrono_tz::Asia::Singapore)
        .format("%d-%m-%Y %H:%M:%S SGT")
        .to_string();
    let mut sections = String::new();
    for account in report["accounts"].as_array().into_iter().flatten() {
        let mut rows = String::new();
        for object in account["objects"].as_array().into_iter().flatten() {
            rows.push_str(&position_row(account, object));
        }
        if account["position_count"] == 0 || rows.is_empty() {
            rows.push_str("<tr data-empty-position><td colspan=5>No open positions shown in this snapshot. Checking while active.</td></tr>");
        }
        sections.push_str(&format!(
            "<section><h2>Account {}</h2><p>Summary snapshot: {} · Broker book: {} · Evidence complete: {} · Revision: {}</p><p>Positions: {} · Pending entries: {} · Protective orders: {} · Breaches: {} · Blocked new-entry checks: {} · Unknown checks: {}</p><div class=checks>{}</div><div class=checks>{}</div><div class=scroll><table><thead><tr><th>Instrument / object</th><th>Side / quantity</th><th>Entry / trigger</th><th>SL / TP</th><th>Checks and reasons</th></tr></thead><tbody id=\"positions-{}\">{}</tbody></table></div></section>",
            text(&account["account_id"]), text(&account["assessed_at"]), text(&account["book_at"]),
            text(&account["evidence_complete"]), text(&account["revision"]), text(&account["position_count"]),
            text(&account["pending_entry_count"]), text(&account["protective_order_count"]),
            text(&account["breach_count"]), text(&account["blocked_entry_check_count"]), text(&account["unknown_count"]),
            checks(&account["account_checks"]), incidents(&account["incidents"]), text(&account["account_id"]), rows));
    }
    format!(
        "<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content=\"width=device-width, initial-scale=1\"><title>Jiaoyi — trade assessments</title><style>body{{font:15px system-ui,sans-serif;max-width:1400px;margin:2rem auto;padding:0 1rem;color:#17252f;background:#f7fafb}}section{{background:white;border:1px solid #ccd7dc;border-radius:8px;padding:1rem;margin:1rem 0}}table{{width:100%;border-collapse:collapse}}th,td{{text-align:left;padding:.65rem;border-bottom:1px solid #dde5e8;vertical-align:top}}small{{color:#53636d}}.scroll{{overflow:auto}}.checks{{padding:.5rem 0}}a{{color:#075985}}</style><h1>All-trades assessment</h1><p>№SETUP-ASSESSMENT · {generated} · plan №18,092</p><h2>§1 — Goal and evidence</h2><p>Goal: risk:reward 1:1.38 and ≥73% net wins over the latest 20 qualified closed positions, separately per strategy/account. <b>Financial progress is not measured by these setup checks.</b></p><p id=live-update-status role=status>Updates paused until this page is visible and focused.</p><p>While active, this page checks open markets every five seconds and looks for new positions every 30 seconds when empty. Pending entries, closed-market rows and account summaries retain their displayed snapshot times. <a href=\"/owner/assessments\">Recheck all snapshots</a> after a market opens or when evidence is unavailable. Background trade assessment and protection continue independently of this page. A passed check does not predict profit; this page cannot place or change orders.</p><noscript><p>JavaScript is disabled; use Recheck for current snapshots.</p></noscript><h2>§2 — Current account assessments</h2>{sections}<p><a href=\"/owner/setup-assessments\">Full assessment data</a> · <a href=\"/operations\">Performance and goal evidence</a></p><script type=module src=\"/owner/assessments.mjs\"></script></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn protection_only_joins_the_exact_current_private_book() {
        let s1 = crate::trading::LivenessMap::default();
        let s3 = crate::trading::LivenessMap::default();
        let now = chrono::Utc::now();
        let o = json!({"id":1,"kind":"position","side":"buy","entry":42.,"volume":500,"symbol_id":9,
             "stop_loss":41.,"take_profit":null,"strategy":{"entry_key":"s3:orb1:7:9:1"}});
        let book = json!({"accounts":[{"account_id":7,"assessed_at":now,"book_at":now,
             "evidence_complete":true,"objects":[o]}]});
        let plan = json!({"position_id":1,"symbol_id":9,"side":"buy","entry":42.,"volume":500,
            "open_entry_key":"s3:orb1:7:9:1","stop_loss":41.,"broker_tp":null,"target_required":true,"tp1":43.,
            "target_status":"broker_target_missing","repair":"<script>"});
        let publish = |at| {
            crate::trading::protection::publish(
                &s3,
                7,
                jiaoyi_core::allowlist::Environment::Demo,
                "S3",
                at,
                std::iter::once(plan.clone()),
            )
        };
        publish(now);
        let mut good = book.clone();
        attach_protection(&mut good, &s1, &s3);
        let row = &good["accounts"][0]["objects"][0];
        assert_eq!(row["protection"]["alerts"], json!(["TP"]));
        assert_eq!(row["protection"]["remaining_volume"], 500);
        assert!(protection_html(row).contains("Review TP in cTrader"));
        assert!(!protection_html(row).contains("<script>"));
        assert!(!serde_json::to_string(&s3.lock().unwrap()[&7])
            .unwrap()
            .contains("broker_target_missing"));
        for key in [
            "entry",
            "volume",
            "symbol_id",
            "stop_loss",
            "take_profit",
            "strategy",
            "side",
        ] {
            let mut bad = book.clone();
            bad["accounts"][0]["objects"][0][key] = json!(99);
            attach_protection(&mut bad, &s1, &s3);
            assert!(bad["accounts"][0]["objects"][0]["protection"].is_null());
        }
        publish(now - chrono::Duration::seconds(61));
        let mut stale = book;
        attach_protection(&mut stale, &s1, &s3);
        assert!(stale["accounts"][0]["objects"][0]["protection"].is_null());
    }

    #[test]
    fn owner_tp1_is_scoped_current_and_separate_from_broker_protection() {
        let now = chrono::Utc::now();
        let until = now + chrono::Duration::seconds(60);
        let book = |account| {
            json!({"account_id":account, "assessed_at":now, "book_at":now,
            "evidence_complete":true,"position_count":1, "objects":[
                {"id":11,"kind":"position","symbol_id":9,"symbol":"TEST","side":"sell",
                "entry":42.0,"volume":1,"stop_loss":43.,"take_profit":null,
                "strategy":{"entry_key":"s1:test","strategy":"s1"},
                "live_update":{"eligible":true,"valid_until":until,"market_open_until":until}}
            ]})
        };
        let live = crate::trading::LivenessMap::default();
        let plan = json!({"entry_key":"s1:test","symbol_id":9,"side":"sell","volume":1,
            "entry":42.0,"level":"40.75","trend":"Strong","lots":0.01,"full":true,
            "state":"reviewed","until":until});
        crate::trading::beat(&live, 7, |l| {
            l.adaptive_tp1.insert(11, plan.clone());
        });
        // Show both levels only when the broker's final TP is exactly the
        // one the adaptive partial review is bound to.
        let mut partial = plan.clone();
        partial["full"] = json!(false);
        partial["broker_tp"] = json!(39.);
        crate::trading::beat(&live, 8, |l| {
            l.adaptive_tp1.insert(11, partial);
        });
        for tp in [Some(39.), Some(38.), None] {
            let mut split = json!({"accounts":[book(8)]});
            split["accounts"][0]["objects"][0]["take_profit"] = json!(tp);
            attach_tp1(&mut split, &live);
            let row = &split["accounts"][0]["objects"][0];
            assert_eq!(row.get("adaptive_tp1").is_some(), tp == Some(39.));
            if tp == Some(39.) {
                assert!(tp1_html(row).contains("Partial close"));
            }
        }
        let mut terminal = plan.clone();
        terminal["stage"] = json!("tp2");
        crate::trading::beat(&live, 9, |l| {
            l.adaptive_tp1.insert(11, terminal);
        });
        let mut second = json!({"accounts":[book(9)]});
        attach_tp1(&mut second, &live);
        let updates = live_positions(&second);
        let row = &updates["accounts"][0]["positions"][0];
        assert_eq!(row["adaptive_tp2"]["level"], "40.75");
        assert!(row.get("adaptive_tp1").is_none());
        assert!(row["adaptive_tp2"].get("entry_key").is_none());
        assert!(row["card_html"]
            .as_str()
            .unwrap()
            .contains("Jiaoyi TP2 · Strong"));
        assert!(row["html"]
            .as_str()
            .unwrap()
            .contains("data-target-stage=\"TP2\""));
        assert!(!home_card(&second, &Value::Null, false).contains("40.75"));
        let mut r = json!({"accounts":[book(7),book(8)]});
        attach_tp1(&mut r, &live);
        let html = home_card(&r, &Value::Null, true);
        for expected in [
            "Broker TP",
            "Jiaoyi TP1 · Strong",
            "Ask ≤ 40.75",
            "Full close · 0.01 lots",
            "SGT",
        ] {
            assert!(html.contains(expected), "{expected}");
        }
        assert_eq!(html.matches("40.75").count(), 1);
        assert!(!home_card(&r, &Value::Null, false).contains("40.75"));
        assert!(
            !serde_json::to_string(live.lock().unwrap().get(&7).unwrap())
                .unwrap()
                .contains("40.75")
        );
        let update = live_positions(&r);
        let target = &update["accounts"][0]["positions"][0]["adaptive_tp1"];
        assert_eq!(target["level"], "40.75");
        assert!(target.get("entry_key").is_none());
        assert!(update["accounts"][1]["positions"][0]
            .get("adaptive_tp1")
            .is_none());
        for key in ["card_html", "html"] {
            assert!(update["accounts"][0]["positions"][0][key]
                .as_str()
                .unwrap()
                .contains("40.75"));
            assert!(!update["accounts"][1]["positions"][0][key]
                .as_str()
                .unwrap()
                .contains("40.75"));
        }
        for (key, value) in [
            ("id", json!(12)),
            ("kind", json!("pending_entry")),
            ("symbol_id", json!(10)),
            ("side", json!("buy")),
            ("strategy", Value::Null),
            ("entry", json!(42.1)),
            ("volume", json!(2)),
            ("take_profit", json!(39.)),
            ("stop_loss", Value::Null),
        ] {
            let mut other = json!({"accounts":[book(7)]});
            other["accounts"][0]["objects"][0][key] = value;
            attach_tp1(&mut other, &live);
            assert!(
                other["accounts"][0]["objects"][0]["adaptive_tp1"].is_null(),
                "{key}"
            );
        }
        let mut missing = json!({"accounts":[book(7)]});
        missing["accounts"][0]["evidence_complete"] = json!(false);
        attach_tp1(&mut missing, &live);
        assert!(missing["accounts"][0]["objects"][0]
            .get("adaptive_tp1")
            .is_none());
        crate::trading::beat(&live, 7, |l| {
            l.adaptive_tp1.get_mut(&11).unwrap()["until"] = json!(now);
        });
        let mut expired = json!({"accounts":[book(7)]});
        attach_tp1(&mut expired, &live);
        assert_eq!(
            expired["accounts"][0]["objects"][0]["adaptive_tp1"],
            json!({"state":"pending"})
        );
        let obj = &mut r["accounts"][0]["objects"][0];
        obj["adaptive_tp1"]["until"] = json!(now);
        assert!(!tp1_html(obj).contains("40.75"));
        obj["adaptive_tp1"]["state"] = json!("recorded");
        assert!(tp1_html(obj).contains("Close recorded"));
        for (state, label) in [
            ("cancelled", "Close cancelled"),
            ("uncertain", "unconfirmed"),
            ("partial", "partially filled"),
            ("rejected", "Close rejected"),
            ("filled", "quantity filled"),
        ] {
            obj["adaptive_tp1"]["state"] = json!(state);
            assert!(tp1_html(obj).contains(label));
            assert!(!tp1_html(obj).contains("40.75"));
        }
        assert!(!tp1_html(obj).contains("40.75"));
    }

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", value.parse().unwrap());
        headers
    }

    #[test]
    fn missing_configuration_and_invalid_credentials_never_authorise() {
        assert_eq!(
            OwnerAccess::new(None).authorise(&headers("Bearer secret")),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(
            OwnerAccess::new(Some(" ")).authorise(&HeaderMap::new()),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        let access = OwnerAccess::new(Some("secret"));
        for header in [
            "Bearer wrong",
            "Bearer secret-more",
            "Basic broken",
            "Basic YWRtaW46c2VjcmV0",
        ] {
            assert_eq!(
                access.authorise(&headers(header)),
                Err(StatusCode::UNAUTHORIZED)
            );
        }
        assert_eq!(
            access.authorise(&HeaderMap::new()),
            Err(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(access.authorise(&headers("Bearer secret")), Ok(()));
        assert_eq!(access.authorise(&headers("Basic b3duZXI6c2VjcmV0")), Ok(()));
    }

    #[test]
    fn private_responses_cannot_be_shared_cached_and_errors_do_not_echo_secrets() {
        let response = refusal(StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["vary"], "Authorization");
        assert!(response.headers().contains_key("www-authenticate"));
    }

    #[test]
    fn homepage_keeps_all_positions_visible_but_never_discloses_them_publicly() {
        let now = chrono::Utc::now();
        let report = json!({"accounts":[
            {"account_id":2,"assessed_at":now,"book_at":now,"evidence_complete":true,"position_count":1,
             "objects":[{"kind":"position","id":22,"symbol":"S1-private","side":"buy","strategy":{"strategy":"s1"},"live_update":{"eligible":false,"reason":"market_closed"}}]},
            {"account_id":1,"assessed_at":now,"book_at":now,"evidence_complete":true,"position_count":1,
             "objects":[{"kind":"position","id":11,"symbol":"<script>external-private</script>","side":"sell","live_update":{"eligible":false,"reason":"market_schedule_unknown"}},
                        {"kind":"pending_entry","id":33,"symbol":"pending-private"}]}
        ]});
        let health = json!({"trading":[{"account_id":2,"environment":"demo"},{"account_id":1,"environment":"live"}]});
        let public = home_card(&report, &health, false);
        for secret in [
            "S1-private",
            "external-private",
            "pending-private",
            "data-position-key",
        ] {
            assert!(!public.contains(secret));
        }
        assert!(public.contains("Sign in to view all open trades"));
        let owner = home_card(&report, &health, true);
        assert!(owner.contains("S1-private"));
        assert!(owner.contains("&lt;script&gt;external-private&lt;/script&gt;"));
        assert!(!owner.contains("pending-private"));
        assert!(!owner.contains("<script>external-private"));
        assert_eq!(owner.matches("data-position-key=").count(), 2);
        assert!(
            owner.find("data-position-key=\"1:11\"").unwrap()
                < owner.find("data-position-key=\"2:22\"").unwrap()
        );
        assert!(owner.contains("External / unattributed — observed only"));
    }

    #[test]
    fn homepage_zero_requires_fresh_complete_book_and_explicit_empty_inventory() {
        let now = chrono::Utc::now();
        let mut report = json!({"accounts":[{"account_id":1,"assessed_at":now,"book_at":now,"evidence_complete":true,"position_count":0,"objects":[]}]});
        let zero = "No open positions in this verified broker snapshot.";
        assert!(home_card(&report, &json!({}), true).contains(zero));
        report["accounts"][0]["evidence_complete"] = json!(false);
        assert!(!home_card(&report, &json!({}), true).contains(zero));
        report["accounts"][0]["evidence_complete"] = json!(true);
        report["accounts"][0]["book_at"] = json!(now - chrono::Duration::seconds(121));
        assert!(!home_card(&report, &json!({}), true).contains(zero));
        report["accounts"][0]["book_at"] = json!(now);
        report["accounts"][0]["objects"] = Value::Null;
        assert!(!home_card(&report, &json!({}), true).contains(zero));
    }

    #[test]
    fn live_projection_updates_only_fresh_positions_and_never_refreshes_static_payloads() {
        let now = chrono::Utc::now();
        let until = (now + chrono::Duration::seconds(5)).to_rfc3339();
        let open = json!({"eligible":true,"valid_until":until,"market_open_until":until,"reason":"observed_open"});
        let report = json!({"accounts":[{"account_id":7,"assessed_at":now,"book_at":now,"position_count":2,"evidence_complete":true,
            "private_account_totals":"not in row refresh", "objects":[
            {"kind":"position","id":1,"symbol":"<img src=x onerror=alert(1)>","live_update":open},
            {"kind":"position","id":2,"symbol":"closed","live_update":{"eligible":false,"reason":"market_closed"}},
            {"kind":"pending_entry","id":3,"symbol":"pending","live_update":open}]}]});
        let result = live_positions(&report);
        let a = &result["accounts"][0];
        assert_eq!(a["position_ids"], json!([1, 2]));
        assert_eq!(a["positions"].as_array().unwrap().len(), 2);
        assert!(a["positions"][0]["html"]
            .as_str()
            .unwrap()
            .contains("&lt;img"));
        assert!(a["positions"][1].get("html").is_none());
        assert!(!result.to_string().contains("not in row refresh"));
        assert!(!result.to_string().contains("pending"));
        let mut stale = report;
        stale["accounts"][0]["assessed_at"] = json!(now - chrono::Duration::seconds(16));
        let result = live_positions(&stale);
        assert_eq!(result["accounts"][0]["evidence_complete"], false);
        assert!(result["accounts"][0]["positions"][0].get("html").is_none());
    }

    #[test]
    fn owner_html_escapes_external_values_and_does_not_hide_unknowns() {
        let report = json!({"accounts":[{"account_id":7,"objects":[{"symbol":"<script>bad</script>","kind":"position","id":3,"volume":11,"checks":[{"name":"direction","state":"unknown","reason":"manual <unassigned>"}]}]}]});
        let html = page(&report);
        assert!(!html.contains("<script>bad</script>"));
        assert!(html.contains("&lt;script&gt;bad&lt;/script&gt;"));
        assert!(html.contains("direction: unknown"));
        assert!(html.contains("0.11 units"));
        assert!(html.contains("Financial progress is not measured"));
        assert!(!html.contains("http-equiv"));
        assert!(html.contains("type=module"));
        assert!(html.contains("Recheck all snapshots"));
    }
}
