//! Strategy 1 broker targets and optional staged exits. Opening plans are immutable. Each reviewed
//! batch only applies to positions with no opening plan.
mod native;
pub(crate) mod repair;
pub(super) mod reviewed;
use super::*;
use jiaoyi_core::settings::{Scope, Snapshot};
use jiaoyi_ctrader::entry_guard::{EntryGuard, Signal, MAX_QUOTE_AGE};
use jiaoyi_store::sqlx;

const FIRST: &str = "trading.s1_tp1_pct_r";
const LAST: &str = "trading.s1_tp2_pct_r";
const SPLIT: &str = "trading.s1_tp1_close_pct";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) enum Targets {
    // A single full-size terminal at the original risk distance. Never
    // invent a partial-close fraction from the absence of owner settings.
    Automatic,
    Staged { first: i64, last: i64, split: i64 },
}

pub(crate) fn designated(account: i64, env: Environment) -> bool {
    matches!(
        (env, account),
        (Environment::Live, gate::reviewed::LIVE_ACCOUNT) | (Environment::Demo, demo::ACCOUNT)
    )
}

pub(super) fn configured(
    s: &Snapshot,
    account: i64,
    env: Environment,
) -> Result<Option<Targets>, String> {
    let scoped = |key| s.scope_of(key) == Some(Scope::Account(account));
    if !scoped(SPLIT) {
        return Ok(designated(account, env).then_some(Targets::Automatic));
    }
    if s.integer(SPLIT)? == 0 {
        return Ok(None);
    }
    if !scoped(FIRST) || !scoped(LAST) {
        return Err("S1 targets require both R distances for this account".into());
    }
    let (first, last, split) = (s.integer(FIRST)?, s.integer(LAST)?, s.integer(SPLIT)?);
    if first <= 0 || first >= last || !(1..100).contains(&split) {
        return Err("S1 targets require 0 < TP1 < TP2 and a 1-99% partial close".into());
    }
    Ok(Some(Targets::Staged { first, last, split }))
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, serde::Deserialize)]
pub(super) struct Plan {
    pub(super) first_e5: i64,
    pub(super) broker_e5: i64,
    volume: i64,
    partial: Option<i64>,
    digits: i32,
}

impl Targets {
    pub(super) fn plan(
        &self,
        stop: i64,
        volume: i64,
        l: VolumeLimits,
        side: Side,
        price: Option<f64>,
    ) -> Result<Plan, &'static str> {
        if !(0..=5).contains(&l.digits)
            || stop <= 0
            || l.min <= 0
            || l.step <= 0
            || volume < l.min
            || volume % l.step != 0
            || l.max.is_some_and(|m| volume > m)
        {
            return Err("invalid S1 target price or volume grid");
        }
        let tick = 10_i64.pow((5 - l.digits) as u32);
        // Round distances outward, directly in integer broker ticks.
        let distance = |pct: i64| {
            let scaled = i128::from(stop) * i128::from(pct);
            let unit = i128::from(tick) * 100;
            i64::try_from((scaled + unit - 1) / unit * i128::from(tick))
                .map_err(|_| "S1 target distance overflow")
        };
        let Self::Staged { first, last, split } = *self else {
            let distance = distance(100)?;
            let plan = Plan {
                first_e5: distance,
                broker_e5: distance,
                volume,
                partial: None,
                digits: l.digits,
            };
            plan.prices(side, price)
                .ok_or("S1 target outside positive price range")?;
            return Ok(plan);
        };
        let first_e5 = distance(first)?;
        let steps = volume / l.step;
        let min_steps = (l.min - 1) / l.step + 1;
        let (partial, broker_e5) = if steps / 2 < min_steps {
            // Exactly one broker TP. Never increase size to manufacture a split.
            (None, first_e5)
        } else {
            let target = distance(last)?;
            if target <= first_e5 {
                return Err("S1 targets coincide at broker precision");
            }
            let n = (i128::from(steps) * i128::from(split) / 100) as i64;
            let close = n.min(steps - min_steps);
            if close < min_steps {
                return Err("S1 requested TP1 portion falls below broker minimum");
            }
            (Some(close * l.step), target)
        };
        let plan = Plan {
            first_e5,
            broker_e5,
            volume,
            partial,
            digits: l.digits,
        };
        plan.prices(side, price)
            .ok_or("S1 target outside positive price range")?;
        Ok(plan)
    }
}

// Only the opening actor computes this, on completed daily levels already
// used by S1. No new IO, no change to a recorded plan or an owner opt-out.
// The existing configured distances remain floors. Use at most the smaller
// of one ATR and the gap between the two legs. Preserve the split ratio.
pub(super) fn adaptive_split(
    base: Plan,
    levels: &Levels,
    side: Side,
    quote: Option<(f64, f64)>,
) -> Option<Plan> {
    base.partial?;
    let (bid, ask) = quote?;
    if levels.side != Some(side)
        || bid > ask
        || !(0..=5).contains(&base.digits)
        || ![bid, ask, levels.atr, levels.ema_fast, levels.ema_slow]
            .iter()
            .all(|x| x.is_finite() && *x > 0.)
    {
        return None;
    }
    let separation = match side {
        Side::Buy => levels.ema_fast - levels.ema_slow,
        Side::Sell => levels.ema_slow - levels.ema_fast,
    };
    // Do not extend prices on a move smaller than the observed spread.
    let tick = 10_i64.pow((5 - base.digits) as u32);
    let room = base.broker_e5.checked_sub(base.first_e5)?;
    let extra = (((separation - (ask - bid)).min(levels.atr) * 100_000.).floor() as i64).min(room);
    if extra < tick || base.first_e5 <= 0 {
        return None;
    }
    let final_ticks = extra / tick;
    let first_ticks = i64::try_from(
        i128::from(final_ticks) * i128::from(base.first_e5) / i128::from(base.broker_e5),
    )
    .ok()?;
    if first_ticks == 0 {
        return None;
    }
    let adjusted = Plan {
        first_e5: base.first_e5.checked_add(first_ticks.checked_mul(tick)?)?,
        broker_e5: base.broker_e5.checked_add(final_ticks.checked_mul(tick)?)?,
        ..base
    };
    adjusted.prices(side, Some(if side == Side::Buy { ask } else { bid }))?;
    Some(adjusted)
}

pub(super) fn adaptive_account(account: i64, env: Environment, configured: Option<&str>) -> bool {
    designated(account, env)
        && configured.is_some_and(|list| {
            list.split(',')
                .any(|id| id.trim().parse::<i64>() == Ok(account))
        })
}

impl Plan {
    fn prices(&self, side: Side, fill: Option<f64>) -> Option<(f64, f64)> {
        if !(0..=5).contains(&self.digits) || self.first_e5 <= 0 || self.broker_e5 < self.first_e5 {
            return None;
        }
        let fill = fill.filter(|v| v.is_finite() && *v > 0.0)?;
        let scale = 10_f64.powi(self.digits);
        let at = |d: i64| {
            let delta = d as f64 / 100_000.0;
            let raw = match side {
                Side::Buy => fill + delta,
                Side::Sell => fill - delta,
            };
            (raw * scale).round() / scale
        };
        let (first, terminal) = (at(self.first_e5), at(self.broker_e5));
        let favourable = match side {
            Side::Buy => first > fill,
            Side::Sell => first < fill,
        };
        (favourable && terminal > 0.0 && terminal.is_finite()).then_some((first, terminal))
    }
}

pub(super) struct Audit {
    pub symbol: Option<String>,
    pub reason: String,
    pub detail: Value,
}

struct Opening {
    symbol_id: Option<i64>,
    side: Option<String>,
    volume: Option<i64>,
    stop_distance: Option<i64>,
    plan: Option<Value>,
    attempted: bool,
    native: Option<native::Record>,
}

async fn opening_plans(
    pool: &PgPool,
    account: i64,
    keys: &[String],
    include_legacy: bool,
) -> Result<HashMap<String, Opening>, sqlx::Error> {
    let rows = sqlx::query("SELECT i.entry_key, i.symbol_id, i.side, i.volume, i.relative_stop, i.s1_take_profit,
        EXISTS (SELECT FROM trading_intents c WHERE c.account_id=i.account_id
            AND c.entry_key='s1-tp1:' || i.entry_key) AS attempted,
        n.entry_key IS NOT NULL AS native_attempt, n.position_id AS native_position,
        n.take_profit AS native_target, n.stop_price AS native_stop, n.s1_take_profit AS native_plan,
        (SELECT bool_or(e.kind IN ('REFUSED_BEFORE_SEND','ORDER_REJECTED','ORDER_ERROR'))
            AND bool_and(e.kind IN ('REFUSED_BEFORE_SEND','ORDER_REJECTED','ORDER_ERROR',
                                    'S1_NATIVE_TP_VALIDATED_BEFORE_SEND'))
            FROM trading_events e WHERE e.account_id=i.account_id
            AND e.client_msg_id=n.client_msg_id AND e.entry_key=n.entry_key) AS native_refused
        FROM trading_intents i LEFT JOIN trading_intents n ON n.account_id=i.account_id
            AND n.kind='amend_stop' AND n.entry_key='s1-native-tp:' || i.entry_key
        WHERE i.account_id=$1 AND i.kind='open'
            AND i.entry_key=ANY($2) AND (i.s1_take_profit IS NOT NULL OR $3)")
        .bind(account).bind(keys).bind(include_legacy).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get("entry_key"),
                Opening {
                    symbol_id: r.get("symbol_id"),
                    side: r.get("side"),
                    volume: r.get("volume"),
                    stop_distance: r.get("relative_stop"),
                    plan: r.get("s1_take_profit"),
                    attempted: r.get("attempted"),
                    native: native::Record::from_row(&r),
                },
            )
        })
        .collect())
}

// Bounded reads per nonempty reconciliation. A durable close intent includes
// uncertain and partial results, even if the process lost the reply.
pub(super) async fn audit(
    ctx: &Ctx<'_, '_>,
    book: &mut Book,
    syms: &HashMap<i64, Sym>,
) -> anyhow::Result<Vec<Audit>> {
    if let Some(desk) = &book.reviews {
        desk.retain_owned(&book.own);
    }
    book.repairs.clear();
    if book.own.is_empty() {
        return Ok(Vec::new());
    }
    let pool = ctx.pool;
    let account = ctx.session.account().id();
    let repair_enabled = book.auto_targets
        && book.own.values().any(|o| o.broker_tp.is_none())
        && matches!(rules(pool, account, ctx.env).await?.targets, Ok(Some(_)));
    let keys: Vec<_> = book.own.values().map(|o| o.entry_key.clone()).collect();
    let plans = opening_plans(
        pool,
        account,
        &keys,
        book.reviews.is_some() || book.auto_targets,
    )
    .await?;
    let closed = if let Some(desk) = &book.reviews {
        let ids: Vec<_> = book.own.keys().copied().collect();
        let residuals: Vec<_> = ids
            .iter()
            .copied()
            .filter(|&id| desk.ticket(id).is_some_and(|t| t.is_tp2()))
            .collect();
        reviewed::close_history(pool, account, &ids, &residuals).await?
    } else {
        HashMap::new()
    };
    let mut reports = Vec::new();
    for o in book.own.values_mut() {
        let sym = syms.get(&o.symbol_id);
        let plan = plans.get(&o.entry_key);
        let mut detail = json!({"position_id":o.position_id,"symbol_id":o.symbol_id,"open_entry_key":o.entry_key,
            "side":o.side,"volume":o.volume,"entry":o.entry,"stop_loss":o.stop,
            "broker_tp":o.broker_tp,"plan":plan.and_then(|x|x.plan.as_ref())});
        let review = book
            .reviews
            .as_ref()
            .and_then(|desk| desk.ticket(o.position_id))
            .filter(|_| plan.is_some_and(|p| p.plan.is_none()));
        let mut state = if let Some(ticket) = review {
            let history = closed
                .get(&o.position_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let attempted = if ticket.is_tp2() {
                let key = format!("s1-tp2:{}", o.entry_key);
                history.iter().any(|r| r.get::<&str, _>("close_key") == key)
            } else {
                plan.is_some_and(|p| p.attempted) || !history.is_empty()
            };
            let status = attempted.then(|| {
                let stage = if ticket.is_tp2() { "tp2" } else { "tp1" };
                let primary = format!("s1-{stage}:{}", o.entry_key);
                let recovery = format!("s1-tp1-recovery:{}", o.entry_key);
                history
                    .iter()
                    .find(|r| !ticket.is_tp2() && r.get::<&str, _>("close_key") == recovery)
                    .or_else(|| {
                        history
                            .iter()
                            .find(|r| r.get::<&str, _>("close_key") == primary)
                    })
                    .map(reviewed::close_state)
                    .unwrap_or("uncertain")
            });
            detail["close_receipt"] = json!(status);
            let cancellation = if ticket.account() == gate::reviewed::LIVE_ACCOUNT
                && ticket.symbol() == "ETHUSD"
                && status == Some("cancelled")
            {
                match reviewed::cancellation_check(history, &o.entry_key, o.volume) {
                    Ok(order) => Some(order),
                    Err(reason) => {
                        detail["recovery_hold"] = json!(reason);
                        if let [row] = history {
                            let conflicts = row.get::<&str, _>("close_conflicts");
                            if !conflicts.is_empty() {
                                detail["close_conflicts"] = json!(conflicts);
                            }
                        }
                        None
                    }
                }
            } else {
                None
            };
            let native = plan
                .and_then(|p| p.native.as_ref())
                .map_or(native::State::Absent, |r| r.inspect(o));
            detail["native_status"] = json!(native.label());
            let receipt = (ticket.is_tp2() && !attempted)
                .then(|| reviewed::verified_first(ticket, o, history));
            let state = if let Some(Err(reason)) = receipt {
                detail["recovery_hold"] = json!(reason);
                o.tp1 = None;
                o.review = None;
                "demo_tp2_tp1_receipt_unverified_or_other_close"
            } else {
                if let Some(Ok(proof)) = receipt {
                    detail["close_receipt"] = json!(proof);
                }
                reviewed::attach(
                    ticket,
                    o,
                    sym,
                    attempted && cancellation.is_none(),
                    cancellation,
                    native,
                    &mut detail,
                )
            };
            if let Some(desk) = &book.reviews {
                desk.publish(
                    o,
                    if matches!(native, native::State::Hold(_)) {
                        "native_unverified"
                    } else if attempted && (cancellation.is_none() || o.tp1.is_none()) {
                        status.unwrap_or("uncertain")
                    } else if o.review.is_none() {
                        "held"
                    } else if o.tp1.is_some() {
                        "reviewed"
                    } else {
                        "pending"
                    },
                );
            }
            state
        } else {
            if let Some(desk) = &book.reviews {
                desk.forget(o.position_id);
            }
            o.review = None;
            o.tp1 = None;
            let limits = sym.and_then(|s| s.limits);
            let record = plan.and_then(|p| p.native.as_ref()).map(|r| r.inspect(o));
            if let Some(state) = record {
                detail["native_status"] = json!(state.label());
            }
            match (
                record,
                plan.and_then(|p| p.plan.as_ref().map(|v| (v, p.attempted))),
            ) {
                (Some(native::State::Hold(reason)), _) => reason,
                (Some(native::State::Declined), _) => "native_tp_declined",
                (Some(state), None) => state.label(),
                (_, Some((raw, attempted))) => match serde_json::from_value::<Plan>(raw.clone()) {
                    Ok(plan) => evaluate(o, limits, plan, attempted, &mut detail),
                    Err(_) => "unreadable_target_plan",
                },
                (_, None) if o.broker_tp.is_some() => "existing_broker_target",
                _ => "trailing_only_no_target_plan",
            }
        };
        if book.auto_targets
            && review.is_none()
            && o.broker_tp.is_none()
            && matches!(
                state,
                "broker_target_missing" | "trailing_only_no_target_plan"
            )
        {
            if !repair_enabled {
                detail["repair"] = json!("target_policy_disabled_or_invalid");
            } else if let Some(proof) =
                plan.and_then(|p| repair::candidate(account, o, sym?.limits?, p))
            {
                state = "broker_target_missing";
                detail["repair"] = json!("awaiting_fresh_quote_and_checks");
                detail["expected_broker_tp"] = json!(proof.terminal);
                book.repairs.insert(o.position_id, proof);
            } else {
                detail["repair"] = json!("opening_volume_stop_or_contract_unverified");
            }
        }
        let sl = if o.stop.is_some_and(|p| p.is_finite() && p > 0.0) {
            "present"
        } else {
            "missing"
        };
        detail["target_status"] = json!(state);
        detail["target_required"] = json!(
            plan.is_some_and(|p| p.plan.is_some() || p.native.is_some())
                || repair_enabled
                || review.is_some()
        );
        if detail["plan"]["partial"].is_i64() {
            detail["tp2"] = detail["expected_broker_tp"].clone();
            if let Some((first, terminal)) = serde_json::from_value::<Plan>(
                detail["plan"]["adaptive_split"]["candidate"].clone(),
            )
            .ok()
            .and_then(|p| p.prices(o.side, o.entry))
            {
                detail["adaptive_comparison"] = json!({"tp1":first,"tp2":terminal,"applied":detail["plan"]["adaptive_split"]["applied"]});
            }
        }
        if detail["plan"].is_null() && review.is_none() && detail["expected_broker_tp"].is_number()
        {
            detail["tp1"] = detail["expected_broker_tp"].clone();
        }
        let native = detail["native_status"]
            .as_str()
            .filter(|s| *s != "no_native_intent" && *s != state)
            .map(|s| format!(" native={s}"))
            .unwrap_or_default();
        let receipt = detail
            .get("close_receipt")
            .and_then(Value::as_str)
            .map(|status| format!(" close_receipt={status}"))
            .unwrap_or_default();
        let hold = detail["recovery_hold"]
            .as_str()
            .map(|reason| format!(" recovery_hold={reason}"))
            .unwrap_or_default();
        let conflicts = detail["close_conflicts"]
            .as_str()
            .map(|flags| format!(" close_conflicts={flags}"))
            .unwrap_or_default();
        let observed = o
            .broker_tp
            .map_or_else(|| "none".to_owned(), |tp| tp.to_string());
        reports.push(Audit {
            symbol: sym.map(|s| s.name.clone()),
            reason: format!(
                "position {} SL={sl} TP={state}{native}{receipt}{hold}{conflicts} broker_tp={observed}",
                o.position_id
            ),
            detail,
        });
    }
    Ok(reports)
}

fn evaluate(
    o: &mut Own,
    limits: Option<VolumeLimits>,
    plan: Plan,
    attempted: bool,
    detail: &mut Value,
) -> &'static str {
    let Some(entry) = o.entry else {
        return "missing_entry_price";
    };
    let Some((first, terminal)) = plan.prices(o.side, Some(entry)) else {
        return "invalid_fill_or_target";
    };
    detail["tp1"] = json!(first);
    detail["expected_broker_tp"] = json!(terminal);
    let Some(actual) = o.broker_tp.filter(|t| t.is_finite() && *t > 0.0) else {
        return "broker_target_missing";
    };
    if (actual - terminal).abs() > 1e-8 {
        return "broker_target_mismatch";
    }
    let Some(volume) = plan.partial else {
        return "single_tp1_verified";
    };
    if attempted {
        detail["tp1_attempted"] = json!(true);
        return "tp2_verified_tp1_intent_recorded";
    }
    if o.volume != plan.volume {
        return "tp2_verified_volume_changed";
    }
    let Some(limits) = limits.filter(|l| l.digits == plan.digits) else {
        return "symbol_grid_changed";
    };
    if !o.stop.is_some_and(|p| p.is_finite() && p > 0.0) {
        return "tp2_verified_tp1_held";
    }
    o.tp1 = Some(gate::S1Partial {
        open_key: o.entry_key.clone(),
        position_id: o.position_id,
        entry,
        total: o.volume,
        volume,
        limits,
        first,
        terminal: gate::S1Protection::Broker(actual),
    });
    "tp2_verified_tp1_armed"
}

/// Only a fresh executable quote can trigger an exit. The gate verifies the
/// latest broker position and rechecks the quote after taking the writer lock.
pub(super) async fn manage(
    ctx: &Ctx<'_, '_>,
    d: &mut Decisions<'_>,
    sym: &Sym,
    book: &mut Book,
) -> anyhow::Result<bool> {
    if let Some(desk) = &book.reviews {
        for o in book
            .own
            .values_mut()
            .filter(|o| o.symbol_id == sym.id && o.review.is_some())
        {
            reviewed::refresh(ctx, d, sym, o, desk).await;
        }
    }
    let Some(o) = book
        .own
        .values_mut()
        .find(|o| o.symbol_id == sym.id && o.tp1.is_some())
    else {
        return Ok(false);
    };
    let account = ctx.session.account().id();
    let conn = ctx.session.connection();
    let Some(part) = &o.tp1 else { return Ok(false) };
    // The common path is a quote outside the target band. Avoid constructing
    // a full refusal receipt for every such tick.
    let quote = if matches!(part.terminal, gate::S1Protection::Broker(_)) {
        conn.quote_snapshot(account, sym.id)
    } else {
        conn.broker_dated_quote_snapshot(account, sym.id)
    };
    let bid = quote.as_ref().and_then(|q| q.bid.map(|x| x.0));
    let ask = quote.as_ref().and_then(|q| q.ask.map(|x| x.0));
    let Some((b, a)) = bid.zip(ask) else {
        return Ok(false);
    };
    if !part.in_range(o.side, b, a) {
        // Never delay an already due software exit in order to add a target.
        // Consume at most one candidate per completed review. The durable
        // intent, once written, prevents another send across restarts.
        if let (Some(desk), Some(w)) = (&book.reviews, &mut o.review) {
            if let Some(target) = w.native.take() {
                return native::dispatch(ctx, d, sym, o, desk, target, &mut book.sent).await;
            }
        }
        return Ok(false);
    }
    let guard = EntryGuard {
        account_id: account,
        symbol_id: sym.id,
        side: o.side,
        connection_generation: conn.entry_generation(),
        account_revision: conn.entry_revision(account),
        signal: Signal::S1Partial(part.clone()),
        cost: None,
        expires: tokio::time::Instant::now() + MAX_QUOTE_AGE,
    };
    if guard
        .validate(
            quote.as_ref(),
            guard.account_revision,
            Utc::now(),
            tokio::time::Instant::now(),
        )
        .is_err()
    {
        return Ok(false);
    }
    let key = part.key();
    let second = part.is_tp2();
    let kind = if second { "tp2" } else { "tp1" };
    let mut detail = json!({"entry_key":key,"open_entry_key":o.entry_key,"position_id":o.position_id,
        "tp2":part.broker_target(),"volume":part.volume,"bid":bid,"ask":ask});
    detail[kind] = json!(part.first);
    if second || part.cancelled_order().is_some() {
        let Some(desk) = &book.reviews else {
            return Ok(false);
        };
        if !reviewed::current_history(ctx, o, desk).await? {
            o.review = None;
            o.tp1 = None;
            desk.publish(o, "uncertain");
            d.note(
                Some(&sym.name),
                if second { "tp2_refused" } else { "tp1_refused" },
                "close history changed, reconciling",
                detail,
            )
            .await;
            return Ok(true);
        }
        if let Some(order) = part.cancelled_order() {
            detail["recovery_of_cancelled_order"] = json!(order);
        }
    }
    let r = rules(ctx.pool, account, ctx.env).await?;
    let policy = Policy {
        edge: edge_gate(ctx.pool, &r).await?,
        max_risk: f64::INFINITY,
    };
    let ledger = TimedLedger::new(ctx.pool, Some(r.version));
    let name = Some(sym.name.as_str());
    let publish = |state| {
        if let Some(desk) = book.reviews.as_ref().filter(|_| o.review.is_some()) {
            desk.publish(o, state);
        }
    };
    publish("checking");
    match gate::send_s1_partial(
        ctx.session,
        ctx.allowlist,
        &ledger,
        &policy,
        &guard,
        Duration::from_secs(r.order_wait_secs),
    )
    .await
    {
        Ok(sent) => {
            // Reconciliation resolves terminal, late and contradictory receipts.
            publish("uncertain");
            book.sent.insert(sent.client_msg_id.clone(), key.clone());
            d.note(
                name,
                kind,
                &format!(
                    "position {} {} close {}: {:?}",
                    o.position_id,
                    if part.volume == part.total {
                        "full"
                    } else {
                        "partial"
                    },
                    part.volume,
                    sent.outcome
                ),
                detail.clone(),
            )
            .await;
            let fill = FillOf {
                account_id: account,
                key: &key,
                kind,
                symbol: &sym.name,
                side: o.side,
                position_id: Some(o.position_id),
                decision_price: match o.side {
                    Side::Buy => bid,
                    Side::Sell => ask,
                },
                bid,
                ask,
                volume: part.volume,
                detail,
            };
            record_fill(ctx.pool, fill, ledger.sent_at(), &sent).await?;
            Ok(true)
        }
        Err(SendError::Refused(e)) => {
            publish("held");
            d.note(
                name,
                if second { "tp2_refused" } else { "tp1_refused" },
                &e.reason,
                detail,
            )
            .await;
            // Re-arm only after the next broker reconciliation finds no
            // durable intent. A refusal must never silence the trailing stop.
            o.tp1 = None;
            o.review = None;
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOT: VolumeLimits = VolumeLimits {
        min: 100_000,
        step: 100_000,
        max: None,
        digits: 3,
    };
    const EXAMPLE: Targets = Targets::Staged {
        first: 50,
        last: 100,
        split: 50,
    };

    #[test]
    fn adaptive_splits_are_account_scoped_bounded_and_never_create_a_leg() {
        let live = gate::reviewed::LIVE_ACCOUNT;
        assert!(!adaptive_account(live, Environment::Live, None));
        assert!(!adaptive_account(live, Environment::Live, Some("*")));
        assert!(!adaptive_account(
            live,
            Environment::Demo,
            Some(&live.to_string())
        ));
        assert!(!adaptive_account(123, Environment::Live, Some("123")));
        assert!(adaptive_account(
            live,
            Environment::Live,
            Some(&live.to_string())
        ));
        for side in [Side::Buy, Side::Sell] {
            let levels = Levels {
                last_completed: Utc::now().date_naive(),
                side: Some(side),
                level: 100.,
                atr: 0.1,
                ema_fast: if side == Side::Buy { 101. } else { 99. },
                ema_slow: 100.,
            };
            let base = EXAMPLE.plan(10000, 500000, LOT, side, Some(100.)).unwrap();
            let quote = Some((100., 100.01));
            let p = adaptive_split(base, &levels, side, quote).unwrap();
            assert_eq!((p.volume, p.partial), (base.volume, base.partial));
            assert_eq!((p.first_e5, p.broker_e5), (7500, 15000));
            assert_eq!(adaptive_split(base, &levels, side, None), None);
            assert_eq!(
                adaptive_split(base, &levels, side, Some((101., 100.))),
                None
            );
            let single = Targets::Automatic
                .plan(10000, 500000, LOT, side, Some(100.))
                .unwrap();
            assert_eq!(adaptive_split(single, &levels, side, quote), None);
            let weak = Levels {
                ema_fast: 100.,
                ..levels
            };
            assert_eq!(adaptive_split(base, &weak, side, quote), None);
        }
    }

    #[test]
    fn automatic_targets_are_scoped_and_use_the_actual_fx_fill() {
        assert!(!designated(gate::reviewed::LIVE_ACCOUNT, Environment::Demo));
        assert!(!designated(demo::ACCOUNT, Environment::Live));
        assert!(!designated(123, Environment::Live));
        let fx = VolumeLimits { digits: 5, ..LOT };
        let plan = Targets::Automatic
            .plan(2301, 500_000, fx, Side::Sell, Some(1.27255))
            .unwrap();
        assert_eq!(plan.partial, None);
        assert_eq!(
            plan.prices(Side::Sell, Some(1.27253)),
            Some((1.24952, 1.24952))
        );
        assert_eq!(
            plan.prices(Side::Buy, Some(1.27253)),
            Some((1.29554, 1.29554))
        );
        assert_eq!(plan.prices(Side::Buy, None), None);
    }

    #[test]
    fn staged_prices_round_outward_and_size_rounds_down_on_both_sides() {
        let short = EXAMPLE
            .plan(10_100, 500_000, LOT, Side::Sell, Some(160.))
            .unwrap();
        assert_eq!(short.partial, Some(200_000));
        assert_eq!((short.first_e5, short.broker_e5), (5100, 10100));
        assert_eq!(
            short.prices(Side::Sell, Some(160.)),
            Some((159.949, 159.899))
        );
        // Fill was different from the decision price.
        assert_eq!(
            short.prices(Side::Buy, Some(161.)),
            Some((161.051, 161.101))
        );
        assert_eq!(short.prices(Side::Sell, Some(0.101)), None);
        assert_eq!(short.prices(Side::Buy, None), None);
    }

    #[test]
    fn unrepresentable_or_oversized_targets_never_get_a_two_leg_plan() {
        let plan = |stop, size| EXAMPLE.plan(stop, size, LOT, Side::Buy, Some(100.));
        assert!(plan(100, 200_000).is_err());
        assert!(plan(10_000, 150_000).is_err());
        assert!(plan(i64::MAX, 200_000).is_err());
        let single = plan(10_000, 100_000).unwrap();
        assert_eq!(single.partial, None);
        assert_eq!(single.broker_e5, single.first_e5);
        let small = Targets::Staged {
            split: 10,
            first: 50,
            last: 100,
        };
        assert!(small
            .plan(10_000, 200_000, LOT, Side::Buy, Some(100.))
            .is_err());
    }
}
