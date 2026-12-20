//! Private owner notices for Live entries actually blocked by external inventory.
//! Actors publish state transitions. PostgreSQL and Telegram run off the order path.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use chrono_tz::Asia::Singapore;
use jiaoyi_core::allowlist::Environment;
use jiaoyi_store::sqlx::{self, PgPool, Row};
use reqwest::Client;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

use crate::shutdown::Shutdown;
use crate::telegram_report::{send_owner_text, DeliveryConfig, SendError};

struct Observation {
    account: i64,
    strategy: &'static str,
    symbol: String,
    reason: Option<&'static str>,
    at: DateTime<Utc>,
}

type SymbolStates = HashMap<(i64, &'static str), HashMap<String, bool>>;

struct Publisher {
    observed: Mutex<SymbolStates>,
    queue: mpsc::UnboundedSender<Observation>,
}

static PUBLISHER: OnceLock<Publisher> = OnceLock::new();
const MARGIN_SCOPE: &str = "account-wide margin";

impl Publisher {
    fn observe(
        &self,
        env: Environment,
        account: i64,
        strategy: &'static str,
        symbol: &str,
        reason: Option<&'static str>,
    ) {
        if env != Environment::Live {
            return;
        }
        let mut states = self.observed.lock().unwrap_or_else(|e| e.into_inner());
        let symbols = states.entry((account, strategy)).or_default();
        let active = reason.is_some();
        if symbols.get(symbol) == Some(&active) {
            return;
        }
        let observation = Observation {
            account,
            strategy,
            symbol: symbol.to_owned(),
            reason,
            at: Utc::now(),
        };
        if self.queue.send(observation).is_ok() {
            symbols.insert(symbol.to_owned(), active);
        }
    }
}

pub(crate) fn blocked(
    env: Environment,
    account: i64,
    strategy: &'static str,
    symbol: &str,
    reason: &'static str,
) {
    observe(env, account, strategy, symbol, Some(reason));
}

/// Call only when a fresh book establishes that the relevant external inventory cleared.
pub(crate) fn cleared(env: Environment, account: i64, strategy: &'static str, symbol: &str) {
    observe(env, account, strategy, symbol, None);
}

/// The shared margin check found external inventory without a verified stop.
pub(crate) fn margin_blocked(env: Environment, account: i64, strategy: &'static str) {
    blocked(
        env,
        account,
        strategy,
        MARGIN_SCOPE,
        "An external position or pending entry order has no verified stop loss.",
    );
}

pub(crate) fn margin_cleared(env: Environment, account: i64, strategy: &'static str) {
    cleared(env, account, strategy, MARGIN_SCOPE);
}

fn observe(
    env: Environment,
    account: i64,
    strategy: &'static str,
    symbol: &str,
    reason: Option<&'static str>,
) {
    if let Some(publisher) = PUBLISHER.get() {
        publisher.observe(env, account, strategy, symbol, reason);
    }
}

async fn record(pool: &PgPool, event: &Observation) -> Result<(), sqlx::Error> {
    if let Some(reason) = event.reason {
        sqlx::query("INSERT INTO live_human_block_alerts (account_id, strategy, symbol, reason, observed_at)
                     SELECT $1,$2,$3,$4,$5 WHERE NOT EXISTS (
                       SELECT 1 FROM live_human_block_alerts WHERE account_id=$1 AND strategy=$2 AND symbol=$3 AND cleared_at >= $5)
                     ON CONFLICT (account_id,strategy,symbol) WHERE cleared_at IS NULL DO NOTHING")
            .bind(event.account).bind(event.strategy).bind(&event.symbol).bind(reason).bind(event.at)
            .execute(pool).await?;
    } else {
        sqlx::query(
            "UPDATE live_human_block_alerts SET cleared_at=$4 WHERE account_id=$1 AND strategy=$2
                     AND symbol=$3 AND cleared_at IS NULL AND observed_at <= $4",
        )
        .bind(event.account)
        .bind(event.strategy)
        .bind(&event.symbol)
        .bind(event.at)
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn persist(
    pool: &PgPool,
    mut queue: mpsc::UnboundedReceiver<Observation>,
    wake: &Notify,
    mut stop: Shutdown,
) {
    loop {
        let event = tokio::select! {
            biased;
            _ = stop.wait() => {
                queue.close();
                while let Some(event) = queue.recv().await {
                    if record(pool, &event).await.is_err() {
                        tracing::warn!("owner block alert could not be persisted during shutdown");
                    }
                }
                return;
            }
            event = queue.recv() => match event { Some(event) => event, None => return },
        };
        // Keep episode transitions ordered through a temporary database outage.
        loop {
            if record(pool, &event).await.is_ok() {
                if event.reason.is_some() {
                    wake.notify_one();
                }
                break;
            }
            tracing::warn!("owner block alert persistence delayed");
            tokio::select! {
                _ = stop.wait() => return,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    }
}

struct Alert {
    id: i64,
    account_id: i64,
    strategy: String,
    symbol: String,
    reason: String,
    observed_at: DateTime<Utc>,
}

impl Alert {
    fn message(&self) -> String {
        let reason = match self.reason.as_str() {
            "yield_to_human_position_or_order" => {
                "An external position or pending entry order occupies this symbol."
            }
            "pair_risk_reservation_active" => {
                "An external position or pending entry order occupies the paired symbol."
            }
            reason => reason,
        };
        let title = if let Some(scope) = self.symbol.strip_prefix("protection/") {
            format!(
                "Live {} protection alert - position {}",
                self.strategy, scope
            )
        } else if self.symbol == MARGIN_SCOPE {
            format!(
                "Live {} entries blocked by the account-wide margin check",
                self.strategy
            )
        } else {
            format!(
                "Live {} automation blocked on {}",
                self.strategy, self.symbol
            )
        };
        format!(
            "{title}\nAccount {}\n{}\nObserved {} SGT",
            self.account_id,
            reason,
            self.observed_at
                .with_timezone(&Singapore)
                .format("%Y-%m-%d %H:%M:%S")
        )
    }
}

async fn claim(pool: &PgPool) -> Result<Option<Alert>, sqlx::Error> {
    sqlx::query("UPDATE live_human_block_alerts SET status='sending', attempts=attempts+1, attempted_at=now()
                    WHERE id=(SELECT id FROM live_human_block_alerts WHERE status='pending'
                      OR (status='retry' AND attempted_at <= now()-interval '1 minute')
                      ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED)
                    RETURNING id,account_id,strategy,symbol,reason,observed_at")
        .try_map(|row: sqlx::postgres::PgRow| Ok(Alert {
            id: row.try_get("id")?, account_id: row.try_get("account_id")?,
            strategy: row.try_get("strategy")?, symbol: row.try_get("symbol")?,
            reason: row.try_get("reason")?, observed_at: row.try_get("observed_at")?,
        })).fetch_optional(pool).await
}

async fn finish(
    pool: &PgPool,
    id: i64,
    receipt: Result<i64, SendError>,
) -> Result<(), sqlx::Error> {
    let (status, message_id) = match receipt {
        Ok(id) => ("sent", Some(id)),
        Err(SendError::Rejected) => ("retry", None),
        Err(SendError::Uncertain) => ("uncertain", None),
    };
    sqlx::query("UPDATE live_human_block_alerts SET
          status=CASE WHEN $2='retry' AND attempts >= 5 THEN 'failed' ELSE $2 END,
          message_id=$3, sent_at=CASE WHEN $2='sent' THEN now() END WHERE id=$1 AND status='sending'")
        .bind(id).bind(status).bind(message_id).execute(pool).await?;
    if status != "sent" {
        tracing::warn!(
            alert_id = id,
            status,
            "owner block alert delivery unconfirmed"
        );
    }
    Ok(())
}

async fn deliver(
    pool: &PgPool,
    client: &Client,
    config: &DeliveryConfig,
    wake: &Notify,
    mut stop: Shutdown,
) {
    while !stop.is_set() {
        match claim(pool).await {
            Ok(Some(alert)) => {
                let result =
                    send_owner_text(client, "https://api.telegram.org", config, &alert.message())
                        .await;
                if finish(pool, alert.id, result).await.is_err() {
                    // A lost acknowledgement stays claimed, as in the daily report outbox.
                    tracing::warn!(
                        alert_id = alert.id,
                        "could not record owner block alert delivery"
                    );
                }
                continue;
            }
            Ok(None) => {}
            Err(_) => tracing::warn!("owner block alert outbox unavailable"),
        }
        tokio::select! {
            _ = stop.wait() => return,
            _ = wake.notified() => {},
            _ = tokio::time::sleep(Duration::from_secs(60)) => {},
        }
    }
}

pub fn start(pool: PgPool, stop: Shutdown) -> Option<JoinHandle<()>> {
    let Some(config) = DeliveryConfig::owner_from_env() else {
        tracing::warn!("Live ownership Telegram alerts disabled: owner Telegram credentials missing or invalid");
        return None;
    };
    let Ok(client) = Client::builder()
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        tracing::warn!("Live ownership Telegram alerts disabled: HTTP client unavailable");
        return None;
    };
    let (queue, rx) = mpsc::unbounded_channel();
    PUBLISHER
        .set(Publisher {
            observed: Mutex::default(),
            queue,
        })
        .ok()?;
    tracing::info!("Live ownership Telegram alerts enabled");
    Some(tokio::spawn(async move {
        let wake = Notify::new();
        tokio::join!(
            persist(&pool, rx, &wake, stop.clone()),
            deliver(&pool, &client, &config, &wake, stop)
        );
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_margin_scope_has_its_own_owner_message() {
        let alert = Alert {
            id: 1,
            account_id: 3,
            strategy: "S3".into(),
            symbol: MARGIN_SCOPE.into(),
            reason: "An external position or pending entry order has no verified stop loss.".into(),
            observed_at: Utc::now(),
        };
        let message = alert.message();
        assert!(message.contains("Live S3 entries blocked by the account-wide margin check"));
        assert!(message.contains("no verified stop loss"));
    }

    #[test]
    fn protection_alerts_do_not_claim_entry_was_blocked() {
        let alert = Alert {
            id: 1,
            account_id: 3,
            strategy: "S1".into(),
            symbol: "protection/27/TP".into(),
            reason: "Missing broker target".into(),
            observed_at: Utc::now(),
        };
        assert!(alert
            .message()
            .contains("Live S1 protection alert - position 27/TP"));
        assert!(!alert.message().contains("blocked"));
    }

    #[test]
    fn only_state_transitions_enter_the_queue() {
        let (queue, mut rx) = mpsc::unbounded_channel();
        let alerts = Publisher {
            observed: Mutex::default(),
            queue,
        };
        alerts.observe(
            Environment::Demo,
            1,
            "S3",
            "SILVER",
            Some("External position."),
        );
        alerts.observe(Environment::Demo, 1, "S3", "SILVER", None);
        assert!(rx.try_recv().is_err());
        for _ in 0..50 {
            alerts.observe(Environment::Live, 1, "S3", "SILVER", None);
        }
        for _ in 0..50 {
            alerts.observe(
                Environment::Live,
                1,
                "S3",
                "SILVER",
                Some("An external position occupies the sibling symbol."),
            );
        }
        alerts.observe(Environment::Live, 1, "S3", "SILVER", None);
        alerts.observe(
            Environment::Live,
            1,
            "S3",
            "SILVER",
            Some("An external order occupies the symbol."),
        );
        let mut states = Vec::new();
        while let Ok(event) = rx.try_recv() {
            states.push(event.reason.is_some());
        }
        assert_eq!(states, [false, true, false, true]);
    }

    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn open_episode_survives_restart_and_ambiguous_send_is_held(pool: PgPool) {
        let mut event = Observation {
            account: 1,
            strategy: "S1",
            symbol: "XAUUSD".into(),
            reason: Some("An external order occupies this symbol."),
            at: Utc::now(),
        };
        // Simulate the first observation from two independently started actors.
        let (first, second) = tokio::join!(record(&pool, &event), record(&pool, &event));
        first.unwrap();
        second.unwrap();
        let notice = claim(&pool).await.unwrap().unwrap();
        assert!(notice
            .message()
            .contains("Live S1 automation blocked on XAUUSD"));
        assert!(notice
            .message()
            .contains("An external order occupies this symbol."));
        finish(&pool, notice.id, Err(SendError::Uncertain))
            .await
            .unwrap();
        record(&pool, &event).await.unwrap();
        assert!(claim(&pool).await.unwrap().is_none());
        let reason = event.reason.take().unwrap();
        record(&pool, &event).await.unwrap();
        // A delayed retry from an old worker cannot resurrect the cleared episode.
        event.reason = Some(reason);
        record(&pool, &event).await.unwrap();
        assert!(claim(&pool).await.unwrap().is_none());
        event.at += chrono::Duration::seconds(1);
        record(&pool, &event).await.unwrap();
        let next = claim(&pool).await.unwrap().unwrap();
        assert_ne!(notice.id, next.id);
        finish(&pool, next.id, Ok(42)).await.unwrap();
        let receipts: Vec<(String, Option<i64>)> =
            sqlx::query_as("SELECT status,message_id FROM live_human_block_alerts ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            receipts,
            [
                ("uncertain".to_owned(), None),
                ("sent".to_owned(), Some(42))
            ]
        );
    }
    #[sqlx::test(migrator = "jiaoyi_store::MIGRATOR")]
    async fn definitive_rejections_back_off_and_allow_an_independent_episode(pool: PgPool) {
        let mut event = Observation {
            account: 1,
            strategy: "S3",
            symbol: "XAUUSD".into(),
            reason: Some("External position on sibling symbol."),
            at: Utc::now(),
        };
        record(&pool, &event).await.unwrap();
        for attempt in 1..=5 {
            let notice = claim(&pool).await.unwrap().unwrap();
            finish(&pool, notice.id, Err(SendError::Rejected))
                .await
                .unwrap();
            assert!(claim(&pool).await.unwrap().is_none());
            sqlx::query("UPDATE live_human_block_alerts SET attempted_at=now()-interval '2 minutes' WHERE id=$1")
                .bind(notice.id).execute(&pool).await.unwrap();
            if attempt == 5 {
                let status: String =
                    sqlx::query_scalar("SELECT status FROM live_human_block_alerts WHERE id=$1")
                        .bind(notice.id)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(status, "failed");
            }
        }
        assert!(claim(&pool).await.unwrap().is_none());
        event.reason = None;
        record(&pool, &event).await.unwrap();
        event.at += chrono::Duration::seconds(1);
        event.reason = Some("External position on symbol.");
        record(&pool, &event).await.unwrap();
        assert!(claim(&pool).await.unwrap().is_some());
    }
}
