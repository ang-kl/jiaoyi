//! One broker terminal amendment per opening, independent of the
//! software close key. Never infer activation from a pre-existing TP.
use super::*;
use gate::reviewed::{NativeTarget, Ticket};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Mode {
    ReviewedFull {},
    PartialThenFinal { final_e5: i64 },
    PartialThenAdaptiveFinal {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    position: i64,
    symbol: String,
    stage: String,
    target: Mode,
}

fn parse(raw: &str, matches: impl Fn(&Selection) -> bool) -> Option<HashMap<i64, Mode>> {
    let rows: Vec<Selection> = serde_json::from_str(raw).ok()?;
    let mut selected = HashMap::new();
    for row in rows {
        if row.position <= 0
            || !matches(&row)
            || !matches!(row.stage.as_str(), "tp1" | "tp2")
            || matches!(row.target, Mode::PartialThenFinal {final_e5} if row.stage != "tp1" || final_e5 <= 0)
            || matches!(row.target, Mode::PartialThenAdaptiveFinal {} if row.stage != "tp1" || row.symbol != "SpotCrude")
            || selected.insert(row.position, row.target).is_some()
        {
            return None;
        }
    }
    Some(selected)
}

// Accept an additive selection only on top of the original reviewed Demo
// remainders. A malformed extension must not disable any existing selection.
fn extend_demo(raw: &str, tickets: &mut [Ticket], selected: &mut HashMap<i64, Mode>) -> Option<()> {
    let (yen, crude) = gate::reviewed::demo_completion(raw, tickets)?;
    if selected.len() != 5
        || tickets.iter().filter(|t| t.is_tp2()).count() != 5
        || tickets.iter().filter(|t| t.is_tp2()).any(|t| {
            t.account() != demo::ACCOUNT
                || selected.get(&t.position()) != Some(&Mode::ReviewedFull {})
        })
        || selected.contains_key(&yen.position())
        || selected.contains_key(&crude)
    {
        return None;
    }
    let old = tickets
        .iter_mut()
        .find(|t| t.position() == yen.position())?;
    // No mutation until both additions and the base have passed validation.
    *old = yen;
    selected.insert(old.position(), Mode::ReviewedFull {});
    selected.insert(crude, Mode::PartialThenAdaptiveFinal {});
    Some(())
}

pub(super) fn configured(
    env: Environment,
    account: i64,
    tickets: &mut [Ticket],
) -> HashMap<i64, Mode> {
    let key = match env {
        Environment::Live => "JIAOYI_LIVE_S1_NATIVE_TP_18807",
        Environment::Demo => "JIAOYI_DEMO_S1_NATIVE_TP_18807",
    };
    let Some(raw) = std::env::var_os(key) else {
        return HashMap::new();
    };
    let result = raw.to_str().and_then(|raw| {
        parse(raw, |row| {
            tickets.iter().any(|t| {
                t.account() == account
                    && t.position() == row.position
                    && t.symbol() == row.symbol
                    && t.is_tp2() == (row.stage == "tp2")
                    && (env != Environment::Live || matches!(row.target, Mode::ReviewedFull {}))
            })
        })
    });
    if let Some(mut selected) = result {
        if env == Environment::Demo && account == demo::ACCOUNT {
            if let Some(extra) = std::env::var_os("JIAOYI_DEMO_S1_TP_EXTENSION_18812") {
                if extra
                    .to_str()
                    .and_then(|s| extend_demo(s, tickets, &mut selected))
                    .is_none()
                {
                    tracing::warn!(
                        account,
                        "invalid Demo TP extension, original selections retained"
                    );
                }
            }
        }
        tracing::info!(
            account,
            configured = selected.len(),
            "S1 native TP selections loaded, awaiting review and broker verification"
        );
        selected
    } else {
        tracing::warn!(
            account,
            "invalid S1 native TP selection, no new broker targets"
        );
        HashMap::new()
    }
}

impl Mode {
    pub(super) fn prepare(
        self,
        part: &gate::S1Partial,
        stop: f64,
        points: Option<u32>,
        side: Side,
        distance: f64,
    ) -> Option<NativeTarget> {
        let final_e5 = match self {
            Self::ReviewedFull {} => None,
            Self::PartialThenFinal { final_e5 } => Some(final_e5),
            Self::PartialThenAdaptiveFinal {} => Some(extended_price(
                part.first,
                side,
                part.limits.digits,
                distance,
            )?),
        };
        NativeTarget::new(part, stop, final_e5, points?)
    }
}

// One additional reviewed trend/ATR distance, rounded away from the partial.
// The writer still verifies the broker minimum and preserves the exact SL.
fn extended_price(first: f64, side: Side, digits: i32, distance: f64) -> Option<i64> {
    if !(0..=5).contains(&digits) || ![first, distance].iter().all(|x| x.is_finite() && *x > 0.) {
        return None;
    }
    let scale = 10_f64.powi(digits);
    let ticks = (distance * scale).ceil() as i64;
    let base = (first * scale).round() as i64;
    let terminal = match side {
        Side::Buy => base.checked_add(ticks)?,
        Side::Sell => base.checked_sub(ticks)?,
    };
    terminal
        .checked_mul(10_i64.pow((5 - digits) as u32))
        .filter(|p| *p > 0)
}

// An amendment receipt is not a broker readback. Only a matching position
// and equal or tighter stop can establish that both protections survived.
#[derive(Debug)]
pub(super) struct Record {
    position: Option<i64>,
    stop: Option<f64>,
    target: Option<f64>,
    split: Option<bool>,
    refused: bool,
}

impl Record {
    pub(super) fn from_row(r: &sqlx::postgres::PgRow) -> Option<Self> {
        r.get::<bool, _>("native_attempt").then(|| Self {
            position: r.get("native_position"),
            stop: r.get("native_stop"),
            target: r.get("native_target"),
            split: r
                .get::<Option<Value>, _>("native_plan")
                .and_then(|v| v["split"].as_bool()),
            refused: r.get::<Option<bool>, _>("native_refused") == Some(true),
        })
    }

    pub(super) fn inspect(&self, o: &Own) -> State {
        if self.position != Some(o.position_id) || self.split.is_none() {
            return State::Hold("native_tp_identity_unverified");
        }
        if self.refused && o.broker_tp.is_none() {
            return State::Declined;
        }
        let target_ok = self
            .target
            .is_some_and(|p| p.is_finite() && p > 0. && Some(p) == o.broker_tp);
        let stop_ok = self.stop.zip(o.stop).is_some_and(|(before, now)| {
            before.is_finite()
                && now.is_finite()
                && before > 0.
                && now > 0.
                && if o.side == Side::Buy {
                    now >= before
                } else {
                    now <= before
                }
        });
        match (stop_ok, target_ok) {
            (false, false) => return State::Hold("native_stop_and_target_mismatch"),
            (false, true) => return State::Hold("native_stop_mismatch"),
            (true, false) if o.broker_tp.is_none() => {
                return State::Hold("native_tp_missing_after_intent");
            }
            (true, false) => return State::Hold("native_target_mismatch"),
            (true, true) => {}
        }
        if self.refused {
            return State::Hold("existing_broker_target");
        }
        if self.split == Some(true) {
            State::Split
        } else {
            State::Full
        }
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub(super) enum State {
    Absent,
    Declined,
    Full,
    Split,
    Hold(&'static str),
}

impl State {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Absent => "no_native_intent",
            Self::Declined => "native_tp_declined",
            Self::Full => "native_full_tp_verified",
            Self::Split => "native_final_tp_verified",
            Self::Hold(reason) => reason,
        }
    }
}

pub(super) async fn dispatch(
    ctx: &Ctx<'_, '_>,
    d: &mut Decisions<'_>,
    sym: &Sym,
    o: &Own,
    desk: &reviewed::Desk,
    target: NativeTarget,
    sent_keys: &mut HashMap<String, String>,
) -> anyhow::Result<bool> {
    if !reviewed::current_history(ctx, o, desk).await? {
        d.note(
            Some(sym.name.as_str()),
            "s1_native_tp_refused",
            "close history changed, reconciling",
            json!({"position_id":o.position_id,"open_entry_key":o.entry_key,"entry_key":target.key()}),
        )
        .await;
        return Ok(true);
    }
    submit(ctx, d, sym, o, target, Some(desk), sent_keys).await
}

// Share the writer, durable key, quote fence and readback path for reviewed
// positions and automatic restores. This path can only set the terminal.
pub(super) async fn submit(
    ctx: &Ctx<'_, '_>,
    d: &mut Decisions<'_>,
    sym: &Sym,
    o: &Own,
    target: NativeTarget,
    desk: Option<&reviewed::Desk>,
    sent_keys: &mut HashMap<String, String>,
) -> anyhow::Result<bool> {
    let account = ctx.session.account().id();
    let conn = ctx.session.connection();
    let key = target.key();
    let mut detail = json!({"entry_key":key,"position_id":o.position_id,"open_entry_key":o.entry_key,
        "requested_tp":target.price(),"preserved_stop":o.stop,"split":target.split()});
    let guard = EntryGuard {
        account_id: account,
        symbol_id: sym.id,
        side: o.side,
        signal: Signal::S1Native(target),
        connection_generation: conn.entry_generation(),
        account_revision: conn.entry_revision(account),
        expires: tokio::time::Instant::now() + MAX_QUOTE_AGE,
        cost: None,
    };
    let name = Some(sym.name.as_str());
    if desk.is_none() {
        detail["repair"] = json!(true);
        let quote = conn.broker_dated_quote_snapshot(account, sym.id);
        if let Err(e) = guard.validate(
            quote.as_ref(),
            guard.account_revision,
            Utc::now(),
            tokio::time::Instant::now(),
        ) {
            d.note(name, "s1_tp_repair_held", e.code, detail).await;
            return Ok(false);
        }
    }
    let r = rules(ctx.pool, account, ctx.env).await?;
    if desk.is_none() && !matches!(r.targets, Ok(Some(_))) {
        d.note(name, "s1_tp_repair_held", "target policy changed", detail)
            .await;
        return Ok(false);
    }
    let policy = Policy {
        edge: edge_gate(ctx.pool, &r).await?,
        max_risk: f64::INFINITY,
    };
    let mut ledger = TimedLedger::new(ctx.pool, Some(r.version));
    ledger.plan = Some(detail.clone());
    if let Some(desk) = desk {
        desk.publish(o, "native_unverified");
    }
    let result = gate::send_s1_native(
        ctx.session,
        ctx.allowlist,
        &ledger,
        &policy,
        &guard,
        Duration::from_secs(r.order_wait_secs),
    )
    .await;
    match result {
        Ok(sent) => {
            sent_keys.insert(sent.client_msg_id, key);
            detail["outcome"] = json!(sent.outcome);
            d.note(
                name,
                "s1_native_tp_sent",
                &format!(
                    "position {} awaiting broker TP and SL readback",
                    o.position_id
                ),
                detail,
            )
            .await;
        }
        Err(SendError::Refused(e)) => {
            d.note(name, "s1_native_tp_refused", &e.reason, detail)
                .await;
        }
        Err(e) => return Err(e.into()),
    }
    // Even a refusal may have persisted an intent. Reconcile before
    // processing another close or a trail on a stale broker book.
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_terminal_requires_the_selected_crude_partial_and_an_extra_move() {
        let row = json!({"position":77,"symbol":"SpotCrude","stage":"tp1","target":{"mode":"partial_then_adaptive_final"}});
        let read = |row: Value| parse(&json!([row]).to_string(), |_| true);
        assert_eq!(
            read(row.clone()).unwrap()[&77],
            Mode::PartialThenAdaptiveFinal {}
        );
        for (key, value) in [("symbol", "EURUSD"), ("stage", "tp2")] {
            let mut bad = row.clone();
            bad[key] = json!(value);
            assert!(read(bad).is_none());
        }
        assert_eq!(extended_price(80., Side::Sell, 3, 0.1451), Some(7_985_400));
        assert_eq!(extended_price(80., Side::Buy, 3, 0.00001), Some(8_000_100));
        for gap in [0., -1., f64::NAN, f64::INFINITY, 80.] {
            assert_eq!(extended_price(80., Side::Sell, 3, gap), None);
        }
    }

    #[test]
    fn selection_is_explicit_and_rejects_the_entire_batch_on_any_mismatch() {
        let full = json!({"position":9, "symbol":"ETHUSD","stage":"tp1","target":{"mode":"reviewed_full"}});
        let split = json!({"position":10, "symbol":"EURUSD","stage":"tp1","target":{"mode":"partial_then_final","final_e5":120000}});
        let read = |rows: Value| {
            parse(&rows.to_string(), |s| {
                matches!(
                    (s.position, s.symbol.as_str()),
                    (9, "ETHUSD") | (10, "EURUSD")
                )
            })
        };
        let both = read(json!([full, split])).unwrap();
        assert_eq!(both[&9], Mode::ReviewedFull {});
        assert_eq!(both[&10], Mode::PartialThenFinal { final_e5: 120000 });
        assert!(read(json!([full, full])).is_none());
        for (key, val) in [
            ("position", json!(11)),
            ("symbol", json!("XAUUSD")),
            ("stage", json!("tp2")),
            ("stage", json!("any")),
            ("extra", json!(true)),
            ("target", json!({"mode":"partial_then_final","final_e5":0})),
            ("target", json!({"mode":"reviewed_full","final_e5":12345})),
        ] {
            let mut bad = split.clone();
            bad[key] = val;
            assert!(read(json!([full, bad])).is_none(), "{key}");
        }
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn persisted_amendment_needs_broker_readback_and_cannot_cross_accounts(pool: PgPool) {
        let account = demo::ACCOUNT;
        sqlx::query(
            "INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,max_risk)
            SELECT $1,'s1:'||n,'open'||n,'open',0 FROM generate_series(1,6) n",
        )
        .bind(account)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,stop_price,take_profit,s1_take_profit,max_risk)
            SELECT CASE WHEN n=6 THEN $2 ELSE $1 END,'s1-native-tp:s1:'||n,'amend'||n,'amend_stop',77,99.,106.,
            jsonb_build_object('split', n=2),0 FROM generate_series(1,6) n")
            .bind(account).bind(gate::reviewed::LIVE_ACCOUNT).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,payload_type,kind,raw,received_at)
            SELECT $1,'s1-native-tp:s1:'||n,'amend'||n,1,
            CASE n WHEN 3 THEN 'REFUSED_BEFORE_SEND' ELSE 'ORDER_REJECTED' END,''::bytea,now()
            FROM generate_series(3,5) n")
            .bind(account).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO trading_events(account_id,entry_key,client_msg_id,payload_type,kind,raw,received_at)
            VALUES ($1,'s1-native-tp:s1:5','amend5',1,'ORDER_REPLACED',''::bytea,now())")
            .bind(account).execute(&pool).await.unwrap();
        let keys: Vec<_> = (1..=6).map(|n| format!("s1:{n}")).collect();
        let rows = opening_plans(&pool, account, &keys, true).await.unwrap();
        let record = |n| rows[&format!("s1:{n}")].native.as_ref().unwrap();
        assert!(rows["s1:6"].native.is_none());
        let mut o = Own {
            entry_key: "s1:1".into(),
            position_id: 77,
            symbol_id: 22,
            side: Side::Buy,
            volume: 900,
            entry: Some(100.),
            stop: Some(99.),
            broker_tp: None,
            tp1: None,
            review: None,
            charges: None,
            best: None,
            last_amend: None,
        };
        assert_eq!(
            record(1).inspect(&o),
            State::Hold("native_tp_missing_after_intent")
        );
        assert_eq!(record(3).inspect(&o), State::Declined);
        assert_eq!(record(4).inspect(&o), State::Declined);
        assert!(matches!(record(5).inspect(&o), State::Hold(_)));
        o.broker_tp = Some(106.);
        assert_eq!(record(1).inspect(&o), State::Full);
        assert_eq!(record(2).inspect(&o), State::Split);
        o.stop = Some(99.5);
        assert_eq!(record(2).inspect(&o), State::Split);
        o.side = Side::Sell;
        assert_eq!(record(2).inspect(&o), State::Hold("native_stop_mismatch"));
        o.stop = Some(98.5);
        assert_eq!(record(2).inspect(&o), State::Split);
        o.side = Side::Buy;
        for (position, stop, tp, reason) in [
            (77, Some(98.), 106., "native_stop_mismatch"),
            (77, None, 106., "native_stop_mismatch"),
            (77, Some(99.), 107., "native_target_mismatch"),
            (77, Some(99.5), 107., "native_target_mismatch"),
            (77, Some(98.), 107., "native_stop_and_target_mismatch"),
            (78, Some(99.), 106., "native_tp_identity_unverified"),
        ] {
            o.position_id = position;
            o.stop = stop;
            o.broker_tp = Some(tp);
            assert_eq!(record(2).inspect(&o), State::Hold(reason));
        }
    }
}
