//! Independently sealed batches of open S1 positions. Historical work runs
//! alongside the account loop. The quote path only polls a bounded mailbox.
use super::*;
use anyhow::{ensure, Context};
use gate::reviewed::{self as sealed, Ticket, LIVE_ACCOUNT};
use jiaoyi_ctrader::messages::ProtoOaTrendbarPeriod::M5;
use tokio::sync::{mpsc, oneshot};

mod native_bars;
mod settlement;

const LIVE_VAR: &str = "JIAOYI_LIVE_S1_TP1_18801";
const RESIDUAL_VAR: &str = "JIAOYI_DEMO_S1_TP2_18803";
const DEMO_VAR: &str = "JIAOYI_DEMO_S1_TP1_18798";

pub(in crate::trading) struct Desk {
    account: i64,
    live: LivenessMap,
    tickets: Vec<Ticket>,
    native: HashMap<i64, native::Mode>,
    jobs: mpsc::Sender<Job>,
}

impl Drop for Desk {
    fn drop(&mut self) {
        beat(&self.live, self.account, |l| l.adaptive_tp1.clear());
    }
}

impl Desk {
    pub(super) fn forget(&self, id: i64) {
        beat(&self.live, self.account, |l| {
            l.adaptive_tp1.remove(&id);
        });
    }

    pub(super) fn retain_owned(&self, owned: &HashMap<i64, Own>) {
        beat(&self.live, self.account, |l| {
            l.adaptive_tp1.retain(|id, _| owned.contains_key(id))
        });
    }

    // A private display copy only. Never poll the broker or reconstruct a
    // price from decision logs, which intentionally suppress repeats.
    pub(super) fn publish(&self, o: &Own, state: &'static str) {
        let mut view = json!({"state":state, "entry_key":o.entry_key, "symbol_id":o.symbol_id,
            "entry":o.entry,"side":o.side, "volume":o.volume});
        if self.ticket(o.position_id).is_some_and(Ticket::is_tp2) {
            view["stage"] = json!("tp2");
        }
        if state == "native_unverified" {
            view["broker_tp"] = json!(o.broker_tp);
        }
        if state == "reviewed" {
            let (Some(part), Some(w)) = (&o.tp1, &o.review) else {
                return;
            };
            let Some((end, trend, _)) = w.last else {
                return;
            };
            view["level"] = json!(format!("{:.*}", part.limits.digits as usize, part.first));
            view["broker_tp"] = json!(part.broker_target());
            view["lots"] = json!(part.volume as f64 / w.ticket.lot_size() as f64);
            view["full"] = json!(part.volume == part.total);
            view["trend"] = json!(format!("{trend:?}"));
            view["until"] = json!(end + chrono::Duration::minutes(5));
        }
        beat(&self.live, self.account, |l| {
            l.adaptive_tp1.insert(o.position_id, view);
        });
    }

    pub(in crate::trading) fn ticket(&self, id: i64) -> Option<&Ticket> {
        self.tickets.iter().find(|t| t.position() == id)
    }
}

fn selected(env: Environment, account: i64, deposit: Option<&str>) -> Option<&'static str> {
    match (env, account, deposit) {
        (Environment::Demo, demo::ACCOUNT, Some("USD")) => Some(DEMO_VAR),
        (Environment::Live, LIVE_ACCOUNT, Some("USD")) => Some(LIVE_VAR),
        _ => None,
    }
}

pub(in crate::trading) fn desk(
    env: Environment,
    account: i64,
    deposit: Option<&str>,
    live: &LivenessMap,
) -> (Option<Desk>, mpsc::Receiver<Job>) {
    let (jobs, rx) = mpsc::channel(8);
    let desk = selected(env, account, deposit)
        .and_then(std::env::var_os)
        .and_then(|raw| {
            let tickets = raw.to_str().and_then(|s| match env {
                Environment::Demo => sealed::tickets(s).map(Vec::from),
                Environment::Live => sealed::live_tickets(s).map(Vec::from),
            });
            let Some(mut tickets) = tickets else {
                tracing::warn!(account, "unrecognised S1 TP1 file, trailing unchanged");
                return None;
            };
            if env == Environment::Demo {
                if let Some(raw) = std::env::var_os(RESIDUAL_VAR) {
                    if let Some(batch) = raw
                        .to_str()
                        .and_then(|s| sealed::second_tickets(s, &tickets))
                    {
                        for target in batch {
                            if let Some(old) = tickets
                                .iter_mut()
                                .find(|t| t.position() == target.position())
                            {
                                *old = target;
                            }
                        }
                    } else {
                        tracing::warn!(
                            account,
                            "unrecognised Demo TP2 file, original TP1 and trailing unchanged"
                        );
                    }
                }
            }
            let native = native::configured(env, account, &mut tickets);
            if env == Environment::Demo {
                let configured = tickets.iter().filter(|t| t.is_tp2()).count();
                tracing::info!(
                    account,
                    configured,
                    "Demo TP2 tickets loaded, awaiting position and fill verification"
                );
            }
            Some(Desk {
                native,
                account,
                live: live.clone(),
                tickets,
                jobs,
            })
        });
    (desk, rx)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Cancellation {
    order: i64,
    rejected_deal: Option<i64>,
}

pub(in crate::trading) struct Job {
    id: i64,
    ticket: Ticket,
    side: Side,
    grid: VolumeLimits,
    end: DateTime<Utc>,
    cancelled_order: Option<Cancellation>,
    reply: oneshot::Sender<anyhow::Result<Review>>,
}

#[derive(Debug)]
pub(in crate::trading) struct Watch {
    ticket: Ticket,
    cancelled_order: Option<Cancellation>,
    requested: Option<DateTime<Utc>>,
    pending: Option<oneshot::Receiver<anyhow::Result<Review>>>,
    prepared: Option<Review>,
    last: Option<(DateTime<Utc>, Trend, f64)>,
    state: native::State,
    pub(super) native: Option<sealed::NativeTarget>,
}

/// Reuse the reconciliation read for prior close intents. Keep every
/// uncertain or unrelated close, even one with no corresponding fill.
pub(super) async fn close_history(
    pool: &PgPool,
    account: i64,
    ids: &[i64],
    residuals: &[i64],
) -> Result<HashMap<i64, Vec<sqlx::postgres::PgRow>>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT c.position_id, c.entry_key AS close_key, i.entry_key AS open_key,
                i.symbol_id, i.side, i.volume AS opened, f.symbol, f.volume AS closed, f.fill_price,
                c.volume AS requested, receipt.outcome, receipt.volume AS executed,
                receipt.detail->>'open_entry_key' AS receipt_open,
                receipt.symbol AS receipt_symbol,
                ev.filled, ev.has_partial, ev.some_fill, ev.cancelled, ev.refused, ev.rejected,
                ev.clean, ev.order_count, ev.close_conflicts,
                (receipt.kind='tp1' AND receipt.outcome='filled'
                 AND receipt.detail->>'client_msg_id'=c.client_msg_id
                 AND receipt.answered_at IS NOT NULL AND receipt.volume=c.volume
                 AND receipt.fill_price>0 AND receipt.fill_price<'Infinity'::float8
                 AND ev.exact_fill AND ev.executed=c.volume AND ev.order_count<=1
                 AND abs(ev.proceeds/nullif(ev.executed,0)-receipt.fill_price)<1e-8) AS settled,
                ev.fill_symbol, receipt.side AS receipt_side,
                receipt.detail->>'client_msg_id'=c.client_msg_id AS receipt_linked,
                ev.event_check, ev.event_conflict,
                CASE WHEN c.account_id=$5 AND c.position_id=ANY($3)
                      AND receipt.symbol='USDJPY' AND ev.execution_count BETWEEN 2 AND 3
                      AND ev.event_check AND (NOT ev.exact_fill OR ev.order_count>1)
                     THEN ARRAY(SELECT e.raw FROM trading_events e
                                WHERE e.account_id=c.account_id AND e.entry_key=c.entry_key
                                  AND e.kind<>'TP1_VALIDATED_BEFORE_SEND'
                                ORDER BY e.id LIMIT 3) END AS close_messages,
                ev.cancel_deal,
                CASE WHEN ev.cancel_deal IS NOT NULL THEN (SELECT e.raw FROM trading_events e
                    WHERE e.account_id=c.account_id AND e.entry_key=c.entry_key AND e.deal_id=ev.cancel_deal LIMIT 1)
                END AS cancel_raw,
                CASE WHEN (ev.clean OR ev.cancel_deal IS NOT NULL) AND ev.cancelled AND ev.order_count=1
                      AND receipt.kind='tp1' AND receipt.outcome='rejected'
                      AND receipt.detail->>'client_msg_id'=c.client_msg_id
                      AND receipt.volume IS NULL AND receipt.fill_price IS NULL
                     THEN ev.cancel_id END AS cancel_id
         FROM trading_intents c
         LEFT JOIN strategy1_fills receipt ON receipt.entry_key=c.entry_key
            AND receipt.account_id=c.account_id AND receipt.position_id=c.position_id
            AND receipt.label=$4
         CROSS JOIN LATERAL (
            SELECT bool_or(e.kind='ORDER_FILLED') AS filled,
                   bool_or(e.kind='ORDER_PARTIAL_FILL' AND e.volume>0) AS has_partial,
                   bool_or(e.kind IN ('ORDER_PARTIAL_FILL','ORDER_FILLED') OR e.volume>0) AS some_fill,
                   bool_or(e.kind='REFUSED_BEFORE_SEND') AS refused,
                   bool_or(e.kind='ORDER_CANCELLED') AS cancelled,
                   bool_or(e.kind IN ('ORDER_REJECTED','ORDER_ERROR','ERROR_RES','ORDER_EXPIRED')) AS rejected,
                   count(DISTINCT e.order_id) AS order_count,
                   max(e.order_id) FILTER (WHERE e.kind='ORDER_CANCELLED') AS cancel_id,
                   min(e.symbol_id) FILTER (WHERE e.deal_id IS NOT NULL) AS fill_symbol,
                   sum(e.volume) FILTER (WHERE e.deal_id IS NOT NULL) AS executed,
                   sum(e.volume*e.price) FILTER (WHERE e.deal_id IS NOT NULL) AS proceeds,
                   -- Only re-examine a single complete Demo fill accompanied by
                   -- a non-executing acknowledgement or a protection update.
                   count(*) FILTER (WHERE e.kind<>'TP1_VALIDATED_BEFORE_SEND') AS execution_count,
                   CASE WHEN bool_or(e.client_msg_id IS DISTINCT FROM c.client_msg_id)
                          THEN 'tp1_event_message_mismatch'
                        WHEN count(*) FILTER (WHERE e.kind='ORDER_FILLED')<>1
                          THEN 'tp1_terminal_count'
                        WHEN bool_or(e.kind NOT IN ('TP1_VALIDATED_BEFORE_SEND','ORDER_ACCEPTED',
                             'ORDER_REPLACED','ORDER_FILLED','ORDER_PARTIAL_FILL'))
                          THEN 'tp1_unexpected_event'
                        WHEN bool_or(e.kind='ORDER_PARTIAL_FILL') THEN 'tp1_partial_conflict'
                        WHEN bool_or(e.kind<>'ORDER_FILLED' AND coalesce(e.volume,0)<>0)
                          THEN 'tp1_other_volume'
                   END AS event_conflict,
                   (count(*) FILTER (WHERE e.kind='ORDER_FILLED')=1 AND
                    count(DISTINCT e.symbol_id) FILTER (WHERE e.deal_id IS NOT NULL)=1 AND
                    bool_and((e.client_msg_id=c.client_msg_id AND e.error_code IS NULL
                      AND (e.position_id IS NULL OR e.position_id=c.position_id)
                      AND CASE WHEN e.kind='TP1_VALIDATED_BEFORE_SEND'
                               THEN e.deal_id IS NULL AND coalesce(e.volume,0)=0
                               WHEN e.kind='ORDER_FILLED' THEN e.payload_type=2126
                                 AND e.position_id=c.position_id AND e.symbol_id>0
                                 AND e.deal_id>0 AND e.order_id>0 AND e.volume=c.volume
                                 AND abs(e.price-receipt.fill_price)<1e-8
                                 AND e.side=CASE receipt.side WHEN 'buy' THEN 'sell' WHEN 'sell' THEN 'buy' END
                               ELSE e.payload_type=2126 AND e.kind IN ('ORDER_ACCEPTED','ORDER_REPLACED')
                                 AND coalesce(e.volume,0)=0 AND (e.deal_id IS NULL OR e.volume=0)
                          END) IS TRUE)) AS event_check,
                   (count(*) FILTER (WHERE e.kind='ORDER_FILLED')=1
                    AND count(DISTINCT e.symbol_id) FILTER (WHERE e.deal_id IS NOT NULL)=1
                    AND count(e.deal_id)=count(DISTINCT e.deal_id)
                    AND bool_and((e.client_msg_id=c.client_msg_id AND
                      CASE WHEN e.kind IN ('TP1_VALIDATED_BEFORE_SEND','ORDER_ACCEPTED')
                           THEN e.deal_id IS NULL AND coalesce(e.volume,0)=0
                              AND (e.position_id IS NULL OR e.position_id=c.position_id)
                           ELSE e.kind IN ('ORDER_PARTIAL_FILL','ORDER_FILLED')
                              AND e.position_id=c.position_id AND e.deal_id>0
                              AND e.symbol_id>0 AND e.volume>0 AND e.price>0
                              AND e.side=CASE receipt.side WHEN 'buy' THEN 'sell' WHEN 'sell' THEN 'buy' END
                      END) IS TRUE)) AS exact_fill,
                   bool_and(e.client_msg_id IS NOT DISTINCT FROM c.client_msg_id
                     AND (e.position_id IS NULL OR e.position_id=c.position_id)
                     AND e.kind IN ('TP1_VALIDATED_BEFORE_SEND','ORDER_ACCEPTED','ORDER_CANCELLED')
                     AND e.deal_id IS NULL AND coalesce(e.volume,0)=0) AS clean,
                   -- A reference only permits an independent history lookup.
                   -- Require a unique non-executing reference on the actual
                   -- cancellation. Never accept an unknown volume as zero.
                   CASE WHEN count(e.deal_id)=1 AND count(*) FILTER (WHERE e.kind='ORDER_CANCELLED')=1
                         AND bool_and((e.client_msg_id=c.client_msg_id AND
                            (e.position_id IS NULL OR e.position_id=c.position_id)
                            AND coalesce(e.volume,0)=0
                            AND CASE WHEN e.deal_id IS NULL THEN e.kind IN ('TP1_VALIDATED_BEFORE_SEND','ORDER_ACCEPTED')
                               ELSE e.kind='ORDER_CANCELLED' AND e.payload_type=2126
                                  AND e.position_id=c.position_id AND e.order_id>0 AND e.deal_id>0
                                  AND e.volume=0 AND e.symbol_id=10027 AND e.side='buy'
                                  END) IS TRUE)
                        THEN max(e.deal_id) END AS cancel_deal,
                   -- Explain a hold without emitting broker payloads or identifiers.
                   concat_ws(',',
                     CASE WHEN bool_or(e.client_msg_id IS DISTINCT FROM c.client_msg_id)
                          THEN 'message_mismatch' END,
                     CASE WHEN bool_or(e.position_id <> c.position_id)
                          THEN 'position_mismatch' END,
                     CASE WHEN bool_or(e.kind NOT IN ('TP1_VALIDATED_BEFORE_SEND','ORDER_ACCEPTED','ORDER_CANCELLED'))
                          THEN 'unexpected_event' END,
                     CASE WHEN bool_or(e.deal_id IS NOT NULL) THEN 'deal_present' END,
                     CASE WHEN bool_or(coalesce(e.volume,0) <> 0) THEN 'nonzero_volume' END
                   ) AS close_conflicts
            FROM trading_events e WHERE e.account_id=c.account_id AND e.entry_key=c.entry_key
         ) ev
         LEFT JOIN strategy1_fills f ON c.position_id=ANY($3)
              AND f.entry_key=c.entry_key AND f.account_id=c.account_id
              AND f.position_id=c.position_id AND f.volume=c.volume
              AND f.kind='tp1' AND f.outcome='filled' AND f.label=$4
              AND f.answered_at IS NOT NULL AND f.fill_price IS NOT NULL
         LEFT JOIN trading_intents i ON i.entry_key=f.detail->>'open_entry_key'
              AND c.entry_key='s1-tp1:' || i.entry_key AND i.account_id=c.account_id
              AND i.kind='open' AND i.s1_take_profit IS NULL AND i.volume>f.volume
              AND i.side=f.side AND i.symbol_id IS NOT NULL
         WHERE c.account_id=$1 AND c.kind='close' AND c.position_id=ANY($2)",
    )
    .bind(account)
    .bind(ids)
    .bind(residuals)
    .bind(LABEL)
    .bind(demo::ACCOUNT)
    .fetch_all(pool)
    .await?;
    let mut result = HashMap::new();
    for r in rows {
        result
            .entry(r.get("position_id"))
            .or_insert_with(Vec::new)
            .push(r);
    }
    Ok(result)
}

// Check the TP1 receipt against its own correlated deals. Neither the
// requested quantity nor the new position volume alone proves settlement.
pub(super) fn settled_partial(
    rows: &[sqlx::postgres::PgRow],
    open: &str,
    symbol: i64,
    side: Side,
    closed: i64,
) -> bool {
    let [row] = rows else { return false };
    closed > 0
        && row.get::<&str, _>("close_key") == format!("s1-tp1:{open}")
        && row.get::<Option<&str>, _>("receipt_open") == Some(open)
        && row.get::<Option<&str>, _>("receipt_side") == Some(side.as_str())
        && row.get::<Option<i64>, _>("fill_symbol") == Some(symbol)
        && row.get::<Option<i64>, _>("executed") == Some(closed)
        && row.get::<Option<bool>, _>("settled") == Some(true)
}

/// A smaller broker position alone cannot prove a completed TP1. The
/// opening join requires a matching, filled close and non-null quantities.
pub(super) fn verified_first<'a>(
    ticket: &Ticket,
    o: &Own,
    history: &'a [sqlx::postgres::PgRow],
) -> Result<&'static str, &'a str> {
    let [row] = history else {
        return Err("expected_one_tp1_close");
    };
    if row.get::<Option<&str>, _>("open_key") != Some(o.entry_key.as_str()) {
        return Err("tp1_opening_or_receipt_mismatch");
    }
    if row.get::<i64, _>("symbol_id") != o.symbol_id
        || row.get::<&str, _>("side") != o.side.as_str()
        || row.get::<&str, _>("symbol") != ticket.symbol()
    {
        return Err("tp1_instrument_or_side_mismatch");
    }
    let closed = row.get("closed");
    let price = row.get("fill_price");
    if !ticket.prior_matches(row.get("opened"), closed, price) {
        return Err("tp1_sealed_fill_mismatch");
    }
    if ticket.symbol() != "USDJPY" {
        return Ok("tp1_receipt");
    }
    if settled_partial(history, &o.entry_key, o.symbol_id, o.side, closed) {
        return Ok("tp1_executions");
    }
    if row.get::<Option<bool>, _>("receipt_linked") != Some(true) {
        return Err("tp1_message_mismatch");
    }
    if row.get::<Option<bool>, _>("event_check") != Some(true) {
        return Err(row
            .get::<Option<&str>, _>("event_conflict")
            .unwrap_or("tp1_event_conflict"));
    }
    if row.get::<Option<i64>, _>("fill_symbol") != Some(o.symbol_id) {
        return Err("tp1_execution_symbol_mismatch");
    }
    let messages = row
        .get::<Option<Vec<Vec<u8>>>, _>("close_messages")
        .ok_or("tp1_missing_or_excess_events")?;
    settlement::confirm(o, closed, price, &messages)
}

/// A durable intent alone is never proof of a fill. Late execution events
/// take precedence over a cancellation when deciding whether to hold.
pub(super) fn close_state(row: &sqlx::postgres::PgRow) -> &'static str {
    let event = |field: &str| row.get::<Option<bool>, _>(field) == Some(true);
    let outcome = row.get::<Option<&str>, _>("outcome");
    let qty = row.get::<Option<i64>, _>("executed").unwrap_or_default();
    if event("filled")
        && outcome == Some("filled")
        && qty > 0
        && Some(qty) == row.get::<Option<i64>, _>("requested")
    {
        "filled"
    } else if outcome == Some("partly_filled")
        || (event("has_partial") && !event("filled"))
        || (qty > 0 && Some(qty) < row.get::<Option<i64>, _>("requested"))
    {
        "partial"
    } else if event("some_fill") || qty > 0 || outcome == Some("filled") {
        "uncertain"
    } else if event("cancelled") {
        "cancelled"
    } else if event("rejected") {
        "rejected"
    } else if event("refused") {
        "unsent"
    } else {
        "uncertain"
    }
}

#[cfg(test)]
fn cancellation(history: &[sqlx::postgres::PgRow], open: &str, volume: i64) -> Option<i64> {
    cancellation_check(history, open, volume)
        .ok()
        .map(|c| c.order)
}

// A matching local receipt only permits the separate broker history check.
// Give the owner the failed check without publishing raw messages or order IDs.
pub(super) fn cancellation_check(
    history: &[sqlx::postgres::PgRow],
    open: &str,
    volume: i64,
) -> Result<Cancellation, &'static str> {
    let [r] = history else {
        return Err("expected_one_close");
    };
    if r.get::<&str, _>("close_key") != format!("s1-tp1:{open}")
        || r.get::<Option<&str>, _>("receipt_open") != Some(open)
        || r.get::<Option<&str>, _>("receipt_symbol") != Some("ETHUSD")
    {
        return Err("unmatched_close_receipt");
    }
    if r.get::<Option<i64>, _>("requested") != Some(volume) {
        return Err("close_size_changed");
    }
    let rejected_deal: Option<i64> = r.get("cancel_deal");
    if close_state(r) != "cancelled"
        || (r.get::<Option<bool>, _>("clean") != Some(true)
            && (rejected_deal.is_none() || r.get::<&str, _>("close_conflicts") != "deal_present"))
    {
        return Err("conflicting_close_events");
    }
    if r.get::<i64, _>("order_count") != 1 {
        return Err("expected_one_broker_order");
    }
    let order = r
        .get::<Option<i64>, _>("cancel_id")
        .filter(|id| *id > 0)
        .ok_or("uncorrelated_cancellation")?;
    if let Some(deal) = rejected_deal {
        use jiaoyi_ctrader::messages as pb;
        use prost::Message;
        // trading_events.price can be the position VWAP. Inspect the deal
        // itself before consulting the separate broker history.
        let valid = r
            .get::<Option<&[u8]>, _>("cancel_raw")
            .and_then(|b| pb::ProtoOaExecutionEvent::decode(b).ok())
            .is_some_and(|e| {
                e.ctid_trader_account_id == LIVE_ACCOUNT
                    && e.execution_type == pb::ProtoOaExecutionType::OrderCancelled as i32
                    && e.position.is_none_or(|p| {
                        p.position_id == r.get::<i64, _>("position_id")
                            && p.trade_data.symbol_id == 10027
                            && p.trade_data.trade_side == 2
                            && p.trade_data.volume == volume
                    })
                    && e.order.is_some_and(|o| {
                        o.order_type == pb::ProtoOaOrderType::Market as i32
                            && o.order_id == order
                            && o.closing_order == Some(true)
                            && o.position_id == Some(r.get("position_id"))
                            && o.trade_data.volume == volume
                            && o.trade_data.symbol_id == 10027
                            && o.trade_data.trade_side == 1
                            && o.order_status == pb::ProtoOaOrderStatus::OrderStatusCancelled as i32
                            && o.executed_volume.unwrap_or(0) == 0
                            && o.is_stop_out != Some(true)
                    })
                    && e.deal.is_some_and(|d| {
                        d.order_id == order
                            && d.deal_id == deal
                            && d.position_id == r.get::<i64, _>("position_id")
                            && d.symbol_id == 10027
                            && d.trade_side == 1
                            && d.volume == volume
                            && d.filled_volume == 0
                            && d.close_position_detail.is_none()
                            && matches!(
                                pb::ProtoOaDealStatus::try_from(d.deal_status),
                                Ok(pb::ProtoOaDealStatus::Rejected
                                    | pb::ProtoOaDealStatus::InternallyRejected)
                            )
                            && d.execution_price.is_none_or(|p| p == 0.)
                    })
            });
        if !valid {
            return Err("unverified_cancelled_deal");
        }
    }
    Ok(Cancellation {
        order,
        rejected_deal,
    })
}

// Use the same receipt check for a reviewed terminal and a software exit.
// A late deal or a second intent can arrive after the periodic audit.
pub(super) async fn current_history(
    ctx: &Ctx<'_, '_>,
    o: &Own,
    desk: &Desk,
) -> anyhow::Result<bool> {
    let account = ctx.session.account().id();
    let Some(part) = &o.tp1 else { return Ok(false) };
    let Some(ticket) = desk.ticket(o.position_id) else {
        return Ok(false);
    };
    // Recheck all close intents, not just the last fill. A cancellation is
    // eligible only via the existing broker-proven zero-fill exception.
    let id = [o.position_id];
    let history = close_history(
        ctx.pool,
        account,
        &id,
        if ticket.is_tp2() { &id } else { &[] },
    )
    .await?;
    let rows = history
        .get(&o.position_id)
        .map(Vec::as_slice)
        .unwrap_or_default();
    Ok(if ticket.is_tp2() {
        verified_first(ticket, o, rows).is_ok()
    } else if let Some(order) = part.cancelled_order() {
        cancellation_check(rows, &o.entry_key, o.volume).is_ok_and(|candidate| {
            candidate.order == order
                && o.review.as_ref().and_then(|w| w.cancelled_order) == Some(candidate)
        })
    } else {
        rows.is_empty()
    })
}

pub(super) fn attach(
    ticket: &Ticket,
    o: &mut Own,
    sym: Option<&Sym>,
    attempted: bool,
    cancelled_order: Option<Cancellation>,
    native: native::State,
    detail: &mut Value,
) -> &'static str {
    let live = ticket.account() == LIVE_ACCOUNT;
    let second = ticket.is_tp2();
    let hold = if matches!(native, native::State::Full | native::State::Hold(_)) {
        Some(native.label())
    } else if attempted {
        Some(if second {
            "demo_tp2_close_already_recorded"
        } else if live {
            "live_tp1_close_already_recorded"
        } else {
            "demo_tp1_close_already_recorded"
        })
    } else if o.broker_tp.is_some() && (native != native::State::Split || second) {
        Some("existing_broker_target")
    } else if !sym
        .is_some_and(|s| s.name.eq_ignore_ascii_case(ticket.symbol()) && s.limits.is_some())
        || !ticket.instrument_matches(o.symbol_id)
        || !ticket.matches(o.position_id, o.side, o.entry, o.volume, o.stop)
        || o.charges.is_none()
    {
        Some(if second {
            "demo_tp2_position_or_protection_changed"
        } else if live {
            "live_tp1_position_or_protection_changed"
        } else {
            "demo_tp1_position_or_protection_changed"
        })
    } else {
        None
    };
    if let Some(reason) = hold {
        o.tp1 = None;
        o.review = None;
        return reason;
    }
    // Do not restart a still-current review or push its partial level
    // farther out while waiting for the protection amendment to settle.
    if let Some(w) = o
        .review
        .as_mut()
        .filter(|w| w.state == native::State::Absent)
    {
        if native == native::State::Split {
            o.tp1 = o
                .tp1
                .take()
                .and_then(|part| part.with_verified_final(o.side, o.broker_tp?));
        }
        w.state = native;
        if native != native::State::Absent {
            w.native = None;
        }
    }
    if o.review
        .as_ref()
        .is_some_and(|w| w.cancelled_order != cancelled_order || w.state != native)
    {
        o.review = None;
        o.tp1 = None;
    }
    o.review.get_or_insert_with(|| Watch {
        ticket: ticket.clone(),
        cancelled_order,
        requested: None,
        pending: None,
        prepared: None,
        last: None,
        state: native,
        native: None,
    });
    if let Some(part) = &o.tp1 {
        detail[if second { "tp2" } else { "tp1" }] = json!(part.first);
        detail[if second { "tp2_volume" } else { "tp1_volume" }] = json!(part.volume);
        if second {
            "demo_tp2_armed"
        } else if live {
            "live_tp1_armed"
        } else {
            "demo_tp1_armed"
        }
    } else if second {
        "demo_tp2_waiting_for_review"
    } else if live {
        "live_tp1_waiting_for_review"
    } else {
        "demo_tp1_waiting_for_review"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trend {
    Strong,
    Mixed,
    Weak,
}

impl Trend {
    fn parameters(self) -> (f64, f64) {
        match self {
            Self::Strong => (1., 1. / 3.),
            Self::Mixed => (0.5, 0.5),
            Self::Weak => (0.25, 2. / 3.),
        }
    }
}

#[derive(Debug)]
struct Review {
    recovered: Option<Ticket>,
    min_tp_points: Option<u32>,
    trend: Trend,
    atr: f64,
    fee: f64,
    fee_source: &'static str,
}

fn sign(side: Side) -> f64 {
    if side == Side::Buy {
        1.
    } else {
        -1.
    }
}

/// Walk back through 72 trading slots. Only omit whole slots proved closed
/// by the exact contract. A partial closure still requires an actual bar.
fn review_slots(
    calendar: Option<&jiaoyi_ctrader::market_hours::ContractCalendar>,
    end: DateTime<Utc>,
) -> Option<Vec<DateTime<Utc>>> {
    let step = chrono::Duration::minutes(5);
    let mut slots = Vec::with_capacity(72);
    let mut at = end;
    let mut closure: Option<(DateTime<Utc>, DateTime<Utc>)> = None;
    for _ in 0..7 * 24 * 12 {
        at -= step;
        if let Some(cal) = calendar {
            if closure.is_none_or(|(start, _)| at < start) {
                closure = if cal.validate(at, Side::Buy).is_ok() {
                    None
                } else {
                    cal.closed_window(at)
                };
            }
            if closure.is_some_and(|(start, until)| start <= at && until >= at + step) {
                // A watch cannot trade from stale pre-break quotes.
                if slots.is_empty() {
                    return None;
                }
                continue;
            }
        }
        slots.push(at);
        if slots.len() == 72 {
            slots.reverse();
            return Some(slots);
        }
    }
    None
}

#[cfg(test)]
fn trend(
    bars: &[jiaoyi_ctrader::DailyBar],
    end: DateTime<Utc>,
    side: Side,
) -> Option<(Trend, f64)> {
    session_trend(bars, end, side, &review_slots(None, end)?)
}

// The last 21 *complete* M15 groups seed Wilder ATR(20). The last M5
// and two fully closed UTC hours confirm direction without a forming bar.
fn session_trend(
    bars: &[jiaoyi_ctrader::DailyBar],
    end: DateTime<Utc>,
    side: Side,
    slots: &[DateTime<Utc>],
) -> Option<(Trend, f64)> {
    let n = bars.len();
    if end.timestamp().rem_euclid(300) != 0 || !(63..=72).contains(&n) {
        return None;
    }
    let expected = slots.get(slots.len().checked_sub(n)?..)?;
    if expected.last().copied()? + chrono::Duration::minutes(5) != end {
        return None;
    }
    let mut h = Vec::new();
    let mut l = Vec::new();
    let mut c = Vec::new();
    for (i, bar) in bars.iter().enumerate() {
        if bar.open_time != expected[i]
            || bar.low <= rust_decimal::Decimal::ZERO
            || bar.low > bar.open.min(bar.close)
            || bar.high < bar.open.max(bar.close)
        {
            return None;
        }
        if i >= 2
            && (bar.open_time.timestamp() + 300).rem_euclid(900) == 0
            && bars[i - 2].open_time + chrono::Duration::minutes(10) == bar.open_time
        {
            let group = &bars[i - 2..=i];
            h.push(group.iter().map(|b| b.high).max()?.to_f64()?);
            l.push(group.iter().map(|b| b.low).min()?.to_f64()?);
            c.push(bar.close.to_f64()?);
        }
    }
    classify(bars, end, side, &h, &l, &c)
}

fn classify(
    bars: &[jiaoyi_ctrader::DailyBar],
    end: DateTime<Utc>,
    side: Side,
    h: &[f64],
    l: &[f64],
    c: &[f64],
) -> Option<(Trend, f64)> {
    let n = bars.len();
    let a = (*atr(h, l, c, 20).last()?)?;
    if a <= 0.0 {
        return None;
    }
    let last = c.len() - 1;
    let d = sign(side);
    let m5 = d * (bars[n - 1].close - bars[n - 2].close).to_f64()?;
    let m15 = d * (c[last] - c[last - 1]);
    let m30 = d * (c[last] - c[last - 2]);
    let hour = n - 1 - (end.timestamp().rem_euclid(3600) / 300) as usize;
    // ATR uses the completed trading groups, including the reopening gap.
    // Never infer momentum across a scheduled break. Require real elapsed
    // hours for the direction vote, otherwise review with the mixed profile.
    if bars[hour - 12].open_time + chrono::Duration::minutes(5 * (n - hour + 12) as i64) != end {
        return Some((Trend::Mixed, a));
    }
    let h1 = d * (bars[hour].close - bars[hour - 12].close).to_f64()?;
    let retracement = match side {
        Side::Buy => {
            h[last - 3..]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
                - c[last]
        }
        Side::Sell => c[last] - l[last - 3..].iter().copied().fold(f64::INFINITY, f64::min),
    };
    let state = if m5 > 0. && m15 > 0. && m30 > 0. && h1 > 0. && retracement <= a * 0.5 {
        Trend::Strong
    } else if (m15 < 0. && m30 < 0.) || retracement >= a || (m5 < 0. && h1 < 0.) {
        Trend::Weak
    } else {
        Trend::Mixed
    };
    Some((state, a))
}

pub(super) async fn verify(pool: &PgPool, session: &AccountSession<'_>) -> anyhow::Result<()> {
    let id = session.account().id();
    let env = match id {
        LIVE_ACCOUNT => Environment::Live,
        demo::ACCOUNT => Environment::Demo,
        _ => anyhow::bail!("unrecognised reviewed S1 account"),
    };
    ensure!(
        jiaoyi_store::account_environment(pool, id).await? == Some(env),
        "reviewed S1 account environment mismatch"
    );
    let token = jiaoyi_store::load_token(pool)
        .await?
        .context("no active service token")?;
    let grant = session
        .connection()
        .account_list(&token.access_token)
        .await?;
    ensure!(
        match env {
            Environment::Demo => crate::demo_batch::demo_grant(&grant),
            Environment::Live => sealed::live_grant(&grant),
        },
        "unverified reviewed S1 trading grant"
    );
    let t = session.trader().await?;
    sealed::verify_account(id, &t).map_err(anyhow::Error::msg)?;
    ensure!(
        t.broker_name
            .as_deref()
            .is_none_or(|n| n.to_ascii_lowercase().contains("pepperstone"))
            && session
                .asset_list()
                .await?
                .iter()
                .any(|a| a.asset_id == t.deposit_asset_id && a.name == "USD"),
        "unverified reviewed S1 login, broker or currency"
    );
    Ok(())
}

// A still-open position can outlive the account's recent fee observations.
// Retain the higher rate. Only this position's own opening fills can extend
// the window, and a missing commission is never an observed zero.
async fn observed_fee(
    pool: &PgPool,
    account: i64,
    symbol: i64,
    position: i64,
    side: Side,
    end: DateTime<Utc>,
) -> Result<Option<(f64, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT (abs(commission::numeric) / power(10::numeric, money_digits)
                    / (filled_volume::numeric / 100))::float8 AS rate,
                executed_at < $3::timestamptz - interval '30 days' AS older_open
         FROM deals WHERE account_id=$1 AND broker_symbol_id=$2 AND executed_at <= $3
           AND commission IS NOT NULL AND money_digits BETWEEN 0 AND 18 AND filled_volume>0
           AND (executed_at >= $3::timestamptz - interval '30 days'
                OR (position_id=$4 AND trade_side=$5 AND NOT is_closing
                    AND deal_status IN ('FILLED','PARTIALLY_FILLED')))
         ORDER BY rate DESC, older_open ASC LIMIT 1",
    )
    .bind(account)
    .bind(symbol)
    .bind(end)
    .bind(position)
    .bind(side.as_str().to_ascii_uppercase())
    .fetch_optional(pool)
    .await
}

async fn prepare(pool: &PgPool, session: &AccountSession<'_>, job: &Job) -> anyhow::Result<Review> {
    ensure!(
        job.ticket.account() == session.account().id() && job.ticket.instrument_matches(job.id),
        "reviewed ticket mismatch"
    );
    let list = session.cached_symbols_list().await?;
    let mut found = list.symbol.iter().filter(|s| {
        s.symbol_name
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case(job.ticket.symbol()))
    });
    ensure!(
        found
            .next()
            .is_some_and(|s| s.symbol_id == job.id && s.enabled != Some(false))
            && found.next().is_none(),
        "ambiguous broker symbol"
    );
    let contracts = session.symbols_by_id(&[job.id]).await?;
    let [s] = contracts.symbol.as_slice() else {
        anyhow::bail!("missing broker contract")
    };
    ensure!(
        s.symbol_id == job.id
            && s.lot_size == Some(job.ticket.lot_size())
            && s.digits == job.grid.digits
            && s.min_volume == Some(job.grid.min)
            && s.step_volume == Some(job.grid.step)
            && s.max_volume == job.grid.max,
        "broker contract changed"
    );
    let (fee, older_open) = observed_fee(
        pool,
        job.ticket.account(),
        job.id,
        job.ticket.position(),
        job.side,
        job.end,
    )
    .await?
    .context("no observed commission for this account and symbol")?;
    let calendar = jiaoyi_ctrader::market_hours::ContractCalendar::from_symbol(s).ok();
    let slots = review_slots(calendar.as_ref(), job.end)
        .context("no completed trading slot at review boundary")?;
    let (raw, more) = session.review_m5_bars(job.id, slots[0], job.end).await?;
    ensure!(!more, "truncated M5 history");
    let mut bars = raw
        .iter()
        .map(|b| jiaoyi_ctrader::decode_bar(b, M5))
        .collect::<Result<Vec<_>, _>>()?;
    bars.sort_by_key(|b| b.open_time);
    let (trend, atr) = if let Some(t) = session_trend(&bars, job.end, job.side, &slots) {
        t
    } else if job.ticket.account() == demo::ACCOUNT
        && job.ticket.symbol() == "USDJPY"
        && job.ticket.is_tp2()
    {
        native_bars::review(session, job, &bars, &slots).await?
    } else {
        anyhow::bail!(
            "incomplete or invalid closed M5 history ({} bars, {} scheduled slots)",
            bars.len(),
            slots.len()
        );
    };
    // Keep the bounded broker history read outside the quote loop. Neither a
    // rejected receipt nor the absence of a working order proves zero fills.
    let recovered = if let Some(order) = job.cancelled_order {
        let (orders, deals) = tokio::time::timeout(
            Duration::from_secs(5),
            session.authority_history(job.ticket.position()),
        )
        .await??;
        Some(
            match order.rejected_deal {
                None => job
                    .ticket
                    .after_zero_fill_cancel(order.order, job.id, &orders, &deals),
                Some(deal) => {
                    job.ticket
                        .after_rejected_deal(order.order, deal, job.id, &orders, &deals)
                }
            }
            .context("TP1 cancellation lacks broker zero-fill proof")?,
        )
    } else {
        None
    };
    Ok(Review {
        // cTrader distance type 1 (points) is the protocol default.
        // Percentage distances need different units. Do not guess a conversion.
        min_tp_points: s
            .tp_distance
            .filter(|&n| n == 0 || s.distance_set_in.unwrap_or(1) == 1),
        recovered,
        trend,
        atr,
        fee,
        fee_source: if older_open {
            "position_open"
        } else {
            "recent_30d"
        },
    })
}

/// One connection-bound, bounded producer. No worker issues orders.
pub(in crate::trading) async fn worker(
    pool: &PgPool,
    session: &AccountSession<'_>,
    mut jobs: mpsc::Receiver<Job>,
) {
    let mut verified = None;
    while let Some(job) = jobs.recv().await {
        if job.reply.is_closed() {
            continue;
        }
        let result = async {
            if verified != Some(job.end) {
                verify(pool, session).await?;
                verified = Some(job.end);
            }
            prepare(pool, session, &job).await
        }
        .await;
        let _ = job.reply.send(result);
    }
    std::future::pending::<()>().await
}

/// Start ahead of the executable price. A continuous watch can tighten a
/// target on weakening, extend on strengthening, or keep it fixed. A reached
/// target never moves away. After a missed window, start afresh.
fn price(
    side: Side,
    floor: f64,
    exit: f64,
    distance: f64,
    digits: i32,
    trend: Trend,
    previous: Option<(Trend, f64)>,
) -> Option<f64> {
    if !(0..=5).contains(&digits)
        || ![floor, exit, distance]
            .iter()
            .all(|v| v.is_finite() && *v > 0.)
    {
        return None;
    }
    let d = sign(side);
    let scale = 10f64.powi(digits);
    let next = d * ((d * floor).max(d * exit + distance) * scale - 1e-8).ceil() / scale;
    let first = match previous {
        Some((old, p)) if old == trend || d * (exit - p) >= 0. => p,
        Some((old, p)) if trend.parameters().0 < old.parameters().0 => d * (d * next).min(d * p),
        Some((_, p)) => d * (d * next).max(d * p),
        None if d * (next - exit) > 0. => next,
        None => return None,
    };
    (first.is_finite() && first > 0.).then_some(first)
}

pub(super) async fn refresh(
    ctx: &Ctx<'_, '_>,
    d: &mut Decisions<'_>,
    sym: &Sym,
    o: &mut Own,
    desk: &Desk,
) {
    let (Some(w), Some(grid), Some(stop), Some(charges)) =
        (&mut o.review, sym.limits, o.stop, o.charges)
    else {
        return;
    };
    let now = Utc::now();
    let end = DateTime::from_timestamp(now.timestamp().div_euclid(300) * 300, 0).unwrap();
    let name = Some(sym.name.as_str());
    let second = w.ticket.is_tp2();
    let kind = if second {
        "s1_tp2_review"
    } else {
        "s1_tp1_review"
    };
    let label = if second { "TP2" } else { "TP1" };
    if w.requested != Some(end) {
        o.tp1 = None;
        w.prepared = None;
        w.native = None;
        let (reply, rx) = oneshot::channel();
        if desk
            .jobs
            .try_send(Job {
                id: sym.id,
                ticket: w.ticket.clone(),
                side: o.side,
                grid,
                end,
                cancelled_order: w.cancelled_order,
                reply,
            })
            .is_err()
        {
            return;
        }
        w.pending = Some(rx);
        w.requested = Some(end);
    }
    if o.tp1.is_some() {
        return;
    }
    if let Some(rx) = &mut w.pending {
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(_) => Err(anyhow::anyhow!("review channel closed")),
        };
        w.pending = None;
        match result {
            Ok(r) => w.prepared = Some(r),
            Err(e) => {
                let state = if w.cancelled_order.is_some() {
                    "cancelled"
                } else {
                    "held"
                };
                desk.publish(o, state);
                d.note(
                    name,
                    kind,
                    &format!("position {} review unavailable: {e}", o.position_id),
                    json!({"position_id":o.position_id,"reviewed_at":end}),
                )
                .await;
                return;
            }
        }
    }
    let Some(r) = &w.prepared else {
        return;
    };
    let Some(q) = ctx
        .session
        .connection()
        .broker_dated_quote_snapshot(desk.account, sym.id)
    else {
        return;
    };
    let fresh = |(p, t): (f64, DateTime<Utc>)| {
        p.is_finite()
            && p > 0.
            && t >= end
            && t <= now
            && (now - t).to_std().is_ok_and(|age| age <= MAX_QUOTE_AGE)
    };
    let Some((b, a)) = q
        .bid
        .zip(q.ask)
        .filter(|(b, a)| fresh(*b) && fresh(*a) && b.0 <= a.0)
    else {
        return;
    };
    let exit = if o.side == Side::Buy { b.0 } else { a.0 };
    let (factor, fraction) = r.trend.parameters();
    let weight = if matches!(w.ticket.symbol(), "NatGas" | "SpotCrude") {
        2.
    } else {
        1.
    };
    let prior = w
        .last
        .filter(|(at, _, _)| *at + chrono::Duration::minutes(5) == end)
        .map(|(_, old, p)| (old, p));
    let distance = weight * factor * r.atr;
    // A residual needs a fresh move beyond BOTH the actual TP1 fill and
    // the executable quote. The existing continuous-review rule still
    // honours an already reached target before considering extensions.
    let floor = if second {
        w.ticket.floor() + sign(o.side) * distance
    } else {
        w.ticket.floor()
    };
    let fraction = if second { 1. } else { fraction };
    let Some(first) = price(o.side, floor, exit, distance, grid.digits, r.trend, prior) else {
        return;
    };
    let mut detail = json!({"position_id":o.position_id,"reviewed_at":end,"trend":format!("{:?}",r.trend),
        "atr15":r.atr,"requested_fraction":fraction,"fee_per_unit":r.fee,"fee_source":r.fee_source,"stop":stop,
        "exit_quote":exit,"broker_tp":o.broker_tp});
    detail[if second { "tp2" } else { "tp1" }] = json!(first);
    if second {
        detail["tp1_fill"] = json!(w.ticket.floor());
    }
    if w.cancelled_order.is_some() != r.recovered.is_some() {
        return;
    }
    o.tp1 = r.recovered.as_ref().unwrap_or(&w.ticket).plan(
        &o.entry_key,
        grid,
        first,
        stop,
        fraction,
        end,
        r.fee,
        charges,
    );
    if w.state == native::State::Split {
        // Keep reviewing a partial only inside our verified final target.
        o.tp1 = o
            .tp1
            .take()
            .and_then(|part| part.with_verified_final(o.side, o.broker_tp?));
    } else if w.state == native::State::Absent {
        if let Some(mode) = desk.native.get(&o.position_id) {
            w.native = o
                .tp1
                .as_ref()
                .and_then(|p| mode.prepare(p, stop, r.min_tp_points, o.side, distance));
            detail["native_candidate"] = json!(w.native.as_ref().map(|n| n.price()));
            if w.native.is_none() {
                tracing::warn!(account=desk.account,symbol=%sym.name,
                    "native TP held: verify exit size, tick, terminal distance and broker contract");
            }
        }
    }
    let reason = if let Some(part) = &o.tp1 {
        w.last = Some((end, r.trend, first));
        format!(
            "position {} {:?} {label} {} volume {} fee_source={}",
            o.position_id, r.trend, first, part.volume, r.fee_source
        )
    } else {
        format!(
            "position {} no legal covered {label} size within cap",
            o.position_id
        )
    };
    w.prepared = None;
    desk.publish(o, if o.tp1.is_some() { "reviewed" } else { "held" });
    detail[if second { "tp2_volume" } else { "tp1_volume" }] =
        json!(o.tp1.as_ref().map(|p| p.volume));
    d.note(name, kind, &reason, detail).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_ctrader::DailyBar;
    use Trend::{Mixed, Strong, Weak};

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn rejected_deal_reference_requires_the_original_matching_payload(pool: PgPool) {
        use jiaoyi_ctrader::messages as pb;
        use prost::Message;
        for n in 1..=4i64 {
            let raw = pb::ProtoOaExecutionEvent {
                ctid_trader_account_id: LIVE_ACCOUNT,
                execution_type: pb::ProtoOaExecutionType::OrderCancelled as i32,
                order: Some(pb::ProtoOaOrder {
                    order_id: 81,
                    position_id: Some(n),
                    closing_order: Some(true),
                    order_type: pb::ProtoOaOrderType::Market as i32,
                    order_status: pb::ProtoOaOrderStatus::OrderStatusCancelled as i32,
                    executed_volume: Some(0),
                    trade_data: pb::ProtoOaTradeData {
                        symbol_id: 10027,
                        trade_side: 1,
                        volume: 900,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                deal: Some(pb::ProtoOaDeal {
                    deal_id: 18,
                    order_id: 81,
                    position_id: n,
                    symbol_id: 10027,
                    trade_side: 1,
                    volume: 900,
                    filled_volume: if n == 2 { 1 } else { 0 },
                    deal_status: if n == 3 {
                        pb::ProtoOaDealStatus::Filled as i32
                    } else {
                        pb::ProtoOaDealStatus::Rejected as i32
                    },
                    ..Default::default()
                }),
                ..Default::default()
            }
            .encode_to_vec();
            sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,volume,max_risk)
                VALUES ($1,'s1-tp1:s1:'||$2::bigint,'msg'||$2::bigint,'close',$2,900,0)").bind(LIVE_ACCOUNT).bind(n).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO strategy1_fills(account_id,entry_key,label,prereg_hash,kind,symbol,position_id,side,outcome,sent_at,detail)
                VALUES ($1,'s1-tp1:s1:'||$2::bigint,'jiaoyi-s1','test','tp1','ETHUSD',$2,'sell','rejected',now(),
                    jsonb_build_object('open_entry_key','s1:'||$2::bigint,'client_msg_id','msg'||$2::bigint))").bind(LIVE_ACCOUNT).bind(n).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,position_id,order_id,payload_type,kind,deal_id,volume,symbol_id,side,price,raw,received_at)
                VALUES ($1,'s1-tp1:s1:'||$2::bigint,'msg'||$2::bigint,$2,81,2126,'ORDER_CANCELLED',18,0,10027,'buy',100.,$3,now())")
                .bind(LIVE_ACCOUNT).bind(n).bind(if n==4 {vec![]}else{raw}).execute(&pool).await.unwrap();
        }
        let rows = close_history(&pool, LIVE_ACCOUNT, &[1, 2, 3, 4], &[])
            .await
            .unwrap();
        assert_eq!(
            cancellation_check(&rows[&1], "s1:1", 900),
            Ok(Cancellation {
                order: 81,
                rejected_deal: Some(18)
            })
        );
        for n in 2..=4 {
            assert_eq!(
                cancellation_check(&rows[&n], &format!("s1:{n}"), 900),
                Err("unverified_cancelled_deal")
            );
        }
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn late_deals_and_second_intent_end_cancellation_eligibility(pool: PgPool) {
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,volume,max_risk)
            SELECT $1,'s1-tp1:s1:'||n,'msg'||n,'close',n,100,0 FROM generate_series(1,7) n")
            .bind(LIVE_ACCOUNT).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy1_fills(account_id,entry_key,label,prereg_hash,kind,symbol,position_id,side,outcome,sent_at,volume,detail)
            SELECT $1,'s1-tp1:s1:'||n,'jiaoyi-s1','test','tp1','ETHUSD',n,'sell',
                   CASE n WHEN 2 THEN 'filled' WHEN 3 THEN 'partly_filled' ELSE 'rejected' END,
                   now(),CASE n WHEN 2 THEN 100 WHEN 3 THEN 30 END,
                   jsonb_build_object('open_entry_key','s1:'||n,'client_msg_id','msg'||n)
            FROM generate_series(1,5) n").bind(LIVE_ACCOUNT).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,position_id,order_id,payload_type,kind,raw,received_at)
            SELECT $1,'s1-tp1:s1:'||n,'msg'||n,n,100+n,1,
                 CASE n WHEN 2 THEN 'ORDER_FILLED' WHEN 4 THEN 'ORDER_REJECTED'
                        WHEN 6 THEN 'REFUSED_BEFORE_SEND' ELSE 'ORDER_CANCELLED' END,''::bytea,now()
            FROM generate_series(1,6) n").bind(LIVE_ACCOUNT).execute(&pool).await.unwrap();
        let rows = close_history(&pool, LIVE_ACCOUNT, &[1, 2, 3, 4, 5, 6, 7], &[])
            .await
            .unwrap();
        for (id, state) in [
            (1, "cancelled"),
            (2, "filled"),
            (3, "partial"),
            (4, "rejected"),
            (6, "unsent"),
            (7, "uncertain"),
        ] {
            assert_eq!(close_state(&rows[&id][0]), state);
        }
        assert_eq!(cancellation(&rows[&1], "s1:1", 100), Some(101));
        assert_eq!(
            cancellation_check(&rows[&1], "s1:1", 99),
            Err("close_size_changed")
        );
        assert_eq!(
            cancellation_check(&rows[&1], "other", 100),
            Err("unmatched_close_receipt")
        );
        assert_eq!(cancellation(&rows[&1], "s1:1", 99), None);
        assert_eq!(cancellation(&rows[&3], "s1:3", 100), None);
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,position_id,order_id,payload_type,kind,deal_id,volume,raw,received_at)
            VALUES($1,'s1-tp1:s1:1','msg1',1,101,1,'ORDER_PARTIAL_FILL',14,20,''::bytea,now())")
            .bind(LIVE_ACCOUNT).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,volume,max_risk)
            VALUES($1,'s1-tp1-recovery:s1:5','again','close',5,100,0)")
            .bind(LIVE_ACCOUNT).execute(&pool).await.unwrap();
        let rows = close_history(&pool, LIVE_ACCOUNT, &[1, 5], &[])
            .await
            .unwrap();
        assert_eq!(close_state(&rows[&1][0]), "partial");
        assert_eq!(
            cancellation_check(&rows[&1], "s1:1", 100),
            Err("conflicting_close_events")
        );
        assert_eq!(
            cancellation_check(&rows[&5], "s1:5", 100),
            Err("expected_one_close")
        );
        assert_eq!(cancellation(&rows[&1], "s1:1", 100), None);
        assert_eq!(cancellation(&rows[&5], "s1:5", 100), None);
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn cancelled_order_explains_conflicts_without_releasing_the_hold(pool: PgPool) {
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,volume,max_risk)
            SELECT $1,'s1-tp1:s1:'||n,'msg'||n,'close',n,100,0 FROM generate_series(1,6) n")
            .bind(LIVE_ACCOUNT).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy1_fills(account_id,entry_key,label,prereg_hash,kind,symbol,position_id,side,outcome,sent_at,detail)
            SELECT $1,'s1-tp1:s1:'||n,'jiaoyi-s1','test','tp1','ETHUSD',n,'sell','rejected',now(),
                   jsonb_build_object('open_entry_key','s1:'||n,'client_msg_id','msg'||n)
            FROM generate_series(1,6) n").bind(LIVE_ACCOUNT).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,position_id,order_id,payload_type,kind,deal_id,volume,raw,received_at)
            SELECT $1,'s1-tp1:s1:'||n,'msg'||n,n,100+n,1,'ORDER_CANCELLED',NULL,NULL,''::bytea,now()
            FROM generate_series(1,6) n UNION ALL
            SELECT $1,'s1-tp1:s1:'||n,CASE WHEN n=2 THEN NULL ELSE 'msg'||n END,
                CASE WHEN n=3 THEN 42 END,100+n,1,
                CASE WHEN n=4 THEN 'ORDER_REPLACED' ELSE 'ORDER_ACCEPTED' END,
                CASE WHEN n>=5 THEN 17 END,CASE WHEN n=6 THEN 20 ELSE 0 END,''::bytea,now()
            FROM generate_series(1,6) n").bind(LIVE_ACCOUNT).execute(&pool).await.unwrap();
        let rows = close_history(&pool, LIVE_ACCOUNT, &[1, 2, 3, 4, 5, 6], &[])
            .await
            .unwrap();
        for (id, reason) in [
            (1, ""),
            (2, "message_mismatch"),
            (3, "position_mismatch"),
            (4, "unexpected_event"),
            (5, "deal_present"),
            (6, "deal_present,nonzero_volume"),
        ] {
            let history = &rows[&id];
            assert_eq!(history[0].get::<&str, _>("close_conflicts"), reason);
            assert_eq!(
                cancellation(history, &format!("s1:{id}"), 100),
                (id == 1).then_some(101)
            );
        }
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn only_correlated_complete_tp1_deals_can_release_a_remainder(pool: PgPool) {
        let id = demo::ACCOUNT;
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,volume,max_risk)
            SELECT $1,'s1-tp1:s1:'||n,'msg'||n,'close',n,300,0 FROM generate_series(1,9) n")
            .bind(id).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy1_fills(account_id,entry_key,label,prereg_hash,kind,symbol,position_id,side,outcome,sent_at,answered_at,fill_price,volume,detail)
            SELECT $1,'s1-tp1:s1:'||n,'jiaoyi-s1','test','tp1','USDJPY',n,'buy',
                   CASE WHEN n=2 THEN 'unconfirmed' ELSE 'filled' END,now(),now(),102.,300,
                   jsonb_build_object('open_entry_key','s1:'||n,'client_msg_id','msg'||n)
            FROM generate_series(1,9) n").bind(id).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,position_id,symbol_id,order_id,payload_type,kind,deal_id,side,price,volume,raw,received_at)
            SELECT $1,'s1-tp1:s1:'||n,'msg'||n,n,10,100+n,2126,'ORDER_PARTIAL_FILL',10*n,'sell',100.,100,''::bytea,now()
            FROM generate_series(1,9) n
            UNION ALL
            SELECT $1,'s1-tp1:s1:'||n,CASE n WHEN 3 THEN 'other' ELSE 'msg'||n END,
                   n,10,100+n,2126,'ORDER_FILLED',10*n+1,CASE n WHEN 4 THEN 'buy' ELSE 'sell' END,
                   CASE n WHEN 5 THEN 100. ELSE 103. END,CASE n WHEN 6 THEN 199 ELSE 200 END,''::bytea,now()
            FROM generate_series(1,8) n").bind(id).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,position_id,order_id,payload_type,kind,raw,received_at)
            VALUES ($1,'s1-tp1:s1:7','msg7',7,107,2126,'ORDER_CANCELLED',''::bytea,now())")
            .bind(id).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,volume,max_risk)
            VALUES ($1,'another','pending','close',8,100,0)")
            .bind(id).execute(&pool).await.unwrap();
        let rows = close_history(&pool, id, &(1..=9).collect::<Vec<_>>(), &[])
            .await
            .unwrap();
        for n in 1..=9 {
            assert_eq!(
                settled_partial(&rows[&n], &format!("s1:{n}"), 10, Side::Buy, 300),
                n == 1,
                "case {n}"
            );
        }
        assert!(!settled_partial(&rows[&1], "s1:1", 10, Side::Sell, 300));
        assert!(!settled_partial(&rows[&1], "s1:1", 11, Side::Buy, 300));
        assert!(!settled_partial(&rows[&1], "s1:1", 10, Side::Buy, 200));
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn close_history_preserves_uncertainty_and_only_links_proven_first_fills(pool: PgPool) {
        let account = demo::ACCOUNT;
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,symbol_id,side,volume,max_risk)
            SELECT $1, 's1:'||n, 'open','open',NULL,10,'sell',900,0 FROM generate_series(1,5) n
            UNION ALL SELECT $1, 's1-tp1:s1:'||n, 'close','close',n,NULL,NULL,300,0 FROM generate_series(1,5) n")
            .bind(account).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy1_fills(account_id,entry_key,label,prereg_hash,kind,symbol,position_id,side,outcome,sent_at,answered_at,fill_price,volume,detail)
            SELECT $1,'s1-tp1:s1:'||n,'jiaoyi-s1','test','tp1','EURUSD',n,'sell',
                   CASE WHEN n=2 THEN 'unconfirmed' ELSE 'filled' END,now(),now(),1.10,
                   CASE WHEN n=3 THEN 200 ELSE 300 END, jsonb_build_object('open_entry_key','s1:'||n)
            FROM generate_series(1,4) n")
            .bind(account).execute(&pool).await.unwrap();
        let ids = [1, 2, 3, 4, 5];
        let history = close_history(&pool, account, &ids, &[1, 2, 3, 5])
            .await
            .unwrap();
        assert_eq!(history.len(), 5);
        for id in ids {
            let key = history[&id][0].get::<Option<&str>, _>("open_key");
            assert_eq!(key, (id == 1).then_some("s1:1"));
        }
        assert!(close_history(&pool, LIVE_ACCOUNT, &ids, &[])
            .await
            .unwrap()
            .is_empty());
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,volume,max_risk)
            VALUES ($1,'s1-tp2:s1:1','uncertain','close',1,600,0)")
            .bind(account).execute(&pool).await.unwrap();
        let after = close_history(&pool, account, &ids, &[1]).await.unwrap();
        assert_eq!(after[&1].len(), 2);
        assert!(after[&1]
            .iter()
            .any(|r| r.get::<&str, _>("close_key") == "s1-tp2:s1:1"));
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn only_own_opening_fills_extend_observed_fees(pool: PgPool) {
        let end = "2024-05-01T10:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let fee = |symbol| observed_fee(&pool, demo::ACCOUNT, symbol, 42, Side::Sell, end);
        sqlx::query(
            "INSERT INTO deals(account_id,deal_id,order_id,position_id,broker_symbol_id,
                volume,filled_volume,trade_side,deal_status,created_at,executed_at,
                commission,money_digits,is_closing,raw,fetched_at)
             SELECT $1::bigint+other,id,id,pos,sym,10000,vol,side,status,
                    $2::timestamptz - age * interval '1 day',
                    $2::timestamptz - age * interval '1 day',cost,digits,closing,'',$2
             FROM (VALUES
                ( 1,0,42,1,10000,'SELL','FILLED',45,NULL,2,false),
                ( 2,1,42,1,10000,'SELL','FILLED',45,-99,2,false),
                ( 3,0,41,1,10000,'SELL','FILLED',45,-99,2,false),
                ( 4,0,42,1,10000,'BUY', 'FILLED',45,-99,2,false),
                ( 5,0,42,1,10000,'SELL','FILLED',45,-99,2,true),
                ( 6,0,42,1,10000,'SELL','REJECTED',45,-99,2,false),
                ( 7,0,42,1,10000,'SELL','FILLED',-1,-99,2,false),
                ( 8,0,42,1,    0,'SELL','FILLED',45,-99,2,false),
                ( 9,0,42,1,10000,'SELL','FILLED',45,-99,NULL,false),
                (10,0,42,2,10000,'SELL','FILLED',45,-25,2,false),
                (11,0,42,3, 5000,'SELL','PARTIALLY_FILLED',45,-25,2,false),
                (12,0,41,3,10000,'BUY', 'FILLED', 1,-30,2,true),
                (13,0,42,4,10000,'SELL','FILLED',45,-25,2,false),
                (14,0,41,4,10000,'BUY', 'FILLED',30,-50,2,true),
                (15,0,42,5,10000,'SELL','FILLED',45,0,2,false)
             ) AS f(id,other,pos,sym,vol,side,status,age,cost,digits,closing)",
        )
        .bind(demo::ACCOUNT)
        .bind(end)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(fee(1).await.unwrap(), None);
        assert_eq!(fee(2).await.unwrap(), Some((0.0025, true)));
        assert_eq!(
            observed_fee(&pool, LIVE_ACCOUNT, 2, 42, Side::Sell, end)
                .await
                .unwrap(),
            None
        );
        assert_eq!(fee(3).await.unwrap(), Some((0.005, true)));
        assert_eq!(fee(4).await.unwrap(), Some((0.005, false)));
        assert_eq!(fee(5).await.unwrap(), Some((0.0, true)));
    }

    #[test]
    fn require_exact_environment_and_usd_account() {
        assert_eq!(
            selected(Environment::Live, LIVE_ACCOUNT, Some("USD")),
            Some(LIVE_VAR)
        );
        assert_eq!(
            selected(Environment::Demo, demo::ACCOUNT, Some("USD")),
            Some(DEMO_VAR)
        );
        for (env, account, currency) in [
            (Environment::Demo, LIVE_ACCOUNT, Some("USD")),
            (Environment::Live, LIVE_ACCOUNT + 1, Some("USD")),
            (Environment::Live, LIVE_ACCOUNT, Some("SGD")),
            (Environment::Live, LIVE_ACCOUNT, None),
            (Environment::Live, demo::ACCOUNT, Some("USD")),
            (Environment::Demo, demo::ACCOUNT + 1, Some("USD")),
            (Environment::Demo, demo::ACCOUNT, Some("EUR")),
            (Environment::Demo, demo::ACCOUNT, None),
        ] {
            assert!(selected(env, account, currency).is_none());
        }
    }

    #[test]
    fn start_beyond_an_earlier_touch_and_round_outwards() {
        let start = |side, floor, exit| price(side, floor, exit, 0.125, 2, Mixed, None);
        assert_eq!(start(Side::Buy, 101., 102.), Some(102.13));
        assert_eq!(start(Side::Sell, 99., 98.), Some(97.87));
        assert_eq!(start(Side::Buy, 105., 102.), Some(105.));
        assert_eq!(start(Side::Sell, 95., 98.), Some(95.));
        assert_eq!(start(Side::Sell, 95., f64::NAN), None);
    }

    #[test]
    fn trend_changes_do_not_chase_a_cross_or_push_out_on_weakness() {
        let review = |exit, old, new: Trend| {
            price(
                Side::Buy,
                100.,
                exit,
                new.parameters().0,
                2,
                new,
                Some((old, 102.)),
            )
        };
        assert_eq!(review(101.9, Strong, Strong), Some(102.));
        assert_eq!(review(101.9, Strong, Weak), Some(102.));
        assert_eq!(review(101., Strong, Weak), Some(101.25));
        assert_eq!(review(101.9, Mixed, Strong), Some(102.9));
        assert_eq!(review(102., Mixed, Strong), Some(102.));
        assert_eq!(
            price(Side::Sell, 100., 98.5, 0.25, 2, Weak, Some((Strong, 98.))),
            Some(98.25)
        );
        assert_eq!(
            price(Side::Sell, 100., 97.5, 1., 2, Strong, Some((Weak, 98.))),
            Some(98.)
        );
    }

    #[test]
    fn scheduled_break_extends_only_the_history_and_never_synthesizes_open_bars() {
        use jiaoyi_ctrader::{
            market_hours::ContractCalendar,
            messages::{ProtoOaInterval, ProtoOaSymbol},
        };
        let end = "2025-01-06T23:05:00Z".parse::<DateTime<Utc>>().unwrap();
        let monday = 86400;
        let c = ContractCalendar::from_symbol(&ProtoOaSymbol {
            symbol_id: 42,
            schedule_time_zone: Some("UTC".into()),
            schedule: vec![
                ProtoOaInterval {
                    start_second: 0,
                    end_second: monday + 22 * 3600,
                },
                ProtoOaInterval {
                    start_second: monday + 23 * 3600,
                    end_second: 7 * 86400,
                },
            ],
            ..Default::default()
        })
        .unwrap();
        let slots = review_slots(Some(&c), end).unwrap();
        assert_eq!(slots[0], end - chrono::Duration::hours(7));
        assert!(review_slots(Some(&c), end - chrono::Duration::minutes(5)).is_none());
        let mut bars: Vec<_> = slots
            .iter()
            .enumerate()
            .map(|(i, &open_time)| {
                let x = i as i64 + 100;
                DailyBar {
                    open_time,
                    date: open_time.date_naive(),
                    tick_volume: 10,
                    open: x.into(),
                    low: x.into(),
                    high: (x + 1).into(),
                    close: (x + 1).into(),
                }
            })
            .collect();
        assert_eq!(
            session_trend(&bars, end, Side::Buy, &slots),
            Some((Mixed, 3.))
        );
        assert!(trend(&bars, end, Side::Buy).is_none());
        assert!(session_trend(&bars[..71], end, Side::Buy, &slots).is_none());
        bars.remove(35);
        assert!(session_trend(&bars, end, Side::Buy, &slots).is_none());
        bars.insert(35, bars[34].clone());
        assert!(session_trend(&bars, end, Side::Buy, &slots).is_none());
    }

    #[test]
    fn align_completed_m5_m15_and_h1_or_wait_for_history() {
        let end = "2025-01-06T14:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut bars: Vec<_> = (0..72)
            .map(|i| {
                let open_time = end - chrono::Duration::minutes(5 * (72 - i));
                DailyBar {
                    open_time,
                    date: open_time.date_naive(),
                    tick_volume: 20,
                    open: (100 + i).into(),
                    low: (100 + i).into(),
                    high: (101 + i).into(),
                    close: (101 + i).into(),
                }
            })
            .collect();
        assert_eq!(trend(&bars, end, Side::Buy), Some((Strong, 3.)));
        assert_eq!(trend(&bars, end, Side::Sell), Some((Weak, 3.)));
        assert_eq!(
            trend(&bars[..71], end - chrono::Duration::minutes(5), Side::Buy),
            Some((Strong, 3.))
        );
        assert_eq!(trend(&bars[10..], end, Side::Buy), None);
        assert_eq!(
            trend(&bars, end - chrono::Duration::minutes(5), Side::Buy),
            None
        );
        bars[71].close = bars[71].open;
        assert_eq!(trend(&bars, end, Side::Buy), Some((Mixed, 3.)));
        bars[71].low = bars[71].high;
        assert_eq!(trend(&bars, end, Side::Buy), None);
        bars[71].low = bars[71].open;
        bars.remove(15);
        assert_eq!(trend(&bars, end, Side::Buy), None);
    }
}
