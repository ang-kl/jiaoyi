//! Exercise the demo pair gate through a real client and an in-memory broker.
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use jiaoyi_core::{allowlist::Allowlist, secret::Secret};
use jiaoyi_ctrader::messages as pb;
use jiaoyi_ctrader::testkit::FakeBroker;
use jiaoyi_ctrader::trading::demo::{send_pair, DemoLedger, Pending};
use jiaoyi_ctrader::trading::{EventRecord, Intent, IntentWrite, Ledger, Policy, Side, HEDGED};
use jiaoyi_ctrader::{AccountSession, Connection};

const ACCOUNT: i64 = 46_130_058;
const SYMBOL: i64 = 7;

#[derive(Default)]
struct TestLedger {
    keys: Mutex<HashSet<String>>,
    events: Mutex<Vec<EventRecord>>,
}

impl Ledger for TestLedger {
    fn admission_namespace(&self) -> String {
        format!("test-demo-{self:p}")
    }
    async fn margin_floor_pct(&self, _: i64) -> Result<f64, String> {
        Ok(200.)
    }
    async fn record_intent(&self, i: &Intent) -> Result<IntentWrite, String> {
        Ok(if self.keys.lock().unwrap().insert(i.entry_key.clone()) {
            IntentWrite::Recorded
        } else {
            IntentWrite::AlreadyRecorded
        })
    }
    async fn record_event(&self, event: &EventRecord) -> Result<(), String> {
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
    async fn owns_position(&self, _: i64, _: i64) -> Result<bool, String> {
        Ok(false)
    }
}
impl DemoLedger for TestLedger {
    async fn verify_open_intents(&self, _: &pb::ProtoOaReconcileRes) -> Result<(), String> {
        Ok(())
    }
}

fn plans() -> [Pending; 2] {
    let expires_at = Utc::now() + TimeDelta::hours(1);
    [1, 2].map(|leg| Pending {
        symbol_id: SYMBOL,
        side: Side::Buy,
        volume: 100,
        entry: 110_000,
        sl: 109_500,
        tp: 110_000 + leg * 500,
        expires_at,
        key: format!("demo:fixture:EURUSD:{leg}"),
    })
}

fn broker(account_id: i64) -> FakeBroker {
    FakeBroker {
        account_id,
        trader: Some(pb::ProtoOaTrader {
            ctid_trader_account_id: account_id,
            trader_login: Some(5_203_012),
            access_rights: Some(0),
            account_type: Some(HEDGED),
            balance: 10_000_000,
            money_digits: Some(2),
            deposit_asset_id: 1,
            ..Default::default()
        }),
        light_symbols: vec![pb::ProtoOaLightSymbol {
            symbol_id: SYMBOL,
            symbol_name: Some("EURUSD".into()),
            quote_asset_id: Some(1),
            base_asset_id: Some(2),
            ..Default::default()
        }],
        symbols: vec![pb::ProtoOaSymbol {
            symbol_id: SYMBOL,
            digits: 5,
            min_volume: Some(100),
            step_volume: Some(100),
            max_volume: Some(100_000),
            schedule_time_zone: Some("UTC".into()),
            schedule: vec![pb::ProtoOaInterval {
                start_second: 0,
                end_second: 7 * 86_400,
            }],
            ..Default::default()
        }],
        quotes: HashMap::from([(SYMBOL, vec![(Some(110_010), Some(110_012))])]),
        pending_entries: Some(Default::default()),
        ..Default::default()
    }
}

async fn session<'a>(conn: &'a Connection, account: i64, list: &Allowlist) -> AccountSession<'a> {
    conn.application_auth("test", &Secret::new("secret"))
        .await
        .unwrap();
    let session = conn
        .account_auth(&list.permit(account).unwrap(), &Secret::new("token"))
        .await
        .unwrap();
    let mut quotes = conn.spot_events();
    session.watch_demo_levels(SYMBOL, Side::Buy, 109_500, 110_500);
    session.subscribe_spots(&[SYMBOL]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), quotes.recv())
        .await
        .unwrap()
        .unwrap();
    session
}

fn policy() -> Policy {
    Policy {
        edge: Ok(()),
        max_risk: 10.,
    }
}

#[tokio::test]
async fn reconciles_both_protected_legs_and_refuses_a_replayed_batch() {
    let f = broker(ACCOUNT);
    let book = f.pending_entries.clone().unwrap();
    let (conn, log) = f.spawn();
    let allow = Allowlist::parse(Some("46130058")).unwrap();
    let account = session(&conn, ACCOUNT, &allow).await;
    let ledger = TestLedger::default();
    let p = plans();
    let ids = send_pair(&account, &allow, &ledger, &policy(), &p, 1.)
        .await
        .unwrap();
    assert_ne!(ids[0], ids[1]);
    let current = account.reconcile().await.unwrap();
    assert_eq!(current.order.len(), 2);
    for (leg, id) in p.iter().zip(ids) {
        let order = current.order.iter().find(|o| o.order_id == id).unwrap();
        assert!(leg.matches_order(order));
        assert_eq!(order.limit_price, Some(1.1));
        assert_eq!(order.stop_loss, Some(1.095));
        assert_eq!(order.take_profit, Some(leg.tp as f64 / 100_000.));
    }
    assert_eq!(ledger.keys.lock().unwrap().len(), 2);
    // Even after the broker book clears, durable intent IDs prevent a replay.
    book.lock().unwrap().clear();
    let reason = send_pair(&account, &allow, &ledger, &policy(), &p, 1.)
        .await
        .unwrap_err();
    assert!(reason.contains("already recorded"), "{reason}");
    assert_eq!(log.lock().unwrap().orders.len(), 2);
}

#[tokio::test]
async fn refuses_a_target_touch_even_if_the_quote_recovers() {
    let mut f = broker(ACCOUNT);
    f.quotes.insert(
        SYMBOL,
        vec![
            (Some(110_500), Some(110_501)),
            (Some(110_010), Some(110_012)),
        ],
    );
    let (conn, log) = f.spawn();
    let allow = Allowlist::parse(Some("46130058")).unwrap();
    let account = session(&conn, ACCOUNT, &allow).await;
    let reason = send_pair(
        &account,
        &allow,
        &TestLedger::default(),
        &policy(),
        &plans(),
        1.,
    )
    .await
    .unwrap_err();
    assert!(reason.contains("DEMO_LEVEL_INVALIDATED"), "{reason}");
    assert!(log.lock().unwrap().orders.is_empty());
}

#[tokio::test]
async fn refuses_another_allowlisted_account_before_sending() {
    let other = 49_236_051;
    let (conn, log) = broker(other).spawn();
    let allow = Allowlist::parse(Some("46130058,49236051")).unwrap();
    let account = session(&conn, other, &allow).await;
    let ledger = TestLedger::default();
    let reason = send_pair(&account, &allow, &ledger, &policy(), &plans(), 1.)
        .await
        .unwrap_err();
    assert!(reason.contains("account not permitted"), "{reason}");
    assert!(log.lock().unwrap().orders.is_empty());
    assert!(ledger.keys.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejection_of_the_second_leg_cancels_the_first_accepted_order() {
    let p = plans();
    let broker = FakeBroker {
        reject_pending_key: Some(p[1].key.clone()),
        ..broker(ACCOUNT)
    };
    let (conn, log) = broker.spawn();
    let allow = Allowlist::parse(Some("46130058")).unwrap();
    let account = session(&conn, ACCOUNT, &allow).await;
    let ledger = TestLedger::default();
    let reason = send_pair(&account, &allow, &ledger, &policy(), &p, 1.)
        .await
        .unwrap_err();
    assert!(
        reason.contains("ORDER_REJECTED") && reason.contains("cancelled"),
        "{reason}"
    );
    assert!(account.reconcile().await.unwrap().order.is_empty());
    let events = ledger.events.lock().unwrap();
    let accepted = events
        .iter()
        .find(|e| e.kind == "ORDER_ACCEPTED" && e.entry_key.as_ref() == Some(&p[0].key))
        .unwrap()
        .order_id
        .unwrap();
    assert!(events
        .iter()
        .any(|e| e.kind == "ORDER_CANCELLED" && e.order_id == Some(accepted)));
    let log = log.lock().unwrap();
    assert_eq!(log.orders.len(), 2);
    assert_eq!(log.cancelled, [accepted]);
}
