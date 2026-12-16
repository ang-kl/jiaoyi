//! Independently sealed batches of open S1 positions. Historical work runs
//! alongside the account loop. The quote path only polls a bounded mailbox.
use super::*;
use anyhow::{ensure, Context};
use gate::reviewed::{self as sealed, Ticket, LIVE_ACCOUNT};
use jiaoyi_ctrader::messages::ProtoOaTrendbarPeriod::M5;
use tokio::sync::{mpsc, oneshot};

const LIVE_VAR: &str = "JIAOYI_LIVE_S1_TP1_18801";
const RESIDUAL_VAR: &str = "JIAOYI_DEMO_S1_TP2_18803";
const DEMO_VAR: &str = "JIAOYI_DEMO_S1_TP1_18798";

pub(in crate::trading) struct Desk {
    account: i64,
    live: LivenessMap,
    tickets: Vec<Ticket>,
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
        if state == "reviewed" {
            let (Some(part), Some(w)) = (&o.tp1, &o.review) else {
                return;
            };
            let Some((end, trend, _)) = w.last else {
                return;
            };
            view["level"] = json!(format!("{:.*}", part.limits.digits as usize, part.first));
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
            Some(Desk {
                account,
                live: live.clone(),
                tickets,
                jobs,
            })
        });
    (desk, rx)
}

pub(in crate::trading) struct Job {
    id: i64,
    ticket: Ticket,
    side: Side,
    grid: VolumeLimits,
    end: DateTime<Utc>,
    reply: oneshot::Sender<anyhow::Result<Review>>,
}

#[derive(Debug)]
pub(in crate::trading) struct Watch {
    ticket: Ticket,
    requested: Option<DateTime<Utc>>,
    pending: Option<oneshot::Receiver<anyhow::Result<Review>>>,
    prepared: Option<Review>,
    last: Option<(DateTime<Utc>, Trend, f64)>,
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
                i.symbol_id, i.side, i.volume AS opened, f.symbol, f.volume AS closed, f.fill_price
         FROM trading_intents c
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

/// A smaller broker position alone cannot prove a completed TP1. The
/// opening join requires a matching, filled close and non-null quantities.
pub(super) fn verified_first(ticket: &Ticket, o: &Own, history: &[sqlx::postgres::PgRow]) -> bool {
    let [row] = history else { return false };
    row.get::<Option<&str>, _>("open_key") == Some(o.entry_key.as_str())
        && row.get::<i64, _>("symbol_id") == o.symbol_id
        && row.get::<&str, _>("side") == o.side.as_str()
        && row.get::<&str, _>("symbol") == ticket.symbol()
        && ticket.prior_matches(row.get("opened"), row.get("closed"), row.get("fill_price"))
}

pub(super) fn attach(
    ticket: &Ticket,
    o: &mut Own,
    sym: Option<&Sym>,
    attempted: bool,
    detail: &mut Value,
) -> &'static str {
    let live = ticket.account() == LIVE_ACCOUNT;
    let second = ticket.is_tp2();
    let hold = if attempted {
        Some(if second {
            "demo_tp2_close_already_recorded"
        } else if live {
            "live_tp1_close_already_recorded"
        } else {
            "demo_tp1_close_already_recorded"
        })
    } else if o.broker_tp.is_some() {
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
    o.review.get_or_insert_with(|| Watch {
        ticket: ticket.clone(),
        requested: None,
        pending: None,
        prepared: None,
        last: None,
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

// The last 21 *complete* M15 groups seed Wilder ATR(20). The last M5
// and two fully closed UTC hours confirm direction without a forming bar.
fn trend(
    bars: &[jiaoyi_ctrader::DailyBar],
    end: DateTime<Utc>,
    side: Side,
) -> Option<(Trend, f64)> {
    let n = bars.len();
    if end.timestamp().rem_euclid(300) != 0 || !(63..=72).contains(&n) {
        return None;
    }
    let mut h = Vec::new();
    let mut l = Vec::new();
    let mut c = Vec::new();
    for (i, bar) in bars.iter().enumerate() {
        if bar.open_time != end - chrono::Duration::minutes(5 * (n - i) as i64)
            || bar.low <= rust_decimal::Decimal::ZERO
            || bar.low > bar.open.min(bar.close)
            || bar.high < bar.open.max(bar.close)
        {
            return None;
        }
        if i >= 2 && (bar.open_time.timestamp() + 300).rem_euclid(900) == 0 {
            let group = &bars[i - 2..=i];
            h.push(group.iter().map(|b| b.high).max()?.to_f64()?);
            l.push(group.iter().map(|b| b.low).min()?.to_f64()?);
            c.push(bar.close.to_f64()?);
        }
    }
    let a = (*atr(&h, &l, &c, 20).last()?)?;
    if a <= 0.0 {
        return None;
    }
    let last = c.len() - 1;
    let d = sign(side);
    let m5 = d * (bars[n - 1].close - bars[n - 2].close).to_f64()?;
    let m15 = d * (c[last] - c[last - 1]);
    let m30 = d * (c[last] - c[last - 2]);
    let hour = n - 1 - (end.timestamp().rem_euclid(3600) / 300) as usize;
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

async fn verify(pool: &PgPool, session: &AccountSession<'_>) -> anyhow::Result<()> {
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
    let (raw, more) = session.review_m5_bars(job.id, job.end).await?;
    ensure!(!more, "truncated M5 history");
    let mut bars = raw
        .iter()
        .map(|b| jiaoyi_ctrader::decode_bar(b, M5))
        .collect::<Result<Vec<_>, _>>()?;
    bars.sort_by_key(|b| b.open_time);
    let (trend, atr) =
        trend(&bars, job.end, job.side).context("incomplete or invalid closed M5 history")?;
    Ok(Review {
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
        let (reply, rx) = oneshot::channel();
        if desk
            .jobs
            .try_send(Job {
                id: sym.id,
                ticket: w.ticket.clone(),
                side: o.side,
                grid,
                end,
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
                desk.publish(o, "held");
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
        "exit_quote":exit,"broker_tp":null});
    detail[if second { "tp2" } else { "tp1" }] = json!(first);
    if second {
        detail["tp1_fill"] = json!(w.ticket.floor());
    }
    o.tp1 = w.ticket.plan(
        &o.entry_key,
        grid,
        first,
        stop,
        fraction,
        end,
        r.fee,
        charges,
    );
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
