//! Restore only a missing broker terminal. A cTrader SLTP command replaces
//! both protections. All writes stay in the account actor and use the native
//! gate, including its fresh book, linked orders and durable one-shot key.
use super::*;
use anyhow::{ensure, Context};
use gate::reviewed::{NativeTarget, OpeningTarget};
use tokio::sync::mpsc;

fn terminal(open: &Opening, target: &OpeningTarget) -> Option<(f64, bool)> {
    let grid = target.limits;
    let stop = open.stop_distance.filter(|d| *d > 0)?;
    if open.native.is_some()
        || open.symbol_id != Some(target.symbol_id)
        || open.side.as_deref() != Some(target.side.as_str())
        || !target
            .open_key
            .starts_with(&format!("s1:{}:{}:", target.account_id, target.symbol_id))
        || !(0..=5).contains(&grid.digits)
        || grid.min <= 0
        || grid.step <= 0
        || target.volume < grid.min
        || target.volume % grid.step != 0
        || grid.max.is_some_and(|v| target.volume > v)
    {
        return None;
    }
    let tick = 10_i64.pow((5 - grid.digits) as u32);
    if stop % tick != 0 {
        return None;
    }
    let plan = match &open.plan {
        // A pre-upgrade opening without a plan uses the original stop distance.
        // Never infer R from a tightened stop or from today's ATR.
        None => Targets::Automatic
            .plan(stop, target.volume, grid, target.side, Some(target.entry))
            .ok()?,
        Some(raw) => serde_json::from_value::<Plan>(raw.clone()).ok()?,
    };
    if plan.digits != grid.digits
        || open.volume != Some(plan.volume)
        || plan.volume < grid.min
        || plan.volume % grid.step != 0
        || grid.max.is_some_and(|v| plan.volume > v)
        || plan.first_e5 % tick != 0
        || plan.broker_e5 % tick != 0
        || match plan.partial {
            Some(v) => {
                v < grid.min
                    || v % grid.step != 0
                    || v > plan.volume - grid.min
                    || plan.first_e5 >= plan.broker_e5
            }
            None => plan.first_e5 != plan.broker_e5,
        }
    {
        return None;
    }
    // A smaller book is only a candidate. Both preparation and the writer
    // must establish that this exact partial actually settled.
    let remaining = if open.attempted {
        plan.volume.checked_sub(plan.partial?)?
    } else {
        plan.volume
    };
    if remaining != target.volume {
        return None;
    }
    let (_, terminal) = plan.prices(target.side, Some(target.entry))?;
    Some((terminal, plan.partial.is_some()))
}

pub(super) fn candidate(
    account_id: i64,
    o: &Own,
    limits: VolumeLimits,
    open: &Opening,
) -> Option<OpeningTarget> {
    let mut target = OpeningTarget {
        account_id,
        symbol_id: o.symbol_id,
        position_id: o.position_id,
        open_key: o.entry_key.clone(),
        side: o.side,
        volume: o.volume,
        entry: o.entry?,
        stop: o.stop?,
        limits,
        terminal: 0.,
        split: false,
    };
    (target.terminal, target.split) = terminal(open, &target)?;
    Some(target)
}

// Called at the writer gate, after checking authority and the fresh broker book.
// A lost close reply or an earlier TP attempt must never generate another action.
pub(in crate::trading) async fn confirm(pool: &PgPool, t: &OpeningTarget) -> anyhow::Result<()> {
    let rows = opening_plans(pool, t.account_id, std::slice::from_ref(&t.open_key), true)
        .await
        .context("opening check unavailable")?;
    let open = rows.get(&t.open_key).context("missing owned opening")?;
    ensure!(
        terminal(open, t) == Some((t.terminal, t.split)),
        "S1 original target or volume changed"
    );
    if open.attempted {
        let closed = open.volume.context("missing S1 opening size")? - t.volume;
        let history =
            reviewed::close_history(pool, t.account_id, &[t.position_id], &[t.position_id])
                .await
                .context("S1 TP1 receipt check unavailable")?;
        let rows = history
            .get(&t.position_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        ensure!(
            reviewed::settled_partial(rows, &t.open_key, t.symbol_id, t.side, closed),
            "S1 TP1 fill or remainder unverified"
        );
        return Ok(());
    }
    let conflict: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM trading_intents
        WHERE account_id=$1 AND position_id=$2 AND kind='close')",
    )
    .bind(t.account_id)
    .bind(t.position_id)
    .fetch_one(pool)
    .await
    .context("close check unavailable")?;
    ensure!(!conflict, "S1 close already attempted");
    Ok(())
}

type Prepared = (OpeningTarget, anyhow::Result<NativeTarget>);
pub(crate) struct Queue {
    send: mpsc::Sender<(String, OpeningTarget)>,
    pub(crate) ready: mpsc::Receiver<Prepared>,
    next: HashMap<i64, tokio::time::Instant>,
}

pub(crate) fn queue<'a>(
    pool: &'a PgPool,
    session: &'a AccountSession<'_>,
) -> (Queue, impl std::future::Future<Output = ()> + 'a) {
    let (send, mut jobs) = mpsc::channel::<(String, OpeningTarget)>(4);
    let (answers, ready) = mpsc::channel(1);
    let worker = async move {
        while let Some((symbol, t)) = jobs.recv().await {
            let prepared =
                tokio::time::timeout(Duration::from_secs(10), prepare(pool, session, &symbol, &t))
                    .await
                    .context("TP contract check timed out")
                    .and_then(|r| r);
            if answers.send((t, prepared)).await.is_err() {
                break;
            }
        }
    };
    (
        Queue {
            send,
            ready,
            next: HashMap::new(),
        },
        worker,
    )
}

impl Queue {
    // Never make broker history or contract requests on the quote loop.
    // Only eligible omissions with a fresh broker quote enter the bounded queue.
    pub(in crate::trading) fn poll(
        &mut self,
        ctx: &Ctx<'_, '_>,
        syms: &HashMap<i64, Sym>,
        book: &Book,
    ) {
        self.poll_targets(ctx.session, &book.repairs, |id| {
            syms.get(&id).map(|s| s.name.clone())
        });
    }

    pub(crate) fn poll_targets(
        &mut self,
        session: &AccountSession<'_>,
        targets: &HashMap<i64, OpeningTarget>,
        name: impl Fn(i64) -> Option<String>,
    ) {
        self.next.retain(|id, _| targets.contains_key(id));
        let now = tokio::time::Instant::now();
        for (id, t) in targets {
            if self.next.get(id).is_some_and(|n| now < *n) {
                continue;
            }
            let Some(sym) = name(t.symbol_id) else {
                continue;
            };
            let quote = session
                .connection()
                .broker_dated_quote_snapshot(t.account_id, t.symbol_id);
            if !quote
                .and_then(|q| q.bid.zip(q.ask))
                .is_some_and(|(bid, ask)| {
                    let at = Utc::now();
                    bid.0 <= ask.0
                        && fast_monitor::quote_is_fresh(Some(bid.1), at)
                        && fast_monitor::quote_is_fresh(Some(ask.1), at)
                })
            {
                continue;
            }
            if self.send.try_send((sym, t.clone())).is_err() {
                break;
            }
            self.next.insert(*id, now + Duration::from_secs(30));
        }
    }
}

async fn prepare(
    pool: &PgPool,
    session: &AccountSession<'_>,
    symbol: &str,
    t: &OpeningTarget,
) -> anyhow::Result<NativeTarget> {
    ensure!(session.account().id() == t.account_id, "TP account changed");
    if t.open_key.starts_with("s3:") {
        crate::strategy3::protection::confirm(pool, t).await?;
    } else {
        confirm(pool, t).await?;
    }
    reviewed::verify(pool, session)
        .await
        .context("account authority unverified")?;
    let list = session
        .cached_symbols_list()
        .await
        .context("symbol list unavailable")?;
    let mut found = list
        .symbol
        .iter()
        .filter(|s| s.symbol_name.as_deref() == Some(symbol));
    ensure!(
        found
            .next()
            .is_some_and(|s| s.symbol_id == t.symbol_id && s.enabled != Some(false))
            && found.next().is_none(),
        "ambiguous TP symbol"
    );
    let contracts = session
        .symbols_by_id(&[t.symbol_id])
        .await
        .context("contract unavailable")?;
    let [s] = contracts.symbol.as_slice() else {
        anyhow::bail!("missing TP contract")
    };
    let grid = t.limits;
    ensure!(
        s.symbol_id == t.symbol_id
            && s.digits == grid.digits
            && s.min_volume == Some(grid.min)
            && s.step_volume == Some(grid.step)
            && s.max_volume == grid.max,
        "TP contract changed"
    );
    let min = s
        .tp_distance
        .filter(|&n| n == 0 || s.distance_set_in.unwrap_or(1) == 1)
        .context("TP minimum distance unknown")?;
    NativeTarget::restore(t.clone(), min).context("invalid TP or stop")
}

pub(in crate::trading) async fn apply(
    ctx: &Ctx<'_, '_>,
    d: &mut Decisions<'_>,
    syms: &HashMap<i64, Sym>,
    book: &mut Book,
    (t, prepared): Prepared,
) -> anyhow::Result<()> {
    let Some(sym) = syms.get(&t.symbol_id) else {
        return Ok(());
    };
    let Some(o) = book.own.get(&t.position_id) else {
        return Ok(());
    };
    if book.repairs.get(&t.position_id) != Some(&t)
        || o.stop != Some(t.stop)
        || o.broker_tp.is_some()
        || o.review.is_some()
        || o.tp1.is_some()
        || o.entry != Some(t.entry)
        || o.volume != t.volume
        || o.entry_key != t.open_key
    {
        return Ok(());
    }
    let target = match prepared {
        Ok(v) => v,
        Err(e) => {
            d.note(
                Some(sym.name.as_str()),
                "s1_tp_repair_held",
                &format!("position {}: {}", t.position_id, e),
                json!({"position_id":t.position_id,"open_entry_key":t.open_key,
                    "requested_tp":t.terminal,"preserved_stop":t.stop,"split":t.split,"repair":true}),
            )
            .await;
            return Ok(());
        }
    };
    if native::submit(ctx, d, sym, o, target, None, &mut book.sent).await? {
        let rec = reconcile(ctx, syms, book).await?;
        note_reconcile(d, rec).await;
    }
    Ok(())
}
