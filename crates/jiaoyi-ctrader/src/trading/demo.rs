//! A one-shot pair of protected demo orders. The broker has no atomic pair
//! operation. Confirm the first leg before the second and compensate only
//! orders acknowledged in this attempt that are still unfilled.
pub use super::demo_wire::Pending;
use super::demo_wire::{self as wire, ACCOUNT, LABEL};
use super::{
    check, decode_execution, pending_entry_orders, AccountSession, Allowlist, ClientError, Command,
    EntryGuard, EventRecord, Intent, IntentWrite, Ledger, Policy, Side, VolumeLimits,
};
use crate::{entry_guard::Signal, margin, market_hours::ContractCalendar, pb};
use chrono::Utc;
use std::{future::Future, time::Duration};
use tokio::time::{timeout_at, Instant};

/// A pending order is already included in the broker's margin estimate only
/// when its durable acceptance and all of its terms match the current book.
pub trait DemoLedger: Ledger {
    fn verify_open_intents(
        &self,
        book: &pb::ProtoOaReconcileRes,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

pub(super) const LOGIN: i64 = 5_203_012;

/// Check the broker's current Demo identity and account permissions.
pub fn verify_account(t: &pb::ProtoOaTrader) -> Result<(), String> {
    if t.ctid_trader_account_id != ACCOUNT
        || t.trader_login != Some(LOGIN)
        || t.account_type != Some(super::HEDGED)
        || t.access_rights != Some(0)
    {
        return Err("requires the designated full-access hedged demo account".into());
    }
    Ok(())
}

fn validate_pair(
    [a, b]: &[Pending; 2],
    contract: &pb::ProtoOaSymbol,
) -> Result<VolumeLimits, String> {
    if !a.valid_key()
        || !b.valid_key()
        || !a.key.ends_with(":1")
        || a.key.strip_suffix(":1") != b.key.strip_suffix(":2")
        || a.symbol_id <= 0
        || contract.symbol_id != a.symbol_id
        || b.symbol_id != a.symbol_id
        || a.side != b.side
        || a.entry != b.entry
        || a.sl != b.sl
        || a.volume != b.volume
        || a.volume <= 0
        || Some(a.volume) != contract.min_volume
        || a.expires_at != b.expires_at
        || a.expires_at <= Utc::now()
        || !(0..=5).contains(&contract.digits)
    {
        return Err("invalid demo pair identity, volume, precision or expiry".into());
    }
    let tick = 10_i64.pow((5 - contract.digits) as u32);
    let ordered = match a.side {
        Side::Buy => a.sl < a.entry && a.entry < a.tp && a.tp < b.tp,
        Side::Sell => a.sl > a.entry && a.entry > a.tp && a.tp > b.tp,
    };
    if !ordered
        || [a.entry, a.sl, a.tp, b.tp]
            .iter()
            .any(|p| *p <= 0 || *p > (1_i64 << 52) || *p % tick != 0)
    {
        return Err("unordered or off-grid entry, stop or target".into());
    }
    Ok(VolumeLimits {
        min: a.volume,
        step: contract.step_volume.ok_or("no broker volume step")?,
        max: contract.max_volume,
        digits: contract.digits,
    })
}

fn unfilled(book: &pb::ProtoOaReconcileRes, p: &Pending, id: i64) -> bool {
    book.ctid_trader_account_id == ACCOUNT
        && pending_entry_orders(book).any(|o| {
            o.order_id == id
                && o.executed_volume == Some(0)
                && wire::matches(p, o)
                && !book
                    .position
                    .iter()
                    .any(|pos| Some(pos.position_id) == o.position_id)
        })
}

fn verify_book(
    book: &pb::ProtoOaReconcileRes,
    first: &Pending,
    expected: Option<i64>,
) -> Result<(), String> {
    let symbol = first.symbol_id;
    if book.ctid_trader_account_id != ACCOUNT
        || book
            .position
            .iter()
            .any(|p| p.trade_data.symbol_id == symbol)
        || pending_entry_orders(book)
            .any(|o| o.trade_data.symbol_id == symbol && Some(o.order_id) != expected)
        || expected.is_some_and(|id| !unfilled(book, first, id))
    {
        return Err("same-symbol exposure or first leg no longer pending as approved".into());
    }
    Ok(())
}

fn command(p: &Pending, limits: VolumeLimits, rate: f64, volume: i64) -> Command {
    Command::Open {
        symbol_id: p.symbol_id,
        side: p.side,
        volume,
        relative_stop: (p.entry - p.sl).abs(),
        relative_take_profit: Some((p.entry - p.tp).abs()),
        limits,
        quote_to_deposit: Some(rate),
        label: LABEL.into(),
    }
}

struct Pair<'a, 'c, L> {
    session: &'a AccountSession<'c>,
    ledger: &'a L,
    policy: &'a Policy,
    plans: &'a [Pending; 2],
    calendar: ContractCalendar,
    limits: VolumeLimits,
    rate: f64,
    risk: f64,
    is_stop: bool,
}

impl<L: DemoLedger> Pair<'_, '_, L> {
    async fn submit(
        &self,
        first_id: Option<i64>,
        acknowledged: &mut Option<i64>,
    ) -> Result<(), String> {
        let i = usize::from(first_id.is_some());
        let plan = &self.plans[i];
        let conn = self.session.connection();
        let generation = conn.entry_generation();
        let revision = conn.entry_revision(ACCOUNT);
        let now = Instant::now();
        let remaining = (plan.expires_at - Utc::now())
            .to_std()
            .map_err(|_| "demo pair expired")?;
        let (trader, book) = tokio::join!(self.session.trader(), self.session.margin_book());
        let trader = trader.map_err(|e| e.to_string())?;
        verify_account(&trader)?;
        let book = book.map_err(|e| e.to_string())?;
        verify_book(&book, &self.plans[0], first_id)?;
        self.ledger.verify_open_intents(&book).await?;
        // Reserve the entire pair before leg one. Leg two then prices the
        // confirmed first leg from the broker book and adds only its own size.
        let volume = if i == 0 {
            plan.volume.checked_mul(2).ok_or("volume overflow")?
        } else {
            plan.volume
        };
        let cmd = command(plan, self.limits, self.rate, volume);
        let floor = self.ledger.margin_floor_pct(ACCOUNT).await?;
        let result = margin::check(self.session, &trader, &book, &cmd, floor).await;
        let mut receipt = result.unwrap_or_else(margin::Receipt::unavailable);
        self.ledger
            .record_margin(ACCOUNT, plan.symbol_id, &receipt)
            .await?;
        if receipt.state != "passed" {
            return Err(receipt.reason.unwrap_or_else(|| "margin refused".into()));
        }
        let mut margin = receipt.fx_guard.take().ok_or("missing margin proof")?;
        margin.candidate_max_risk = Some(self.policy.max_risk / if i == 0 { 1.0 } else { 2.0 });
        let guard = EntryGuard {
            connection_generation: generation,
            account_revision: revision,
            account_id: ACCOUNT,
            symbol_id: plan.symbol_id,
            side: plan.side,
            cost: None,
            expires: now + remaining.min(Duration::from_secs(12)),
            signal: Signal::DemoPending {
                entry: plan.entry,
                sl: plan.sl,
                tp1: self.plans[0].tp,
                is_stop: self.is_stop,
                calendar: self.calendar.clone(),
                margin,
            },
        };
        conn.validate_entry_guard(&guard)
            .map_err(|e| e.to_string())?;
        let mut proof = receipt
            .day_budget_proof
            .ok_or("missing account budget evidence")?;
        proof["demo_min_volume"] = plan.volume.into();
        proof["demo_entry"] = plan.entry.into();
        proof["demo_expiration_ms"] = plan.expires_at.timestamp_millis().into();
        let client_msg_id = format!("{}-{}", plan.key, conn.next_trading_id());
        let intent = Intent {
            day_budget_proof: Some(proof),
            entry_key: plan.key.clone(),
            client_msg_id: client_msg_id.clone(),
            account_id: ACCOUNT,
            kind: "open",
            symbol_id: Some(plan.symbol_id),
            position_id: None,
            side: Some(plan.side),
            volume: Some(plan.volume),
            relative_stop: Some((plan.entry - plan.sl).abs()),
            stop_price: Some(plan.sl as f64 / 100000.),
            take_profit: Some(plan.tp as f64 / 100000.),
            risk: Some(self.risk),
            max_risk: self.policy.max_risk / 2.,
        };
        if self.ledger.record_intent(&intent).await? != IntentWrite::Recorded {
            return Err(format!("{} already recorded, no resend", plan.key));
        }
        let (kind, bytes) = wire::order(plan, self.is_stop);
        let mut rx = conn.executions();
        if let Err(e) = conn
            .send_guarded_trading_frame(kind, bytes, client_msg_id.clone(), Some(&guard))
            .await
        {
            if let ClientError::EntryRefused(refusal) = &e {
                self.ledger
                    .record_event(&EventRecord {
                        account_id: ACCOUNT,
                        client_msg_id: Some(client_msg_id),
                        entry_key: Some(plan.key.clone()),
                        payload_type: 0,
                        kind: "REFUSED_BEFORE_SEND".into(),
                        position_id: None,
                        order_id: None,
                        order_status: None,
                        deal_id: None,
                        symbol_id: intent.symbol_id,
                        side: intent.side,
                        price: None,
                        volume: None,
                        stop_loss: None,
                        label: None,
                        error_code: Some(refusal.code.into()),
                        description: Some(refusal.reason.into()),
                        is_server_event: Some(false),
                        raw: serde_json::to_vec(refusal).map_err(|e| e.to_string())?,
                        received_at: Utc::now(),
                    })
                    .await?;
            }
            return Err(format!("{} dispatch: {e}", plan.key));
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let msg = timeout_at(deadline, rx.recv())
                .await
                .map_err(|_| format!("{} acknowledgement unknown", plan.key))?
                .map_err(|e| e.to_string())?;
            if msg.client_msg_id.as_ref() != Some(&client_msg_id) {
                continue;
            }
            let Some(mut event) = decode_execution(ACCOUNT, &msg) else {
                continue;
            };
            event.entry_key = Some(plan.key.clone());
            if event.kind == "ORDER_ACCEPTED" {
                *acknowledged = event.order_id.filter(|id| *id > 0);
            }
            self.ledger.record_event(&event).await?;
            if acknowledged.is_some() {
                return Ok(());
            }
            return Err(format!(
                "{} {} order {:?} error {:?}",
                plan.key, event.kind, event.order_id, event.error_code
            ));
        }
    }

    async fn rollback(&self, plan: &Pending, id: i64) -> Result<(), String> {
        let book = self.session.reconcile().await.map_err(|e| e.to_string())?;
        if !unfilled(&book, plan, id) {
            return Err("not an exact unfilled leg, left untouched".into());
        }
        let conn = self.session.connection();
        let mut rx = conn.executions();
        let client_id = format!("cancel-{}-{}", plan.key, conn.next_trading_id());
        let (kind, bytes) = wire::cancel(id);
        conn.send_trading_frame(kind, bytes, client_id.clone())
            .await
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let msg = timeout_at(deadline, rx.recv())
                .await
                .map_err(|_| "cancel unconfirmed")?
                .map_err(|e| e.to_string())?;
            if msg.client_msg_id.as_ref() != Some(&client_id) {
                continue;
            }
            let Some(mut event) = decode_execution(ACCOUNT, &msg) else {
                continue;
            };
            if event.order_id != Some(id) || event.kind != "ORDER_CANCELLED" {
                return Err(format!(
                    "cancel not confirmed: {} {:?}",
                    event.kind, event.error_code
                ));
            }
            event.entry_key = Some(plan.key.clone());
            self.ledger.record_event(&event).await?;
            return Ok(());
        }
    }

    async fn run(&self) -> Result<[i64; 2], String> {
        let mut accepted = [None, None];
        let result = async {
            self.submit(None, &mut accepted[0]).await?;
            self.submit(accepted[0], &mut accepted[1]).await?;
            let [Some(first), Some(second)] = accepted else {
                return Err("missing acknowledgements".to_string());
            };
            let book = self.session.reconcile().await.map_err(|e| e.to_string())?;
            if first == second
                || !unfilled(&book, &self.plans[0], first)
                || !unfilled(&book, &self.plans[1], second)
            {
                return Err("pair changed or filled before pending confirmation".into());
            }
            Ok([first, second])
        }
        .await;
        match result {
            Ok(ids) => Ok(ids),
            Err(mut reason) => {
                for (plan, id) in self.plans.iter().zip(accepted) {
                    if let Some(id) = id {
                        let state = self
                            .rollback(plan, id)
                            .await
                            .map_or_else(|e| e, |_| "cancelled".into());
                        reason.push_str(&format!("; {} order {id}: {state}", plan.key));
                    }
                }
                Err(reason)
            }
        }
    }
}

impl Pending {
    pub fn matches_order(&self, order: &pb::ProtoOaOrder) -> bool {
        wire::matches(self, order)
    }
}

/// Return two distinct broker IDs only after reading both protected orders
/// back from the authenticated demo account. Never fall back to market.
pub async fn send_pair<L: DemoLedger>(
    session: &AccountSession<'_>,
    allowlist: &Allowlist,
    ledger: &L,
    policy: &Policy,
    plans: &[Pending; 2],
    rate: f64,
) -> Result<[i64; 2], String> {
    if session.account().id() != ACCOUNT || allowlist.permit(ACCOUNT).is_err() {
        return Err("account not permitted for demo intake".into());
    }
    let first = &plans[0];
    let details = session
        .symbols_by_id(&[first.symbol_id])
        .await
        .map_err(|e| e.to_string())?;
    let [contract] = details.symbol.as_slice() else {
        return Err("ambiguous demo contract".into());
    };
    let limits = validate_pair(plans, contract)?;
    let calendar = ContractCalendar::from_symbol(contract).map_err(|e| e.to_string())?;
    let mut risk = 0.;
    for p in plans {
        let cmd = command(p, limits, rate, p.volume);
        let (leg_risk, _) = check(ACCOUNT, allowlist, ledger, policy, &cmd)
            .await
            .map_err(|r| r.reason)?;
        risk += leg_risk.ok_or("missing leg risk")?;
    }
    if !risk.is_finite() || risk <= 0. || risk > policy.max_risk * (1. + 1e-9) {
        return Err(format!(
            "pair stop risk {risk:.4} outside allowance {:.4}",
            policy.max_risk
        ));
    }
    let quote = session
        .connection()
        .quote_snapshot(ACCOUNT, first.symbol_id)
        .ok_or("missing broker quote")?;
    let current = match first.side {
        Side::Buy => quote.ask,
        Side::Sell => quote.bid,
    }
    .and_then(|(value, _)| jiaoyi_core::strategy3::targets::price_ticks(value, 5))
    .ok_or("missing broker execution price")?;
    let is_stop = match first.side {
        Side::Buy => current < first.entry,
        Side::Sell => current > first.entry,
    };
    let namespace = ledger.admission_namespace();
    let _lock = margin::try_lock(namespace.clone(), ACCOUNT)?;
    super::entry_epoch(&namespace, ACCOUNT, true);
    Pair {
        session,
        ledger,
        policy,
        plans,
        calendar,
        limits,
        rate,
        risk: risk / 2.,
        is_stop,
    }
    .run()
    .await
}
