//! Read-only margin-buffer admission. Only new entries use this module.
//! Estimates reserve gross exposure without assuming hedge-margin discounts.
use crate::trading::{
    is_external_entry_label, pending_entry_orders, Command, Side, EXTERNAL_MARGIN_BLOCK,
};
use crate::{pb, AccountSession};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
mod fx;
pub use fx::{
    closed_book_quotes, conversion_bounds, conversion_path, existing_book_reserve, foreign_reserve,
    install_closed_book_quote, validate_cached_fx, CachedGuard, ClosedBookQuote, ConversionLeg,
    FxExposure, CLOSED_BOOK_POLICY, MAX_FX_AGE_MS,
};

type Locks = Mutex<HashMap<(String, i64), Arc<AsyncMutex<()>>>>;
static LOCKS: OnceLock<Locks> = OnceLock::new();
pub(crate) fn try_lock(namespace: String, account: i64) -> Result<OwnedMutexGuard<()>, String> {
    let lock = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry((namespace, account))
        .or_default()
        .clone();
    lock.try_lock_owned().map_err(|_| {
        "another account entry is being admitted; no concurrent margin reservation".into()
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Receipt {
    #[serde(skip)]
    pub day_budget_proof: Option<serde_json::Value>,
    pub schema_version: u32,
    pub state: &'static str,
    pub floor_pct: Option<f64>,
    pub projected_level_pct: Option<f64>,
    pub stressed_level_pct: Option<f64>,
    pub warning_pct: Option<f64>,
    pub positions: usize,
    pub pending_entries: usize,
    pub reason: Option<String>,
    /// Fresh foreign-exposure revaluation proof for the final writer.
    pub fx_guard: Option<CachedGuard>,
}
impl Receipt {
    /// Bind the ORB and metals co-holding floor to the same margin evidence
    /// that admitted the order, including the FX check in the socket writer.
    pub(crate) fn metals_coholding_guard(&self) -> Result<CachedGuard, String> {
        let proof = self.fx_guard.as_ref().ok_or("missing S3 margin proof")?;
        let (projected, stressed) = self
            .projected_level_pct
            .zip(self.stressed_level_pct)
            .ok_or("missing S3 margin levels")?;
        if self.state != "passed" || !proof.floor_pct.is_finite() || proof.floor_pct <= 0.0 {
            return Err("invalid S3 margin admission".into());
        }
        let floor = proof.floor_pct.max(250.0);
        check_metals_coholding_levels(projected, stressed, floor)?;
        let mut proof = proof.clone();
        proof.metals_coholding_floor_pct = Some(floor);
        Ok(proof)
    }

    pub fn unavailable(reason: String) -> Self {
        Self {
            schema_version: 1,
            state: "unavailable",
            day_budget_proof: None,
            floor_pct: None,
            projected_level_pct: None,
            stressed_level_pct: None,
            warning_pct: None,
            positions: 0,
            pending_entries: 0,
            reason: Some(reason),
            fx_guard: None,
        }
    }
}

fn check_metals_coholding_levels(projected: f64, stressed: f64, floor: f64) -> Result<(), String> {
    // Margin admission uses projected_margin >= the broker's current used
    // margin and nonnegative stop losses. Passing also covers current margin.
    if projected.is_finite() && stressed.is_finite() && projected >= floor && stressed >= floor {
        Ok(())
    } else {
        Err(format!("S3 admission requires projected and stressed margin >= {floor:.2}% (projected {projected:.2}%, stressed {stressed:.2}%)"))
    }
}
fn money(value: i64, digits: Option<u32>) -> Result<f64, String> {
    let d = digits
        .filter(|d| *d <= 18)
        .ok_or("margin money precision missing/invalid")?;
    Ok(value as f64 / 10f64.powi(d as i32))
}
fn same_book(a: &pb::ProtoOaReconcileRes, b: &pb::ProtoOaReconcileRes) -> bool {
    let positions = |r: &pb::ProtoOaReconcileRes| {
        let mut v = r.position.clone();
        v.sort_by_key(|p| p.position_id);
        v
    };
    let orders = |r: &pb::ProtoOaReconcileRes| {
        let mut v = r.order.clone();
        v.sort_by_key(|o| o.order_id);
        v
    };
    positions(a) == positions(b) && orders(a) == orders(b)
}

fn position_stop(position: &pb::ProtoOaPosition) -> Option<f64> {
    position
        .stop_loss
        .filter(|stop| stop.is_finite() && *stop > 0.0)
}

pub(crate) fn pending_volume(order: &pb::ProtoOaOrder) -> Result<i64, &'static str> {
    let executed = order
        .executed_volume
        .ok_or("pending executed volume unknown")?;
    order
        .trade_data
        .volume
        .checked_sub(executed)
        .filter(|remaining| *remaining >= 0)
        .ok_or("pending remaining volume invalid")
}

fn pending_entry_price(order: &pb::ProtoOaOrder) -> Option<f64> {
    match order.order_type {
        2 | 6 => order.limit_price,
        3 => order.stop_price,
        _ => None,
    }
    .filter(|price| price.is_finite() && *price > 0.0)
}

fn pending_stop(order: &pb::ProtoOaOrder, entry: f64, direction: f64) -> Result<f64, &'static str> {
    let stop = order
        .stop_loss
        .or_else(|| {
            order
                .relative_stop_loss
                .map(|relative| entry - direction * relative as f64 / 100000.0)
        })
        .filter(|stop| stop.is_finite() && *stop > 0.0)
        .ok_or("pending entry has no verified stop")?;
    if direction * (entry - stop) <= 0.0 {
        return Err("pending stop is not on loss side");
    }
    Ok(stop)
}

/// Risk still reserved on a pending S3 opening, in its quote currency. A
/// market order has no trigger price. A broker-confirmed relative stop still
/// fixes its loss distance from the eventual fill, in 1/100000 price units.
pub fn pending_entry_quote_risk(order: &pb::ProtoOaOrder) -> Option<f64> {
    let (_, direction) = margin_side(order.trade_data.trade_side).ok()?;
    let distance = if order.order_type == pb::ProtoOaOrderType::Market as i32 {
        if order.stop_loss.is_some() || order.limit_price.is_some() || order.stop_price.is_some() {
            return None;
        }
        order.relative_stop_loss.filter(|d| *d > 0)? as f64 / 100_000.0
    } else {
        let entry = pending_entry_price(order)?;
        (entry - pending_stop(order, entry, direction).ok()?).abs()
    };
    let risk = distance * (pending_volume(order).ok()? as f64 / 100.0);
    (risk.is_finite() && risk > 0.0).then_some(risk)
}

fn margin_side(side: i32) -> Result<(usize, f64), &'static str> {
    match side {
        1 => Ok((0, 1.0)),
        2 => Ok((1, -1.0)),
        _ => Err("margin trade side invalid"),
    }
}

/// Whether a fresh book still contains potential external exposure without
/// verified stop evidence. Unknown details keep an existing alert from re-arming.
pub fn has_unprotected_external_exposure(book: &pb::ProtoOaReconcileRes) -> bool {
    use pb::ProtoOaOrderStatus::{
        OrderStatusCancelled, OrderStatusExpired, OrderStatusFilled, OrderStatusRejected,
    };
    use pb::ProtoOaPositionStatus::{PositionStatusClosed, PositionStatusCreated};

    book.position.iter().any(|position| {
        is_external_entry_label(position.trade_data.label.as_deref())
            && !matches!(
                pb::ProtoOaPositionStatus::try_from(position.position_status),
                Ok(PositionStatusClosed | PositionStatusCreated)
            )
            && position_stop(position).is_none()
    }) || pending_entry_orders(book).any(|order| {
        is_external_entry_label(order.trade_data.label.as_deref())
            && !matches!(
                pb::ProtoOaOrderStatus::try_from(order.order_status),
                Ok(OrderStatusFilled
                    | OrderStatusRejected
                    | OrderStatusExpired
                    | OrderStatusCancelled)
            )
            && !pending_volume(order).is_ok_and(|volume| volume == 0)
            && pending_entry_price(order)
                .zip(margin_side(order.trade_data.trade_side).ok())
                .is_none_or(|(entry, (_, direction))| {
                    pending_stop(order, entry, direction).is_err()
                })
    })
}

fn stop_refusal(external: bool, kind: &str, id: i64, symbol_id: i64, reason: &str) -> String {
    if external {
        format!("{EXTERNAL_MARGIN_BLOCK} {reason} (external {kind} {id}, symbol {symbol_id})")
    } else {
        reason.into()
    }
}

/// Pure numeric decision, also used by the broker-backed gate tests.
pub fn evaluate(
    equity: f64,
    projected_margin: f64,
    loss_reserve: f64,
    floor: f64,
    warning: f64,
) -> Result<(f64, f64), String> {
    if ![equity, projected_margin, loss_reserve, floor, warning]
        .iter()
        .all(|v| v.is_finite())
        || equity <= 0.0
        || projected_margin <= 0.0
        || loss_reserve < 0.0
        || floor <= 0.0
        || warning <= 0.0
    {
        return Err("margin buffer inputs are missing or invalid".into());
    }
    let projected = 100.0 * equity / projected_margin;
    let stressed = 100.0 * (equity - loss_reserve) / projected_margin;
    if !projected.is_finite() || !stressed.is_finite() {
        return Err("margin projection overflow".into());
    }
    if projected < floor {
        return Err(format!(
            "projected margin level {projected:.2}% below floor {floor:.2}%"
        ));
    }
    if stressed <= warning {
        return Err(format!(
            "margin level after stop reserves {stressed:.2}% does not exceed warning {warning:.2}%"
        ));
    }
    Ok((projected, stressed))
}

fn quote_asset(symbols: &pb::ProtoOaSymbolsListRes, id: i64) -> Result<i64, String> {
    let mut found = symbols.symbol.iter().filter(|s| s.symbol_id == id);
    let value = found.next().ok_or("margin symbol identity missing")?;
    if found.next().is_some() {
        return Err("margin symbol identity duplicated".into());
    }
    value
        .quote_asset_id
        .filter(|v| *v > 0)
        .ok_or_else(|| "margin quote asset missing".into())
}

fn add_exposure_reserve(
    asset: i64,
    deposit: i64,
    gross: f64,
    stop_cash: f64,
    paths: &HashMap<i64, Vec<ConversionLeg>>,
    base: &mut f64,
    foreign: &mut Vec<FxExposure>,
) -> Result<(), String> {
    if !gross.is_finite() || !stop_cash.is_finite() {
        return Err("invalid stop reserve arithmetic".into());
    }
    if asset == deposit {
        *base += (gross - stop_cash).max(0.0);
    } else {
        foreign.push(FxExposure {
            quote_asset: asset,
            deposit_asset: deposit,
            chain: paths
                .get(&asset)
                .ok_or("exposure conversion chain not warmed")?
                .clone(),
            gross_deposit: gross,
            stop_cash_quote: stop_cash,
        });
    }
    Ok(())
}

/// Run at startup and whenever the observed book changes. Preparation only;
/// it neither changes exposure nor treats an unavailable rate as one.
pub async fn warm_account_conversions(
    session: &AccountSession<'_>,
    trader: &pb::ProtoOaTrader,
    book: &pb::ProtoOaReconcileRes,
) -> Result<(), String> {
    warm_account_and_candidate_conversions(session, trader, book, &[]).await
}

/// Prepare held and eligible ORB quote currencies before the first crossing.
/// Only broker identities and subscriptions are cached. No synthetic FX rates.
pub async fn warm_account_and_candidate_conversions(
    session: &AccountSession<'_>,
    trader: &pb::ProtoOaTrader,
    book: &pb::ProtoOaReconcileRes,
    candidates: &[i64],
) -> Result<(), String> {
    if trader.ctid_trader_account_id != session.account().id()
        || book.ctid_trader_account_id != session.account().id()
    {
        return Err("conversion warm-up account mismatch".into());
    }
    let symbols = session
        .cached_symbols_list()
        .await
        .map_err(|e| format!("conversion symbol identities unreadable: {e}"))?;
    let ids = book
        .position
        .iter()
        .map(|p| p.trade_data.symbol_id)
        .chain(
            book.order
                .iter()
                .filter(|o| o.closing_order != Some(true) && o.order_type != 4)
                .map(|o| o.trade_data.symbol_id),
        )
        .chain(candidates.iter().copied());
    // An unresolved instrument must not starve unrelated conversion paths.
    let mut errors = BTreeSet::new();
    let mut assets = BTreeSet::new();
    for id in ids {
        match quote_asset(&symbols, id) {
            Ok(asset) => {
                assets.insert(asset);
            }
            Err(e) => {
                errors.insert(format!("symbol {id}: {e}"));
            }
        }
    }
    for asset in assets.into_iter().filter(|a| *a != trader.deposit_asset_id) {
        if let Err(e) = session
            .exposure_conversion_path(asset, trader.deposit_asset_id)
            .await
        {
            errors.insert(format!("conversion warm-up refused for asset {asset}: {e}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.into_iter().collect::<Vec<_>>().join(", "))
    }
}

/// Uses fresh broker state, account-specific warnings and exact-volume estimates.
/// Unsupported/ambiguous protection is an entry refusal, never a stop change.
pub async fn check(
    session: &AccountSession<'_>,
    trader: &pb::ProtoOaTrader,
    book: &pb::ProtoOaReconcileRes,
    command: &Command,
    floor: f64,
) -> Result<Receipt, String> {
    check_with_symbols(session, trader, book, command, floor, None, None)
        .await
        .map(|(receipt, _)| receipt)
}

/// Keep the identities read for margin admission with the same broker snapshot.
pub(crate) async fn check_with_symbols(
    session: &AccountSession<'_>,
    trader: &pb::ProtoOaTrader,
    book: &pb::ProtoOaReconcileRes,
    command: &Command,
    floor: f64,
    accounted_order_id: Option<i64>,
    warm: Option<&crate::trading::orb::PreparedOrb>,
) -> Result<(Receipt, pb::ProtoOaSymbolsListRes), String> {
    let started = chrono::Utc::now();
    let Command::Open {
        symbol_id,
        side,
        volume,
        relative_stop,
        quote_to_deposit,
        ..
    } = command
    else {
        return Err("margin admission is for entries only".into());
    };
    let account = session.account().id();
    if trader.ctid_trader_account_id != account || book.ctid_trader_account_id != account {
        return Err("margin source account mismatch".into());
    }
    if trader.is_limited_risk == Some(true)
        || trader.limited_risk_margin_calculation_strategy == Some(1)
    {
        return Err("limited-risk/GSL margin needs compatible guaranteed protection; no ordinary-stop entry".into());
    }
    // Independent read-only requests run concurrently during background admission.
    let (pnl, calls, symbols) = if let Some(snapshot) = warm {
        let pnl = if snapshot.flat_account_values().is_some() || snapshot.has_crossing_mark() {
            snapshot.pnl.clone()
        } else {
            session
                .unrealized_pnl()
                .await
                .map_err(|e| format!("margin P&L unreadable: {e}"))?
        };
        (pnl, snapshot.calls.clone(), snapshot.symbols.clone())
    } else {
        let (pnl, calls, symbols) = tokio::join!(
            session.unrealized_pnl(),
            session.margin_calls(),
            session.cached_symbols_list()
        );
        let pnl = pnl.map_err(|e| format!("margin P&L unreadable: {e}"))?;
        let calls = calls.map_err(|e| format!("margin warnings unreadable: {e}"))?;
        let symbols = symbols.map_err(|e| format!("margin symbol identity unreadable: {e}"))?;
        (pnl, calls, symbols)
    };
    crate::trading::orb::stage("pnl_warning_symbols");
    if calls
        .margin_call
        .iter()
        .any(|c| !c.margin_level_threshold.is_finite() || c.margin_level_threshold < 0.0)
    {
        return Err("invalid broker margin warning threshold".into());
    }
    let warning = calls
        .margin_call
        .iter()
        .map(|c| c.margin_level_threshold)
        .filter(|v| v.is_finite() && *v > 0.0)
        .reduce(f64::max)
        .ok_or("no positive broker margin warning threshold")?;
    let quote = |id: i64| -> Result<i64, String> { quote_asset(&symbols, id) };
    let candidate_quote = quote(*symbol_id)?;
    if candidate_quote == trader.deposit_asset_id
        && quote_to_deposit.is_none_or(|r| !r.is_finite() || (r - 1.0).abs() > 1e-9)
    {
        return Err("quote-to-deposit rate disagrees with broker currency identity".into());
    }
    let mut assets: BTreeSet<_> = book
        .position
        .iter()
        .map(|p| quote(p.trade_data.symbol_id))
        .chain(
            book.order
                .iter()
                .filter(|o| o.closing_order != Some(true) && o.order_type != 4)
                .map(|o| quote(o.trade_data.symbol_id)),
        )
        .collect::<Result<_, _>>()?;
    assets.insert(candidate_quote);
    let mut paths = HashMap::new();
    for asset in assets.into_iter().filter(|a| *a != trader.deposit_asset_id) {
        let path = session
            .exposure_conversion_path(asset, trader.deposit_asset_id)
            .await
            .map_err(|e| {
                format!("margin exposure conversion unavailable for asset {asset}: {e}")
            })?;
        paths.insert(asset, path);
    }
    crate::trading::orb::stage("fx_paths");
    let validating = crate::trading::orb::BookValidationTimer::start();
    let mut foreign_exposures = Vec::new();
    let mut existing_book_exposures = Vec::new();
    let mut marks = HashMap::new();
    for p in &pnl.position_unrealized_pn_l {
        if p.position_id <= 0 || marks.insert(p.position_id, p).is_some() {
            return Err("margin P&L IDs invalid/duplicate".into());
        }
    }
    let mut ids = BTreeSet::new();
    let mut current: BTreeMap<i64, [i64; 2]> = BTreeMap::new();
    let mut future: BTreeMap<i64, [i64; 2]> = BTreeMap::new();
    let mut equity = money(trader.balance, trader.money_digits)?;
    let mut used = 0.0;
    let mut reserve = 0.0;
    add_exposure_reserve(
        candidate_quote,
        trader.deposit_asset_id,
        0.0,
        -(*relative_stop as f64 / 100000.0 * *volume as f64 / 100.0),
        &paths,
        &mut reserve,
        &mut foreign_exposures,
    )?;
    let mut pending = 0;
    let add =
        |map: &mut BTreeMap<i64, [i64; 2]>, id: i64, index: usize, v: i64| -> Result<(), String> {
            if v <= 0 {
                return Err("margin volume invalid".into());
            }
            let value = &mut map.entry(id).or_default()[index];
            *value = value.checked_add(v).ok_or("margin volume overflow")?;
            Ok(())
        };
    for p in &book.position {
        if p.position_id <= 0 || p.position_status != 1 || !ids.insert(p.position_id) {
            return Err("margin position identity/status invalid".into());
        }
        let m = marks
            .remove(&p.position_id)
            .ok_or("margin P&L coverage incomplete")?;
        equity += money(m.net_unrealized_pn_l, Some(pnl.money_digits))?;
        used += money(
            i64::try_from(p.used_margin.ok_or("position used margin missing")?)
                .map_err(|_| "used margin overflow")?,
            p.money_digits,
        )?;
        let (index, sgn) = margin_side(p.trade_data.trade_side)?;
        add(
            &mut current,
            p.trade_data.symbol_id,
            index,
            p.trade_data.volume,
        )?;
        add(
            &mut future,
            p.trade_data.symbol_id,
            index,
            p.trade_data.volume,
        )?;
        let entry = p
            .price
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or("position entry unknown")?;
        let stop = position_stop(p).ok_or_else(|| {
            stop_refusal(
                is_external_entry_label(p.trade_data.label.as_deref()),
                "position",
                p.position_id,
                p.trade_data.symbol_id,
                "existing position has no verified stop",
            )
        })?;
        let gross = money(m.gross_unrealized_pn_l, Some(pnl.money_digits))?;
        add_exposure_reserve(
            quote(p.trade_data.symbol_id)?,
            trader.deposit_asset_id,
            gross,
            sgn * (stop - entry) * p.trade_data.volume as f64 / 100.0,
            &paths,
            &mut reserve,
            &mut existing_book_exposures,
        )?;
    }
    // Some brokers allocate a future position ID while an entry is pending.
    // An exactly matched zero mark has no equity effect; it is not adopted.
    let mut future_ids = BTreeSet::new();
    for order in book
        .order
        .iter()
        .filter(|o| o.closing_order != Some(true) && o.order_type != 4)
    {
        if let Some(id) = order.position_id {
            if id <= 0
                || ids.contains(&id)
                || order.executed_volume != Some(0)
                || order.order_status != 1
                || !future_ids.insert(id)
            {
                return Err("pending entry has ambiguous position linkage".into());
            }
            if let Some(mark) = marks.remove(&id) {
                if mark.net_unrealized_pn_l != 0 || mark.gross_unrealized_pn_l != 0 {
                    return Err("pending future position has nonzero P&L".into());
                }
            }
        }
    }
    let mut order_ids = BTreeSet::new();
    for o in &book.order {
        if o.order_id <= 0 || !order_ids.insert(o.order_id) {
            return Err("pending order IDs invalid/duplicate".into());
        }
        if o.closing_order == Some(true) || o.order_type == 4 {
            if !o
                .position_id
                .is_some_and(|id| ids.contains(&id) || future_ids.contains(&id))
            {
                return Err("pending protection link ambiguous".into());
            }
            continue;
        }
        if o.trade_data.guaranteed_stop_loss == Some(true) {
            return Err("pending GSL entry needs a compatible margin estimate".into());
        }
        let remaining = pending_volume(o)?;
        if remaining == 0 {
            continue;
        }
        let (index, sgn) = margin_side(o.trade_data.trade_side)?;
        let stop_pnl = if accounted_order_id == Some(o.order_id) {
            -pending_entry_quote_risk(o)
                .ok_or("accounted peer no longer has a provable stop risk")?
        } else {
            let entry = pending_entry_price(o).ok_or("pending trigger price unknown")?;
            let stop = pending_stop(o, entry, sgn).map_err(|reason| {
                stop_refusal(
                    o.order_status == pb::ProtoOaOrderStatus::OrderStatusAccepted as i32
                        && is_external_entry_label(o.trade_data.label.as_deref()),
                    "pending entry order",
                    o.order_id,
                    o.trade_data.symbol_id,
                    reason,
                )
            })?;
            sgn * (stop - entry) * remaining as f64 / 100.0
        };
        add_exposure_reserve(
            quote(o.trade_data.symbol_id)?,
            trader.deposit_asset_id,
            0.0,
            stop_pnl,
            &paths,
            &mut reserve,
            &mut foreign_exposures,
        )?;
        add(&mut future, o.trade_data.symbol_id, index, remaining)?;
        pending += 1;
    }
    if !marks.is_empty() {
        return Err("margin P&L has unmatched positions".into());
    }
    add(
        &mut future,
        *symbol_id,
        if *side == Side::Buy { 0 } else { 1 },
        *volume,
    )?;
    // Two independent broker reads at a time. Preserve sorted-symbol and
    // buy/sell accumulation order; only transport waiting is concurrent.
    use crate::trading::orb::{margin_diag, margin_lookup};
    drop(validating);
    let current = &current;
    let estimate = |(id, amounts): (i64, [i64; 2])| async move {
        let before = current.get(&id).copied().unwrap_or_default();
        let volumes: BTreeSet<i64> = before
            .into_iter()
            .chain(amounts)
            .filter(|v| *v > 0)
            .collect();
        let fresh;
        let available = warm.and_then(|s| s.estimate(id));
        let cached = available.filter(|r| {
            volumes
                .iter()
                .all(|v| r.margin.iter().any(|m| m.volume == *v))
        });
        margin_lookup(
            cached.is_some(),
            available.is_some(),
            current.contains_key(&id),
        );
        let res = if let Some(cached) = cached {
            cached
        } else {
            fresh = session
                .expected_margin(id, volumes.iter().copied().collect())
                .await
                .map_err(|e| format!("broker margin estimate unreadable: {e}"))?;
            &fresh
        };
        let value = |v: i64, index: usize| -> Result<f64, String> {
            if v == 0 {
                return Ok(0.0);
            }
            let rows: Vec<_> = res.margin.iter().filter(|m| m.volume == v).collect();
            if rows.len() != 1 {
                return Err("margin estimate missing/duplicate volume".into());
            }
            let raw = if index == 0 {
                rows[0].buy_margin
            } else {
                rows[0].sell_margin
            };
            if raw < 0 {
                return Err("negative margin estimate".into());
            }
            money(raw, res.money_digits)
        };
        let values = [
            [value(before[0], 0)?, value(amounts[0], 0)?],
            [value(before[1], 1)?, value(amounts[1], 1)?],
        ];
        Ok::<_, String>(values)
    };
    let mut estimates = future.iter().map(|(&id, &amounts)| (id, amounts));
    let mut initial_margin = 0.0;
    let mut final_margin = 0.0;
    while let Some(first) = estimates.next() {
        let second = estimates.next();
        let mut prior_misses = 0;
        margin_diag(|d| prior_misses = d.misses);
        let batch_started = tokio::time::Instant::now();
        let (a, b) = tokio::join!(estimate(first), async {
            match second {
                Some(next) => Some(estimate(next).await),
                None => None,
            }
        });
        margin_diag(|d| {
            let calls = d.misses - prior_misses;
            if calls > 0 {
                let elapsed_ms = batch_started.elapsed().as_millis() as u64;
                if let Some(slot) = d.durations_ms.get_mut(d.batches) {
                    *slot = elapsed_ms;
                }
                d.batches += 1;
                tracing::info!(
                    account,
                    candidate_symbol_id = *symbol_id,
                    batch = d.batches,
                    expected_margin_rpc_symbols = calls,
                    rpc_durations_ms = elapsed_ms,
                    "ORB margin RPC batch"
                );
            }
        });
        for result in std::iter::once(a).chain(b) {
            for [before, after] in result? {
                initial_margin += before;
                final_margin += after;
            }
        }
    }
    if final_margin < initial_margin {
        return Err("margin estimate falls as gross exposure increases".into());
    }
    crate::trading::orb::stage("expected_margin");
    let projected = final_margin.max(used + (final_margin - initial_margin));
    let leg_ids: BTreeSet<i64> = paths.values().flatten().map(|l| l.symbol_id).collect();
    // These independent contract reads do not depend on the final
    // position or balance. All three results are mandatory before sending.
    let calendars = async {
        if leg_ids.is_empty() {
            return Ok::<_, String>(Vec::new());
        }
        let contracts = session
            .symbols_by_id(&leg_ids.iter().copied().collect::<Vec<_>>())
            .await
            .map_err(|e| format!("conversion calendar unavailable: {e}"))?;
        leg_ids
            .iter()
            .map(|id| {
                let matches: Vec<_> = contracts
                    .symbol
                    .iter()
                    .filter(|s| s.symbol_id == *id)
                    .collect();
                if matches.len() != 1 {
                    return Err("conversion calendar identity missing/ambiguous".to_string());
                }
                crate::market_hours::ContractCalendar::from_symbol(matches[0])
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<Vec<_>, _>>()
    };
    let (after, balance, conversion_calendars) =
        tokio::join!(session.margin_book(), session.trader(), calendars);
    let conversion_calendars = conversion_calendars?;
    let after = after.map_err(|e| format!("margin final book unreadable: {e}"))?;
    let balance = balance.map_err(|e| format!("margin final balance unreadable: {e}"))?;
    crate::trading::orb::stage("margin_book_rechecked");
    if !same_book(book, &after) || trader != &balance {
        return Err("account state changed during margin admission".into());
    }
    let guard = CachedGuard {
        account_id: account,
        equity,
        projected_margin: projected,
        base_loss_reserve: reserve,
        floor_pct: floor,
        warning_pct: warning,
        metals_coholding_floor_pct: None,
        foreign_exposures,
        existing_book_exposures,
        closed_book_quotes: closed_book_quotes(session),
        conversion_calendars,
        candidate_exposure: FxExposure {
            quote_asset: candidate_quote,
            deposit_asset: trader.deposit_asset_id,
            chain: paths.get(&candidate_quote).cloned().unwrap_or_default(),
            gross_deposit: 0.0,
            stop_cash_quote: -(*relative_stop as f64 / 100000.0 * *volume as f64 / 100.0),
        },
        candidate_max_risk: None,
    };
    let quotes: HashMap<_, _> = guard
        .foreign_exposures
        .iter()
        .chain(guard.existing_book_exposures.iter())
        .chain(std::iter::once(&guard.candidate_exposure))
        .flat_map(|x| x.chain.iter())
        .filter_map(|leg| {
            session
                .connection()
                .quote_snapshot(account, leg.symbol_id)
                .map(|q| (leg.symbol_id, q))
        })
        .collect();
    let (level, stress) = validate_cached_fx(&guard, chrono::Utc::now(), |id| quotes.get(&id))?;
    Ok((
        Receipt {
            schema_version: 1,
            state: "passed",
            day_budget_proof: matches!(account, 43002148 | 46130058).then(|| {
                let gross_volume: BTreeMap<_, _> = future
                    .iter()
                    .map(|(id, sides)| (id, i128::from(sides[0]) + i128::from(sides[1])))
                    .collect();
                serde_json::json!({
                    "started": started, "balance_version": trader.balance_version,
                    "access_rights": trader.access_rights,
                    "balance": money(trader.balance, trader.money_digits).ok(),
                    "equity": equity, "stop_loss": (equity - stress * projected / 100.0).max(0.0),
                    "gross_volume": gross_volume
                })
            }),
            floor_pct: Some(floor),
            projected_level_pct: Some(level),
            stressed_level_pct: Some(stress),
            warning_pct: Some(warning),
            positions: book.position.len(),
            pending_entries: pending,
            reason: None,
            fx_guard: Some(guard),
        },
        symbols,
    ))
}
