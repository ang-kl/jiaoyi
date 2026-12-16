//! One-shot execution of the authorized, time-limited demo batch.

mod catalog;
mod history;
mod input;

use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use input::{Batch, Ticket, ACCOUNT};
use jiaoyi_core::allowlist::{Allowlist, Environment};
use jiaoyi_ctrader::{
    messages as pb,
    trading::{demo, Policy},
    AccountSession,
};
use jiaoyi_store::{sqlx::PgPool, trading as ts};
use serde_json::json;

use crate::{
    config::{Config, DEFAULT_DEMO_HOST},
    loader,
    shutdown::Shutdown,
    trading::{self, PgLedger},
};

const DEADLINE: &str = "2026-12-14T15:30:00Z";
const BATCH: &str = "p20261214-2155";

pub(crate) fn demo_grant(grant: &jiaoyi_ctrader::TokenGrant) -> bool {
    let mut matches = grant.accounts.iter().filter(|a| a.ctid == ACCOUNT);
    grant.permission_scope.as_deref() == Some("SCOPE_TRADE")
        && matches.next().is_some_and(|a| {
            a.is_live == Some(false) && a.trader_login.is_none_or(|login| login == 5_203_012)
        })
        && matches.next().is_none()
}

pub async fn run(raw: String, pool: PgPool, cfg: Arc<Config>, stop: Shutdown) {
    if let Err(error) = execute(&raw, &pool, &cfg, &stop).await {
        tracing::error!(account = ACCOUNT, error = %format!("{error:#}"), "demo batch stopped");
    }
}

async fn execute(raw: &str, pool: &PgPool, cfg: &Config, stop: &Shutdown) -> Result<()> {
    let batch = input::parse(raw, Utc::now())?;
    ensure!(
        batch.id == BATCH && batch.expires_at == DEADLINE.parse::<DateTime<Utc>>()?,
        "unexpected report or session expiry"
    );
    let env = Environment::Demo;
    let (account, _) = cfg
        .plan
        .permitted
        .iter()
        .find(|(a, e)| a.id() == ACCOUNT && *e == env)
        .context("demo account missing from permitted plan")?;
    ensure!(
        cfg.broker.host(env) == DEFAULT_DEMO_HOST
            && jiaoyi_store::account_environment(pool, ACCOUNT).await? == Some(env),
        "unexpected demo host or registered account environment"
    );
    ensure!(!stop.is_set(), "service stopping");
    let conn = loader::connect(&cfg.broker, env).await?;
    // Reuse the service's current credential. This one-off connection must
    // never rotate shared tokens or interrupt other authenticated sessions.
    conn.application_auth(
        cfg.broker
            .client_id
            .as_deref()
            .context("missing broker client")?,
        cfg.broker
            .client_secret
            .as_ref()
            .context("missing broker application credential")?,
    )
    .await?;
    let token = jiaoyi_store::load_token(pool)
        .await?
        .context("no current service credential")?;
    ensure!(
        demo_grant(&conn.account_list(&token.access_token).await?),
        "cTrader did not confirm the designated DEMO trading grant"
    );
    let session = conn.account_auth(account, &token.access_token).await?;
    drop(token);
    let requested_at = Utc::now();
    trading::reconcile_demo_book(pool, &session.reconcile().await?, requested_at).await?;
    let list = session.symbols_list().await?;
    let deposit = session.trader().await?.deposit_asset_id;
    let ids: Vec<_> = batch
        .orders
        .iter()
        .filter_map(|t| {
            let id = catalog::resolve(&list, &t.symbol).ok()?;
            session.watch_demo_levels(id, t.side, t.sl, t.tp1);
            Some(id)
        })
        .collect();
    if !ids.is_empty() {
        session.subscribe_spots(&ids).await?;
    }
    let runner = Runner {
        pool,
        session: &session,
        allowlist: &cfg.allowlist,
        list: &list,
        deposit,
        stop,
    };
    for ticket in &batch.orders {
        ensure!(!stop.is_set(), "service stopping");
        let result = runner.submit(&batch, ticket).await;
        let (kind, reason, ids) = match result {
            Ok(Some(ids)) => (
                "demo_batch_accepted",
                "two pending orders confirmed".to_owned(),
                Some(ids),
            ),
            Ok(None) => (
                "demo_batch_replay",
                "existing intent for at least one leg".to_owned(),
                None,
            ),
            Err(e) => ("demo_batch_error", format!("{e:#}"), None),
        };
        tracing::info!(account = ACCOUNT, batch = %batch.id, symbol = %ticket.symbol, kind, %reason, ?ids, "demo batch decision");
        ts::record_decision(
            pool,
            ACCOUNT,
            Some(&ticket.symbol),
            kind,
            &reason,
            &json!({"batch": batch.id, "order_ids": ids, "expires_at": batch.expires_at,
                "side": ticket.side.as_str(), "entry_e5": ticket.entry, "stop_e5": ticket.sl,
                "tp1_e5": ticket.tp1, "tp2_e5": ticket.tp2, "triggered_at": ticket.triggered_at}),
            None,
        )
        .await?;
    }
    Ok(())
}

struct Runner<'a, 'c> {
    pool: &'a PgPool,
    session: &'a AccountSession<'c>,
    allowlist: &'a Allowlist,
    list: &'a pb::ProtoOaSymbolsListRes,
    deposit: i64,
    stop: &'a Shutdown,
}

impl Runner<'_, '_> {
    async fn submit(&self, batch: &Batch, ticket: &Ticket) -> Result<Option<[i64; 2]>> {
        ensure!(Utc::now() < batch.expires_at, "session expired");
        let key = |leg| format!("demo:{}:{}:{leg}", batch.id, ticket.symbol);
        let keys = [key(1), key(2)];
        if ts::intent_exists(self.pool, &keys[0]).await?
            || ts::intent_exists(self.pool, &keys[1]).await?
            || jiaoyi_store::sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM trading_decisions WHERE account_id=$1
                  AND symbol=$2 AND kind IN ('demo_batch_error','demo_batch_accepted')
                  AND detail->>'batch'=$3)",
            )
            .bind(ACCOUNT)
            .bind(&ticket.symbol)
            .bind(&batch.id)
            .fetch_one(self.pool)
            .await?
        {
            return Ok(None);
        }
        let symbol_id = catalog::resolve(self.list, &ticket.symbol)?;
        let details = self.session.symbols_by_id(&[symbol_id]).await?;
        let [symbol] = details.symbol.as_slice() else {
            anyhow::bail!("expected one full broker symbol");
        };
        ensure!(symbol.symbol_id == symbol_id, "broker symbol mismatch");
        let volume = minimum_volume(symbol, ticket)?;
        history::validate(self.session, symbol_id, ticket, Utc::now()).await?;
        let rules = trading::rules(self.pool, ACCOUNT, Environment::Demo).await?;
        let rate = catalog::conversion(self.session, self.list, symbol_id, self.deposit).await?;
        let equity = trading::fresh_equity(self.session)
            .await
            .map_err(anyhow::Error::msg)?;
        let max_risk = equity * rules.risk_pct / 100.0 * rules.cap_factor;
        ensure!(
            equity > 0.0
                && rules.risk_pct > 0.0
                && rules.cap_factor > 0.0
                && max_risk.is_finite()
                && max_risk > 0.0,
            "invalid risk settings or equity"
        );
        let policy = Policy {
            edge: trading::edge_gate(self.pool, &rules).await?,
            max_risk,
        };
        let ledger = PgLedger {
            pool: self.pool,
            settings_version: Some(rules.version),
        };
        let pending = |key, tp| demo::Pending {
            symbol_id,
            side: ticket.side,
            volume,
            entry: ticket.entry,
            sl: ticket.sl,
            tp,
            expires_at: batch.expires_at,
            key,
        };
        let [key1, key2] = keys;
        let pair = [pending(key1, ticket.tp1), pending(key2, ticket.tp2)];
        ensure!(
            !self.stop.is_set() && Utc::now() < batch.expires_at,
            "session ended before submit"
        );
        demo::send_pair(self.session, self.allowlist, &ledger, &policy, &pair, rate)
            .await
            .map(Some)
            .map_err(anyhow::Error::msg)
    }
}

fn minimum_volume(symbol: &pb::ProtoOaSymbol, ticket: &Ticket) -> Result<i64> {
    let min = symbol.min_volume.context("missing broker minimum")?;
    let step = symbol.step_volume.context("missing volume step")?;
    ensure!(
        min > 0 && step > 0 && min % step == 0 && symbol.max_volume.is_none_or(|max| max >= min),
        "invalid broker minimum or volume step"
    );
    ensure!(symbol.digits >= 0, "invalid broker digits");
    let tick = 10_i64.pow((5 - symbol.digits.min(5)) as u32);
    ensure!(
        [ticket.entry, ticket.sl, ticket.tp1, ticket.tp2]
            .iter()
            .all(|p| p % tick == 0),
        "original price level exceeds broker precision"
    );
    Ok(min)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_ctrader::{GrantedAccount, TokenGrant};
    #[test]
    fn grant_must_unambiguously_identify_the_tradable_demo() {
        let demo = GrantedAccount {
            ctid: ACCOUNT,
            is_live: Some(false),
            trader_login: Some(5_203_012),
        };
        let mut grant = TokenGrant {
            permission_scope: Some("SCOPE_TRADE".into()),
            accounts: vec![demo.clone()],
        };
        assert!(demo_grant(&grant));
        for entry in [
            GrantedAccount {
                is_live: Some(true),
                ..demo.clone()
            },
            GrantedAccount {
                is_live: None,
                ..demo.clone()
            },
            GrantedAccount {
                ctid: 43_002_148,
                ..demo.clone()
            },
            GrantedAccount {
                trader_login: Some(0),
                ..demo.clone()
            },
        ] {
            grant.accounts = vec![entry];
            assert!(!demo_grant(&grant));
        }
        grant.accounts = vec![demo.clone(), demo];
        assert!(!demo_grant(&grant));
        grant.accounts.pop();
        grant.permission_scope = Some("SCOPE_VIEW".into());
        assert!(!demo_grant(&grant));
    }
}
