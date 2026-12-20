//! Restore a missing terminal from the original S3 fill. Never replan a
//! position, move a stop or substitute a software first target for a runner.
use super::*;
use anyhow::{ensure, Context};
use gate::reviewed::{NativeTarget, OpeningTarget};
use jiaoyi_ctrader::entry_guard::{EntryGuard, Signal, MAX_QUOTE_AGE};

pub(super) fn readback(
    receipt: &s3s::TerminalRepair,
    position: i64,
    side: Side,
    stop: Option<f64>,
    tp: Option<f64>,
    expected: Option<f64>,
) -> &'static str {
    if receipt.position_id != Some(position)
        || receipt.target.is_none()
        || receipt.target != expected
    {
        "repair_identity_unverified"
    } else if !receipt.stop.zip(stop).is_some_and(|(a, b)| {
        a.is_finite()
            && b.is_finite()
            && a > 0.
            && b > 0.
            && match side {
                Side::Buy => b >= a,
                Side::Sell => b <= a,
            }
    }) {
        "repair_stop_unverified"
    } else if tp != expected {
        "repair_target_unverified"
    } else {
        "repair_verified"
    }
}

pub(super) fn candidate(
    account: i64,
    env: Environment,
    o: &Own,
    grid: Option<VolumeLimits>,
    terminal: Option<f64>,
    now: DateTime<Utc>,
) -> Option<OpeningTarget> {
    if !crate::trading::targets::designated(account, env)
        || o.take_profit.is_some()
        || o.tp1_sent
        || o.end_attempts != 0
        || o.recorded_session_close? <= now
    {
        return None;
    }
    Some(OpeningTarget {
        account_id: account,
        symbol_id: o.symbol_id,
        position_id: o.position_id,
        open_key: o.entry_key.clone()?,
        side: o.side,
        volume: o.volume,
        entry: o.entry?,
        stop: o.stop?,
        limits: grid?,
        terminal: terminal?,
        split: o.partial,
    })
}

// Run both on the preparation worker and under the protected writer. The
// initial release covers intact fills only. A close, uncertain partial,
// earlier amendment attempt or unknown plan requires an owner review.
pub(crate) async fn confirm(pool: &PgPool, t: &OpeningTarget) -> anyhow::Result<()> {
    let detail: Value = sqlx::query_scalar(
        "SELECT o.detail FROM strategy3_orders o JOIN trading_intents i
         ON i.account_id=o.account_id AND i.entry_key=o.entry_key
     JOIN strategy3_fills f ON f.account_id=o.account_id AND f.entry_key=o.entry_key
     WHERE o.account_id=$1 AND o.entry_key=$2 AND o.symbol_id=$3 AND f.position_id=$4
       AND o.kind='open' AND i.kind='open' AND f.kind='open' AND f.outcome='filled'
       AND o.label='jiaoyi-s3' AND f.label=o.label AND f.prereg_hash=o.prereg_hash
       AND i.symbol_id=o.symbol_id AND o.symbol=f.symbol
       AND i.side=$5 AND o.side=$5 AND f.side=$5
       AND i.volume=$6 AND o.volume=$6 AND f.volume=$6 AND f.fill_price=$7
       AND (SELECT count(*) FROM strategy3_fills WHERE account_id=$1 AND entry_key=$2)=1
       AND NOT EXISTS (SELECT FROM trading_intents WHERE account_id=$1 AND
           ((kind='close' AND position_id=$4) OR entry_key='s3-native-tp:' || $2))
       AND NOT EXISTS (SELECT FROM strategy3_fills WHERE account_id=$1 AND position_id=$4
           AND entry_key<>$2 AND kind <> 'trail')",
    )
    .bind(t.account_id)
    .bind(&t.open_key)
    .bind(t.symbol_id)
    .bind(t.position_id)
    .bind(t.side.as_str())
    .bind(t.volume)
    .bind(t.entry)
    .fetch_optional(pool)
    .await?
    .context("S3 unique intact fill or unused repair key unverified")?;
    let policy = if opening_range::is_breakout(Some(&t.open_key)) {
        jiaoyi_core::opening_range::POLICY
    } else {
        mp::POLICY
    };
    ensure!(
        detail["production_policy"].as_str() == Some(policy)
            && detail["exit_deadline"]
                .as_str()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok())
                .is_some_and(|end| end > Utc::now())
            && (detail["order"]["plan"]["mode"].as_str() == Some("partial_runner")) == t.split
            && broker_target_status(
                &t.open_key,
                Some(&detail),
                t.side,
                Some(t.entry),
                Some(t.limits.digits),
                None
            )
            .1 == Some(t.terminal),
        "S3 frozen target or deadline unverified"
    );
    Ok(())
}

impl Trader<'_, '_> {
    pub(super) async fn restore_target(
        &mut self,
        t: OpeningTarget,
        prepared: anyhow::Result<NativeTarget>,
    ) -> anyhow::Result<()> {
        let (Some(o), Some(sym)) = (self.own.get(&t.position_id), self.syms.get(&t.symbol_id))
        else {
            return Ok(());
        };
        let now = Utc::now();
        if self.repairs.get(&t.position_id) != Some(&t)
            || candidate(
                self.account_id(),
                self.env,
                o,
                sym.limits,
                Some(t.terminal),
                now,
            )
            .as_ref()
                != Some(&t)
        {
            return Ok(());
        }
        let detail = json!({"action":"restore_missing_tp","position_id":t.position_id,"open_entry_key":t.open_key,"requested_tp":t.terminal,"preserved_stop":t.stop});
        let target = match prepared {
            Ok(v) => v,
            Err(_) => {
                self.d
                    .note(
                        Some(&sym.name),
                        "s3_tp_repair_held",
                        "opening, contract or broker identity unverified",
                        detail,
                    )
                    .await;
                return Ok(());
            }
        };
        let account = t.account_id;
        let key = target.key();
        let rules = rules(self.pool, account, self.env).await?;
        let conn = self.session.connection();
        let guard = EntryGuard {
            account_id: account,
            symbol_id: t.symbol_id,
            side: t.side,
            signal: Signal::S1Native(target),
            connection_generation: conn.entry_generation(),
            account_revision: conn.entry_revision(account),
            expires: tokio::time::Instant::now() + MAX_QUOTE_AGE,
            cost: None,
        };
        let quote = conn.broker_dated_quote_snapshot(account, t.symbol_id);
        if let Err(e) = guard.validate(
            quote.as_ref(),
            guard.account_revision,
            now,
            tokio::time::Instant::now(),
        ) {
            self.d
                .note(Some(&sym.name), "s3_tp_repair_held", e.code, detail)
                .await;
            return Ok(());
        }
        let name = sym.name.clone();
        let ledger = S3Ledger {
            inner: PgLedger {
                pool: self.pool,
                settings_version: Some(rules.version),
            },
            order: s3s::OrderRow {
                account_id: account,
                entry_key: key.clone(),
                label: LABEL.into(),
                prereg_hash: opening_range::profile_hash(Some(&t.open_key), &self.hash),
                kind: "trail".into(),
                symbol: name.clone(),
                symbol_id: t.symbol_id,
                position_id: Some(t.position_id),
                side: Some(t.side.as_str().into()),
                session_date: o.session_date,
                decided_at: now,
                bid: sym.bid,
                ask: sym.ask,
                volume: Some(o.volume),
                detail: detail.clone(),
            },
            recorded_at: Mutex::new(None),
        };
        let policy = Policy {
            edge: Ok(()),
            max_risk: f64::INFINITY,
        };
        let result = gate::send_s1_native(
            self.session,
            self.allowlist,
            &ledger,
            &policy,
            &guard,
            Duration::from_secs(rules.order_wait_secs),
        )
        .await;
        match result {
            Ok(sent) => {
                self.record_fill(
                    &ledger,
                    &key,
                    "trail",
                    &name,
                    Some(t.position_id),
                    t.side,
                    None,
                    ledger.order.bid,
                    ledger.order.ask,
                    t.volume,
                    &sent,
                    None,
                )
                .await?;
                self.d
                    .note(
                        Some(&name),
                        "s3_tp_repair_sent",
                        "awaiting broker SL and TP readback",
                        detail,
                    )
                    .await;
            }
            Err(_) => {
                self.d
                    .note(
                        Some(&name),
                        "s3_tp_repair_held",
                        "writer refused or outcome unverified",
                        detail,
                    )
                    .await
            }
        }
        self.reconcile(Utc::now()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_requires_the_same_or_tighter_stop_and_exact_tp() {
        let r = s3s::TerminalRepair {
            position_id: Some(51),
            stop: Some(10.),
            target: Some(12.),
        };
        let check = |side, sl, tp| readback(&r, 51, side, sl, tp, r.target);
        assert_eq!(check(Side::Buy, Some(10.5), Some(12.)), "repair_verified");
        assert_eq!(
            check(Side::Buy, Some(9.), Some(12.)),
            "repair_stop_unverified"
        );
        assert_eq!(
            check(Side::Sell, Some(10.5), Some(12.)),
            "repair_stop_unverified"
        );
        assert_eq!(check(Side::Buy, None, Some(12.)), "repair_stop_unverified");
        assert_eq!(
            check(Side::Buy, Some(10.), None),
            "repair_target_unverified"
        );
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn only_intact_current_openings_can_restore_the_frozen_terminal(pool: PgPool) {
        let account = gate::reviewed::LIVE_ACCOUNT;
        for (pos, prefix, policy) in [
            (71i64, "s3", mp::POLICY),
            (72, "s3:orb1", jiaoyi_core::opening_range::POLICY),
        ] {
            let key = format!("{prefix}:{account}:10:123");
            let deadline = Utc::now() + chrono::Duration::hours(1);
            let mut detail = json!({"production_policy":policy,"exit_deadline":deadline});
            if pos == 72 {
                detail["setup"] = json!({"target_distance":50000})
            } else {
                detail["order"] =
                    json!({"relative_take_profit":50000,"plan":{"mode":"partial_runner"}})
            }
            sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,symbol_id,side,volume,max_risk)
                 VALUES ($1,$2,$2,'open',10,'buy',200,0)").bind(account).bind(&key).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO strategy3_orders(account_id,entry_key,label,prereg_hash,kind,symbol,symbol_id,side,decided_at,volume,detail)
                 VALUES ($1,$2,'jiaoyi-s3','hash','open','test',10,'buy',now(),200,$3)").bind(account).bind(&key).bind(detail).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO strategy3_fills(account_id,entry_key,label,prereg_hash,kind,symbol,position_id,side,outcome,sent_at,fill_price,volume)
                 VALUES ($1,$2,'jiaoyi-s3','hash','open','test',$3,'buy','filled',now(),100,200)").bind(account).bind(&key).bind(pos).execute(&pool).await.unwrap();
            let t = OpeningTarget {
                account_id: account,
                symbol_id: 10,
                position_id: pos,
                open_key: key.clone(),
                side: Side::Buy,
                volume: 200,
                entry: 100.,
                stop: 99.,
                limits: VolumeLimits {
                    digits: 2,
                    min: 100,
                    step: 100,
                    max: None,
                },
                terminal: 100.5,
                split: pos == 71,
            };
            confirm(&pool, &t).await.unwrap();
            let target = NativeTarget::restore(t.clone(), 0).unwrap();
            assert_eq!(target.key(), format!("s3-native-tp:{key}"));
            for invalid in [
                OpeningTarget {
                    volume: 100,
                    ..t.clone()
                },
                OpeningTarget {
                    position_id: 1,
                    ..t.clone()
                },
                OpeningTarget {
                    terminal: 101.,
                    ..t.clone()
                },
                OpeningTarget {
                    side: Side::Sell,
                    ..t.clone()
                },
                OpeningTarget {
                    entry: 100.1,
                    ..t.clone()
                },
                OpeningTarget {
                    split: !t.split,
                    ..t.clone()
                },
            ] {
                assert!(confirm(&pool, &invalid).await.is_err());
            }
            let (kind, action) = if pos == 71 {
                ("close", format!("s3-end:{key}"))
            } else {
                ("amend_stop", target.key())
            };
            sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,max_risk) VALUES ($1,$2,$2,$3,$4,0)").bind(account).bind(action).bind(kind).bind(pos).execute(&pool).await.unwrap();
            assert!(confirm(&pool, &t).await.is_err());
            let plans = s3s::open_plans(&pool, account).await.unwrap();
            assert_eq!(
                plans
                    .iter()
                    .find(|p| p.position_id == pos)
                    .unwrap()
                    .repair
                    .is_some(),
                pos == 72
            );
        }
    }
}
