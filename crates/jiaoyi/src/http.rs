//! HTTP on $PORT: `/` (the status page), `/health`, `/phase1/report`,
//! `/research/inventory`, `/research/bars`, `/research/jobs`,
//! `/research/trials`, `/trading/costs`, `/trading/orders`, `/trading/executions`
//! and `/operations/reports`. Read-only: no
//! route writes trading state. Owner backtests start bounded in-memory research jobs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::get;
use axum::Extension;
use axum::Router;
use jiaoyi_store::sqlx::{PgPool, Row};
use serde_json::json;

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub loading: Arc<AtomicBool>,
    pub recorders: crate::recorder::StatusMap,
    pub history: crate::history::HistoryStatusMap,
    /// Each account's Strategy 1 loop: its reconcile runs and last quote.
    pub trading_loops: crate::trading::LivenessMap,
    /// Each account's Strategy 3 loop, the same way.
    pub strategy3_loops: crate::trading::LivenessMap,
    /// The account allowlist (`JIAOYI_ALLOWED_ACCOUNTS`) as permitted at start-up.
    pub allowed_accounts: Arc<std::collections::BTreeSet<i64>>,
}

pub fn router(state: AppState) -> Router {
    router_with_owner_access(state, crate::owner_assessments::OwnerAccess::from_env())
}

fn router_with_owner_access(
    state: AppState,
    access: crate::owner_assessments::OwnerAccess,
) -> Router {
    Router::new()
        .route("/", get(status_page))
        .route("/status-page.js", get(status_page_script))
        .route("/health", get(health))
        .route("/phase1/report", get(report))
        .route("/research/inventory", get(inventory))
        .route("/research/bars", get(bars))
        .route("/research/jobs", get(jobs))
        .route("/research/trials", get(trials))
        .route("/trading/costs", get(trading_costs))
        .route("/trading/orders", get(trading_orders))
        .route("/trading/executions", get(trading_executions))
        .route("/operations/reports", get(operations_reports))
        .route("/operations/stock-preparation", get(stock_preparation))
        .route("/operations/stop-loss-reviews", get(stop_loss_reviews))
        .route("/operations/trailing-receipts", get(trailing_receipts))
        .route("/operations", get(operations_page))
        .route("/operations/setup-assessments", get(setup_assessments))
        .route("/owner/setup-assessments", get(owner_setup_assessments))
        .route("/owner/assessments", get(owner_setup_page))
        .route("/owner/assessments.mjs", get(owner_setup_script))
        .route("/owner/live-positions", get(owner_live_positions))
        .route("/owner/quote-coverage", get(owner_quote_coverage))
        .route(
            "/owner/backtests",
            get(crate::broker_backtest::latest).post(crate::broker_backtest::submit),
        )
        .route(
            "/owner/market-data",
            get(crate::broker_backtest::latest).post(crate::broker_backtest::collect),
        )
        .layer(Extension(crate::broker_backtest::Jobs::default()))
        .layer(Extension(access.clone()))
        .layer(axum::middleware::from_fn_with_state(
            access,
            crate::http_access::guard,
        ))
        .with_state(state)
}

async fn setup_assessments(State(s): State<AppState>) -> Response {
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    Json(crate::setup_assessment::report(&accounts, false)).into_response()
}

async fn owner_setup_assessments(
    State(s): State<AppState>,
    Extension(access): Extension<crate::owner_assessments::OwnerAccess>,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = access.authorise(&headers) {
        return crate::owner_assessments::refusal(status);
    }
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    let mut report = crate::setup_assessment::report(&accounts, true);
    crate::owner_assessments::attach_protection(&mut report, &s.trading_loops, &s.strategy3_loops);
    crate::owner_assessments::private_response(Json(report).into_response())
}

async fn owner_setup_page(
    State(s): State<AppState>,
    Extension(access): Extension<crate::owner_assessments::OwnerAccess>,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = access.authorise(&headers) {
        return crate::owner_assessments::refusal(status);
    }
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    let mut report = crate::setup_assessment::report(&accounts, true);
    crate::owner_assessments::attach_protection(&mut report, &s.trading_loops, &s.strategy3_loops);
    crate::owner_assessments::private_response(
        Html(crate::owner_assessments::page(&report)).into_response(),
    )
}

async fn owner_setup_script(
    Extension(access): Extension<crate::owner_assessments::OwnerAccess>,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = access.authorise(&headers) {
        return crate::owner_assessments::refusal(status);
    }
    crate::owner_assessments::private_response(
        (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/javascript; charset=utf-8",
            )],
            crate::owner_assessments::SCRIPT,
        )
            .into_response(),
    )
}

async fn owner_live_positions(
    State(s): State<AppState>,
    Extension(access): Extension<crate::owner_assessments::OwnerAccess>,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = access.authorise(&headers) {
        return crate::owner_assessments::refusal(status);
    }
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    let mut report = crate::setup_assessment::report(&accounts, true);
    crate::owner_assessments::attach_protection(&mut report, &s.trading_loops, &s.strategy3_loops);
    crate::owner_assessments::private_response(
        Json(crate::owner_assessments::live_positions(&report)).into_response(),
    )
}

async fn owner_quote_coverage(
    State(s): State<AppState>,
    Extension(access): Extension<crate::owner_assessments::OwnerAccess>,
    headers: HeaderMap,
    Query(query): Query<crate::quote_coverage::Query>,
) -> Response {
    if let Err(status) = access.authorise(&headers) {
        return crate::owner_assessments::refusal(status);
    }
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    if let Err(reason) = query.validate(&accounts) {
        return crate::owner_assessments::private_response(
            (StatusCode::BAD_REQUEST, Json(json!({"reason": reason}))).into_response(),
        );
    }
    let response = match crate::quote_coverage::report(&s.pool, &accounts, &query).await {
        Ok(report) => Json(report).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"unavailable","reason":"bounded quote coverage read did not complete"})),
        ).into_response(),
    };
    crate::owner_assessments::private_response(response)
}

fn unavailable(e: impl std::fmt::Display) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "status": "error", "error": e.to_string() })),
    )
        .into_response()
}

async fn health(State(s): State<AppState>) -> Response {
    let started = Instant::now();
    let recorders = s.recorders.lock().unwrap().clone();
    let history = s.history.lock().unwrap().clone();
    let loops = s.trading_loops.lock().unwrap().clone();
    let s3_loops = s.strategy3_loops.lock().unwrap().clone();
    match crate::report::health(
        &s.pool,
        s.loading.load(Ordering::Relaxed),
        recorders,
        loops,
        s3_loops,
    )
    .await
    {
        Ok(mut v) => {
            let base_at = Instant::now();
            v["history_sync"] = serde_json::to_value(history).unwrap_or_default();
            let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
            v["setup_assessment"] = crate::setup_assessment::report(&accounts, false);
            v["supervision"] = match crate::supervisor::reports(&s.pool, &accounts).await {
                Ok(mut report) => {
                    report.as_object_mut().unwrap().remove("recent_events");
                    report["reports_url"] = json!("/operations/reports");
                    report
                }
                Err(_) => json!({"state": "unavailable", "reports_url": "/operations/reports"}),
            };
            let supervision_at = Instant::now();
            crate::fast_monitor::attach(&mut v, &s.trading_loops, &s.strategy3_loops);
            let attached_at = Instant::now();
            // Both diagnostics require exactly the same fresh owned-close
            // rows. Share this request's read, rather than querying twice.
            let rows = crate::strategy3::recent_closed_signals(&s.pool, &accounts).await;
            let signals_at = Instant::now();
            let (recovery, episodes) = match rows {
                Ok(rows) => (
                    crate::stop_loss_review::recovery_from_rows(&rows),
                    crate::strategy3::episodes_from_rows(&rows),
                ),
                Err(_) => (
                    json!({"available":false,"reason":"unreadable"}),
                    json!({"available":false}),
                ),
            };
            v["recovery"] = recovery;
            v["episodes"] = episodes;
            let projected_at = Instant::now();
            let ms = |later: Instant, earlier: Instant| {
                later.duration_since(earlier).as_secs_f64() * 1000.0
            };
            let timing = format!("base_health;dur={:.3},supervision;dur={:.3},fast_attach;dur={:.3},recent_signals;dur={:.3},projection;dur={:.3}", ms(base_at, started), ms(supervision_at, base_at), ms(attached_at, supervision_at), ms(signals_at, attached_at), ms(projected_at, signals_at));
            let mut response = Json(v).into_response();
            if let Ok(value) = timing.parse() {
                response.headers_mut().insert("server-timing", value);
            }
            response
        }
        Err(e) => unavailable(e),
    }
}

async fn operations_reports(State(s): State<AppState>) -> Response {
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    match crate::supervisor::reports(&s.pool, &accounts).await {
        Ok(reports) => Json(reports).into_response(),
        Err(e) => unavailable(e),
    }
}

async fn stop_loss_reviews(State(s): State<AppState>) -> Response {
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    match crate::stop_loss_review::evidence(&s.pool, &accounts).await {
        Ok(evidence) => Json(evidence).into_response(),
        // Public failures must not expose database statements or stored facts.
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"unavailable"})),
        )
            .into_response(),
    }
}

async fn trailing_receipts(State(s): State<AppState>) -> Response {
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    match crate::trail_receipts::report(&s.pool, &accounts).await {
        Ok(report) => Json(report).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"unavailable"})),
        )
            .into_response(),
    }
}

async fn stock_preparation(State(s): State<AppState>) -> Response {
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    match crate::stock_preparation::report(&s.pool, &accounts, chrono::Utc::now()).await {
        Ok(report) => Json(report).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"unavailable"})),
        )
            .into_response(),
    }
}

async fn operations_page(State(s): State<AppState>) -> Response {
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    match crate::supervisor::reports(&s.pool, &accounts).await {
        Ok(reports) => Html(crate::operations::page(&reports)).into_response(),
        Err(e) => unavailable(e),
    }
}

/// `/`: the read-only status page, drawn from the same values as `/health`,
/// `/research/jobs` and `/research/trials`.
#[derive(Default, serde::Deserialize)]
struct DashboardQuery {
    owner: Option<u8>,
}

async fn status_page_script() -> Response {
    crate::owner_assessments::private_response(
        (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/javascript; charset=utf-8",
            )],
            crate::status_page::SCRIPT,
        )
            .into_response(),
    )
}

async fn status_page(
    State(s): State<AppState>,
    Extension(access): Extension<crate::owner_assessments::OwnerAccess>,
    Query(query): Query<DashboardQuery>,
    headers: HeaderMap,
) -> Response {
    // An explicit sign-in challenges at /, so the browser can retain the
    // existing owner Basic credentials for future visits to the homepage.
    let owner = query.owner == Some(1) || headers.contains_key(axum::http::header::AUTHORIZATION);
    if owner {
        if let Err(status) = access.authorise(&headers) {
            return crate::owner_assessments::refusal(status);
        }
    }
    let accounts: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    let mut positions = crate::setup_assessment::report(&accounts, owner);
    if owner {
        crate::owner_assessments::attach_protection(
            &mut positions,
            &s.trading_loops,
            &s.strategy3_loops,
        );
    }
    let recorders = s.recorders.lock().unwrap().clone();
    let loops = s.trading_loops.lock().unwrap().clone();
    let s3_loops = s.strategy3_loops.lock().unwrap().clone();
    let values = async {
        let health = crate::report::health(
            &s.pool,
            s.loading.load(Ordering::Relaxed),
            recorders,
            loops,
            s3_loops,
        )
        .await?;
        let jobs = crate::edge::routes::jobs(&s.pool).await?;
        let trials = crate::edge::routes::trials(&s.pool).await?;
        Ok::<_, jiaoyi_store::StoreError>((health, jobs, trials))
    };
    match values.await {
        Ok((health, jobs, trials)) => {
            crate::owner_assessments::private_response(Html(crate::status_page::page_with_positions(
                &health, &jobs, &trials, chrono::Utc::now(), &positions, owner,
            )).into_response())
        }
        Err(e) => crate::owner_assessments::private_response((
            StatusCode::SERVICE_UNAVAILABLE,
            Html(format!(
                "<!doctype html><meta charset=\"utf-8\"><title>jiaoyi status</title><p>The status is unavailable: {}</p><p><a href=\"/health\">/health</a></p>",
                crate::status_page::esc(&e.to_string())
            )),
        ).into_response()),
    }
}

async fn inventory(State(s): State<AppState>) -> Response {
    match crate::research::build(&s.pool).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => unavailable(e),
    }
}

async fn report(State(s): State<AppState>) -> Response {
    match crate::report::build(&s.pool).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => unavailable(e),
    }
}

async fn bars(State(s): State<AppState>, Query(q): Query<crate::research::BarsQuery>) -> Response {
    use crate::research::BarsRefusal;
    match crate::research::bars(&s.pool, &s.allowed_accounts, &q).await {
        Ok(v) => Json(v).into_response(),
        Err(BarsRefusal::Store(e)) => unavailable(e),
        Err(e) => {
            let status = match e {
                BarsRefusal::BadRequest(_) => StatusCode::BAD_REQUEST,
                BarsRefusal::Forbidden(_) => StatusCode::FORBIDDEN,
                _ => StatusCode::NOT_FOUND,
            };
            (
                status,
                Json(json!({ "status": "refused", "reason": e.to_string() })),
            )
                .into_response()
        }
    }
}

async fn jobs(State(s): State<AppState>) -> Response {
    match crate::edge::routes::jobs(&s.pool).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => unavailable(e),
    }
}

/// `/trading/costs`: each strategy's actual costs and order-to-fill times
/// from its own fills. Prices and milliseconds only, no money.
async fn trading_costs(State(s): State<AppState>) -> Response {
    match jiaoyi_store::trading::costs(&s.pool).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => unavailable(e),
    }
}

// Claude · № 17,103 25-Oct (ordered: owner approved the instrument plan, "show your instrument design")
/// `/trading/orders` query parameters, as given.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct OrdersParams {
    pub account: Option<String>,
    pub strategy: Option<String>,
    pub since: Option<String>,
    pub limit: Option<String>,
}

/// The order list's default and largest page.
pub const ORDERS_DEFAULT: i64 = 100;
pub const ORDERS_MAX: i64 = 500;

/// Check `/trading/orders`' parameters: an account id, `s1` or `s3`, an
/// RFC 3339 time and a limit of 1–500. Anything else is refused.
pub fn orders_query(p: &OrdersParams) -> Result<jiaoyi_store::trading::OrdersQuery, String> {
    let account_id = match p.account.as_deref() {
        None | Some("") => None,
        Some(a) => Some(
            a.parse::<i64>()
                .map_err(|_| format!("account must be an account id, not {a:?}"))?,
        ),
    };
    let strategy = match p.strategy.as_deref() {
        None | Some("") => None,
        Some(s @ ("s1" | "s3")) => Some(s.to_string()),
        Some(s) => return Err(format!("strategy must be s1 or s3, not {s:?}")),
    };
    let since = match p.since.as_deref() {
        None | Some("") => None,
        Some(t) => Some(
            chrono::DateTime::parse_from_rfc3339(t)
                .map_err(|_| format!("since must be an RFC 3339 time, not {t:?}"))?
                .with_timezone(&chrono::Utc),
        ),
    };
    let limit = match p.limit.as_deref() {
        None | Some("") => ORDERS_DEFAULT,
        Some(l) => match l.parse::<i64>() {
            Ok(n) if (1..=ORDERS_MAX).contains(&n) => n,
            _ => return Err(format!("limit must be 1 to {ORDERS_MAX}, not {l:?}")),
        },
    };
    Ok(jiaoyi_store::trading::OrdersQuery {
        account_id,
        strategy,
        since,
        limit,
    })
}

/// The body of `/trading/orders`: the orders, newest first, with what each
/// field means. Prices, volumes and milliseconds only, no money.
pub fn orders_body(rows: &[jiaoyi_store::trading::OrderView]) -> serde_json::Value {
    json!({
        "strategies": {
            "s1": crate::trading::STRATEGY,
            "s3": crate::strategy3::STRATEGY,
        },
        "units": {
            "volume": "cents of units, as the broker counts them",
            "prices": "price units of the symbol",
            "outcome": "the last execution message recorded for the order (ORDER_FILLED, ORDER_CANCELLED, RECONCILED_FILL, ...); filled for an exit the broker executed itself",
            "filled_volume": "the order's deals, each once, or the position reconcile adopted, whichever is larger",
            "fill_price": "the deals' volume-weighted price, or the adopted position's",
            "latency_ms": "from the intent's record, just before the frame, to the broker's fill answer",
            "slippage": "the fill against the quote at the decision (the ask for a buy, the bid for a sell), or a broker exit against the level it executed; positive is adverse",
            "entry_cost": "entry only, actual broker deal VWAP versus existing final-guard quote after the writer lock; null means unavailable, never zero. Positive bps are adverse; all components use dispatch_price as denominator and add to decision_to_fill_bps. Quote age is local receipt age. Dispatch-to-fill includes market movement and execution, excludes fees, is not a calibrated round-trip cost; no estimate from adopted position prices",
            "decision": "the newest decision recorded with the order's entry key: its kind, reason, time and the signal's inputs",
        },
        "count": rows.len(),
        "rows": rows,
    })
}

/// `/trading/orders?account=&strategy=s1|s3&since=&limit=`: every order of
/// Strategy 1 and Strategy 3, newest first, with its outcome, fill, position,
/// costs and the decision it was placed under.
async fn trading_orders(State(s): State<AppState>, Query(p): Query<OrdersParams>) -> Response {
    let q = match orders_query(&p) {
        Ok(q) => q,
        Err(reason) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "status": "refused", "reason": reason })),
            )
                .into_response()
        }
    };
    match jiaoyi_store::trading::orders(&s.pool, &q).await {
        Ok(rows) => Json(orders_body(&rows)).into_response(),
        Err(e) => unavailable(e),
    }
}

// Codex · № 17,210 26-Oct (ordered: O-1, read-only money-free execution evidence).
/// Stored events for proven Strategy 3 opens; raw protobufs stay private.
async fn trading_executions(State(s): State<AppState>, Query(p): Query<OrdersParams>) -> Response {
    let q = match orders_query(&p) {
        Ok(q) if q.strategy.as_deref().is_none_or(|v| v == "s3") => q,
        Ok(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"reason": "executions supports strategy s3 only"})),
            )
                .into_response()
        }
        Err(reason) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"reason": reason}))).into_response()
        }
    };
    if q.account_id
        .is_some_and(|id| !s.allowed_accounts.contains(&id))
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"reason": "account is not permitted"})),
        )
            .into_response();
    }
    let allowed: Vec<i64> = s.allowed_accounts.iter().copied().collect();
    let result = sqlx_execution_rows(&s.pool, &allowed, &q).await;
    match result {
        Ok(rows) => Json(json!({"count": rows.len(), "rows": rows})).into_response(),
        Err(e) => unavailable(e),
    }
}

async fn sqlx_execution_rows(
    pool: &PgPool,
    allowed: &[i64],
    q: &jiaoyi_store::trading::OrdersQuery,
) -> Result<Vec<serde_json::Value>, jiaoyi_store::sqlx::Error> {
    let records = jiaoyi_store::sqlx::query(
        "SELECT e.id, e.account_id, e.position_id, e.deal_id, e.payload_type,
                e.client_msg_id, e.received_at, e.raw
         FROM trading_events e
         WHERE e.account_id = ANY($1)
           AND ($2::BIGINT IS NULL OR e.account_id = $2)
           AND ($3::TIMESTAMPTZ IS NULL OR e.received_at >= $3)
           AND EXISTS (SELECT 1 FROM strategy3_fills f
                       WHERE f.account_id = e.account_id AND f.position_id = e.position_id
                         AND f.kind = 'open')
         ORDER BY e.received_at DESC, e.id DESC LIMIT $4",
    )
    .bind(allowed)
    .bind(q.account_id)
    .bind(q.since)
    .bind(q.limit)
    .fetch_all(pool)
    .await?;
    Ok(records.into_iter().map(|r| {
        let account: i64 = r.get("account_id");
        let message = jiaoyi_ctrader::ReceivedExecution {
            received_instant: None,
            received_at: r.get("received_at"), client_msg_id: r.get("client_msg_id"),
            payload_type: r.get::<i32, _>("payload_type") as u32, payload: r.get("raw"),
        };
        let event = jiaoyi_ctrader::trading::decode_execution(account, &message);
        let closing = event.as_ref().map(|_| jiaoyi_ctrader::trading::closing_deal(account, &message).is_some());
        json!({
            "id": r.get::<i64,_>("id"), "account_id": account,
            "position_id": r.get::<Option<i64>,_>("position_id"),
            "deal_id": r.get::<Option<i64>,_>("deal_id"),
            "received_at": message.received_at, "payload_type": message.payload_type,
            "decodable": event.is_some(), "execution_type": event.as_ref().map(|e| &e.kind),
            "label_matches_strategy": event.as_ref().map(|e| e.label.as_deref() == Some(crate::strategy3::LABEL)),
            "label_present": event.as_ref().map(|e| e.label.is_some()),
            "client_msg_id_present": message.client_msg_id.is_some(), "closing_deal_present": closing,
        })
    }).collect())
}

async fn trials(State(s): State<AppState>) -> Response {
    match crate::edge::routes::trials(&s.pool).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => unavailable(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner_test_router(password: Option<&str>) -> Router {
        owner_test_router_with_pool(
            password,
            jiaoyi_store::sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://jiaoyi@127.0.0.1:5432/postgres")
                .unwrap(),
        )
    }

    fn owner_test_router_with_pool(password: Option<&str>, pool: PgPool) -> Router {
        test_router_with_access(crate::owner_assessments::OwnerAccess::new(password), pool)
    }

    fn test_router_with_access(
        access: crate::owner_assessments::OwnerAccess,
        pool: PgPool,
    ) -> Router {
        router_with_owner_access(
            AppState {
                pool,
                loading: Arc::new(AtomicBool::new(false)),
                recorders: Default::default(),
                history: Default::default(),
                trading_loops: Default::default(),
                strategy3_loops: Default::default(),
                allowed_accounts: Arc::new([900_073].into_iter().collect()),
            },
            access,
        )
    }

    #[tokio::test]
    async fn private_profile_real_router_short_circuits_liveness_and_denials_without_database() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let pool = jiaoyi_store::sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://jiaoyi@127.0.0.1:1/unused")
            .unwrap();
        let router = test_router_with_access(
            crate::owner_assessments::OwnerAccess::with_profile(Some("private"), None, None, None),
            pool.clone(),
        );
        for method in ["GET", "HEAD"] {
            let response = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                router.clone().oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/health")
                        .body(Body::empty())
                        .unwrap(),
                ),
            )
            .await
            .expect("minimal probe must not acquire the database pool")
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-jiaoyi-http-profile"], "private");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                body.as_ref(),
                if method == "HEAD" {
                    b"".as_slice()
                } else {
                    b"{\"status\":\"ok\"}".as_slice()
                }
            );
            for path in crate::http_access::AUDIT_ROUTES
                .iter()
                .chain(crate::http_access::RESEARCH_ROUTES)
            {
                if *path == "/health" {
                    continue;
                }
                let response = router
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(*path)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{method} {path}"
                );
            }
        }
        assert_eq!(pool.size(), 0);
        for path in [
            "/",
            "/operations",
            "/status-page.js",
            "/owner/assessments",
            "/owner/assessments.mjs",
        ] {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }

    #[tokio::test]
    async fn private_profile_research_auth_retains_request_and_account_guards() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        const AUDIT: &str = "audit-test-credential-000000000000000000000001";
        const RESEARCH: &str = "research-test-credential-000000000000000000002";
        let pool = jiaoyi_store::sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://jiaoyi@127.0.0.1:1/unused")
            .unwrap();
        let router = test_router_with_access(
            crate::owner_assessments::OwnerAccess::with_profile(
                Some("private"),
                Some("old-owner"),
                Some(AUDIT),
                Some(RESEARCH),
            ),
            pool.clone(),
        );
        for path in crate::http_access::RESEARCH_ROUTES {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(*path)
                        .header("authorization", format!("Bearer {RESEARCH}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .as_ref(),
                b"null"
            );

            // An audit key is refused before JSON decoding or any job creation.
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(*path)
                        .header("authorization", format!("Bearer {AUDIT}"))
                        .header("content-type", "application/json")
                        .body(Body::from("not JSON"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

            let mut body = serde_json::json!({"account":123,"symbol":"BTCUSD","from":"2025-10-06T00:00:00Z","to":"2025-10-07T00:00:00Z"});
            if *path == "/owner/backtests" {
                body["spread"] = serde_json::json!(15.0);
                body["commission_round_trip"] = serde_json::json!(0.0);
                body["slippage_bps_per_side"] = serde_json::json!(24.0);
            }
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(*path)
                        .header("authorization", format!("Bearer {RESEARCH}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        assert_eq!(pool.size(), 0);
    }

    #[jiaoyi_store::sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn homepage_owner_sign_in_keeps_private_scope_and_scripts_under_csp(pool: PgPool) {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        for (path, auth, status, private) in [
            ("/", None, StatusCode::OK, false),
            ("/?owner=1", None, StatusCode::UNAUTHORIZED, false),
            ("/", Some("Bearer wrong"), StatusCode::UNAUTHORIZED, false),
            (
                "/?owner=1",
                Some("Basic b3duZXI6c2VjcmV0"),
                StatusCode::OK,
                true,
            ),
            ("/", Some("Bearer secret"), StatusCode::OK, true),
        ] {
            let mut req = Request::builder().uri(path);
            if let Some(value) = auth {
                req = req.header("authorization", value);
            }
            let response = owner_test_router_with_pool(Some("secret"), pool.clone())
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{path}");
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(response.headers()["vary"], "Authorization");
            assert!(!response.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("script-src 'unsafe-inline'"));
            let body = String::from_utf8(
                response
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .to_vec(),
            )
            .unwrap();
            if status == StatusCode::OK {
                assert!(!body.contains("<script>"));
                assert!(body.contains("src=\"/status-page.js\""));
                assert_eq!(body.contains("src=\"/owner/assessments.mjs\""), private);
                assert_eq!(body.contains("Sign in to view all open trades"), !private);
                assert!(
                    body.find("id=\"open-trades\"").unwrap()
                        < body.find("class=\"dashboard-header\"").unwrap()
                );
            }
        }
        let response = owner_test_router(None)
            .oneshot(
                Request::builder()
                    .uri("/?owner=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let script = owner_test_router(None)
            .oneshot(
                Request::builder()
                    .uri("/status-page.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(script.status(), StatusCode::OK);
        assert_eq!(
            script.headers()["content-type"],
            "text/javascript; charset=utf-8"
        );
        let bytes = script.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), crate::status_page::SCRIPT.as_bytes());
    }

    #[tokio::test]
    async fn private_assessment_routes_require_authentication_and_never_offer_writes() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        for path in [
            "/owner/setup-assessments",
            "/owner/assessments",
            "/owner/assessments.mjs",
            "/owner/live-positions",
        ] {
            for (configured, credential, status) in [
                (None, Some("Bearer secret"), StatusCode::SERVICE_UNAVAILABLE),
                (Some("secret"), None, StatusCode::UNAUTHORIZED),
                (
                    Some("secret"),
                    Some("Bearer wrong"),
                    StatusCode::UNAUTHORIZED,
                ),
                (Some("secret"), Some("Bearer secret"), StatusCode::OK),
                (
                    Some("secret"),
                    Some("Basic b3duZXI6c2VjcmV0"),
                    StatusCode::OK,
                ),
            ] {
                let mut req = Request::builder().uri(path);
                if let Some(credential) = credential {
                    req = req.header("authorization", credential);
                }
                let response = owner_test_router(configured)
                    .oneshot(req.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status(), status);
                assert_eq!(response.headers()["cache-control"], "no-store");
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let body = String::from_utf8(body.to_vec()).unwrap();
                if status != StatusCode::OK {
                    assert!(!body.contains("900073"));
                    assert!(!body.contains("secret"));
                    assert!(!body.contains("objects"));
                }
            }
            let response = owner_test_router(Some("secret"))
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .header("authorization", "Bearer secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        }
    }

    #[tokio::test]
    async fn aggregate_route_cannot_be_switched_to_private_with_a_query_parameter() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let response = owner_test_router(None)
            .oneshot(
                Request::builder()
                    .uri("/operations/setup-assessments?private=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for account in body["accounts"].as_array().unwrap() {
            assert!(account.get("objects").is_none());
            assert!(account.get("account_checks").is_none());
            assert!(account.get("transitions").is_none());
        }
    }

    #[tokio::test]
    async fn owner_coverage_authenticates_before_account_checks_and_bounds_queries() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let base = "/owner/quote-coverage?symbol_id=1&from=2026-11-01T00:00:00Z";
        for (account, end, auth, expected) in [
            (
                900_073,
                "2026-11-01T01:00:00Z",
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (7, "2026-11-01T01:00:00Z", None, StatusCode::UNAUTHORIZED),
            (
                7,
                "2026-11-01T01:00:00Z",
                Some("Bearer secret"),
                StatusCode::BAD_REQUEST,
            ),
            (
                900_073,
                "2026-11-03T00:00:00Z",
                Some("Bearer secret"),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let mut request =
                Request::builder().uri(format!("{base}&account_id={account}&to={end}"));
            if let Some(auth) = auth {
                request = request.header("authorization", auth);
            }
            let response = owner_test_router(Some("secret"))
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
    }

    // Claude · № 17,103 25-Oct (ordered: owner approved the instrument plan, "show your instrument design")
    fn params(account: &str, strategy: &str, since: &str, limit: &str) -> OrdersParams {
        let o = |s: &str| (!s.is_empty()).then(|| s.to_string());
        OrdersParams {
            account: o(account),
            strategy: o(strategy),
            since: o(since),
            limit: o(limit),
        }
    }

    #[test]
    fn the_order_list_takes_an_account_s1_or_s3_a_time_and_a_limit_of_1_to_500() {
        let q = orders_query(&params("", "", "", "")).unwrap();
        assert_eq!(
            (q.account_id, q.strategy, q.since, q.limit),
            (None, None, None, 100)
        );
        let q = orders_query(&params("49236051", "s1", "2026-10-25T00:00:00Z", "500")).unwrap();
        assert_eq!(q.account_id, Some(49236051));
        assert_eq!(q.strategy.as_deref(), Some("s1"));
        assert_eq!(
            q.since.map(|t| t.to_rfc3339()).as_deref(),
            Some("2026-10-25T00:00:00+00:00")
        );
        assert_eq!(q.limit, 500);
        assert_eq!(orders_query(&params("", "s3", "", "1")).unwrap().limit, 1);
        for bad in [
            params("", "", "", "0"),
            params("", "", "", "501"),
            params("", "", "", "-5"),
            params("", "", "", "ten"),
            params("", "s2", "", ""),
            params("", "S1", "", ""),
            params("x", "", "", ""),
            params("", "", "yesterday", ""),
        ] {
            assert!(orders_query(&bad).is_err(), "{bad:?}");
        }
    }
    #[tokio::test]
    async fn collection_auth_scope_and_holdout_are_checked_before_broker_access() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        for (account, auth, expected) in [
            (900073, None, StatusCode::UNAUTHORIZED),
            (123, Some("Bearer secret"), StatusCode::FORBIDDEN),
            (900073, Some("Bearer secret"), StatusCode::BAD_REQUEST),
        ] {
            let body = serde_json::json!({"account":account,"symbol":"BTCUSD",
                "from":"2026-10-23T00:00:00Z","to":"2026-10-23T04:00:00Z"});
            let mut request = Request::builder()
                .method("POST")
                .uri("/owner/market-data")
                .header("content-type", "application/json");
            if let Some(auth) = auth {
                request = request.header("authorization", auth);
            }
            let res = owner_test_router(Some("secret"))
                .oneshot(request.body(Body::from(body.to_string())).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), expected);
            assert_eq!(res.headers()["cache-control"], "no-store");
        }
    }

    #[tokio::test]
    async fn backtest_auth_scope_and_seal_are_checked_before_broker_access() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let body = serde_json::json!({"account":900073,"symbol":"BTCUSD","from":"2025-10-06T00:00:00Z","to":"2025-10-07T00:00:00Z","spread":15.0,"commission_round_trip":0.0,"slippage_bps_per_side":24.0});
        let unauth = owner_test_router(Some("secret"))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/owner/backtests")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        for (field, value, expected) in [
            ("account", serde_json::json!(123), StatusCode::FORBIDDEN),
            (
                "to",
                serde_json::json!("2026-11-05T00:00:00Z"),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let mut bad = body.clone();
            bad[field] = value;
            let res = owner_test_router(Some("secret"))
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/owner/backtests")
                        .header("authorization", "Bearer secret")
                        .header("content-type", "application/json")
                        .body(Body::from(bad.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), expected);
            assert_eq!(res.headers()["cache-control"], "no-store");
        }
    }
}
