use super::*;
use crate::{
    entry_guard::{EntryGuard, Signal, MAX_QUOTE_AGE},
    testkit::FakeBroker,
    trading::{
        send_s1_partial, EventRecord, Intent, IntentWrite, Ledger, ManagementAuthority, Policy,
        HEDGED,
    },
};
use jiaoyi_core::{allowlist::Allowlist, secret::Secret};
use std::{collections::HashMap, sync::Mutex, time::Duration};

const GRID: VolumeLimits = VolumeLimits {
    min: 100,
    step: 100,
    max: None,
    digits: 2,
};
const COST: Charges = Charges {
    swap_cost: 0.,
    commission: 0.,
};

fn ticket() -> Ticket {
    Ticket(
        Row {
            position: 77,
            symbol: "EURUSD".into(),
            buy: true,
            entry_e5: 10_000_000,
            lot_size: 10_000,
            volume: 900,
            max_close: 600,
            stop_e5: 9_700_000,
            target_e5: 10_300_000,
            prior_volume: None,
            cancelled_order: None,
        },
        ACCOUNT,
    )
}

fn window() -> DateTime<Utc> {
    DateTime::from_timestamp(Utc::now().timestamp().div_euclid(300) * 300, 0).unwrap()
}

fn fill() -> FirstFill {
    FirstFill {
        position: 77,
        symbol: "EURUSD".into(),
        volume: 600,
        price_e5: 10_200_000,
    }
}

#[test]
fn tp2_requires_a_separate_demo_batch_and_the_exact_prior_fill() {
    let mut t = ticket();
    assert!(second_tickets("[]", &[t.clone()]).is_none());
    for bad in [
        FirstFill {
            position: 78,
            ..fill()
        },
        FirstFill {
            symbol: "AUDUSD".into(),
            ..fill()
        },
        FirstFill {
            price_e5: 9_900_000,
            ..fill()
        },
        FirstFill {
            volume: 0,
            ..fill()
        },
        FirstFill {
            volume: 700,
            ..fill()
        },
        FirstFill {
            volume: 900,
            ..fill()
        },
    ] {
        assert!(t.residual(bad).is_none());
    }
    let second = t.residual(fill()).unwrap();
    assert!(second.prior_matches(900, 600, 102.));
    assert!(!second.prior_matches(800, 600, 102.));
    assert!(!second.prior_matches(900, 600, 102.00001));
    assert!(!second.prior_matches(900, 500, 102.));
    assert!(!second.prior_matches(900, 600, f64::NAN));
    assert!(second.residual(fill()).is_none());
    assert!(second.matches(77, Side::Buy, Some(100.), 300, Some(98.)));
    assert!(!second.matches(77, Side::Buy, Some(100.), 400, Some(98.)));
    t.1 = LIVE_ACCOUNT;
    assert!(t.residual(fill()).is_none());
    t.1 = ACCOUNT;
    t.0.symbol = "USDJPY".into();
    assert!(t
        .residual(FirstFill {
            symbol: "USDJPY".into(),
            ..fill()
        })
        .is_none());
}

#[test]
fn terminal_review_requires_incremental_profit_full_size_and_net_cost_coverage() {
    for buy in [true, false] {
        let mut t = ticket();
        t.0.buy = buy;
        let d = if buy { 1. } else { -1. };
        let side = if buy { Side::Buy } else { Side::Sell };
        t.0.stop_e5 = if buy { 9_700_000 } else { 10_300_000 };
        let second = t
            .residual(FirstFill {
                price_e5: if buy { 10_200_000 } else { 9_800_000 },
                ..fill()
            })
            .unwrap();
        let plan = |offset, fraction, fee| {
            second.plan(
                "s1:test",
                GRID,
                second.floor() + d * offset,
                100. - d,
                fraction,
                window(),
                fee,
                COST,
            )
        };
        assert!(plan(0., 1., 0.).is_none());
        assert!(plan(-0.01, 1., 0.).is_none());
        assert!(plan(0.5, 0.5, 0.).is_none());
        assert!(plan(0.5, 1., 10.).is_none());
        let mut part = plan(0.5, 1., 0.).unwrap();
        assert_eq!(part.key(), "s1-tp2:s1:test");
        assert_eq!(part.volume, 300);
        assert_eq!(part.volume, part.total);
        assert!(part.broker_target().is_none());
        assert!(!part.in_range(side, part.first - 0.01, part.first + 0.01));
        assert!(part.in_range(side, part.first, part.first));
        let S1Protection::Reviewed(p) = &part.terminal else {
            panic!()
        };
        let mut position = pb::ProtoOaPosition {
            position_id: 77,
            stop_loss: Some(100. - d),
            money_digits: Some(2),
            ..Default::default()
        };
        assert!(p.matches(&part, side, &position));
        position.take_profit = Some(104.);
        assert!(!p.matches(&part, side, &position));
        position.take_profit = None;
        part.volume = 200;
        assert!(!p.matches(&part, side, &position));
    }
}

#[test]
fn require_exact_batch_and_protected_position() {
    assert!(tickets("[]").is_none());
    assert!(tickets(&format!("[{}]", ["{}"; 8].join(","))).is_none());
    let t = ticket();
    assert!(t.matches(77, Side::Buy, Some(100.), 900, Some(97.)));
    assert!(!t.matches(78, Side::Buy, Some(100.), 900, Some(97.)));
    assert!(!t.matches(77, Side::Sell, Some(100.), 900, Some(97.)));
    assert!(!t.matches(77, Side::Buy, Some(100.01), 900, Some(97.)));
    assert!(!t.matches(77, Side::Buy, Some(100.), 800, Some(97.)));
    assert!(!t.matches(77, Side::Buy, Some(100.), 900, None));
    assert!(!t.matches(77, Side::Buy, Some(100.), 900, Some(96.99)));
}

#[test]
fn rounds_and_tests_both_legs_within_the_limit() {
    let t = ticket();
    let size = |stop, fraction, fee, cost| {
        t.plan("s1:test", GRID, 103., stop, fraction, window(), fee, cost)
            .map(|p| p.volume)
    };
    assert_eq!(size(99., 1. / 3., 0., COST), Some(300));
    assert_eq!(size(99., 2. / 3., 0., COST), Some(600));
    // At a worse stop the smaller slice would lose money after slippage.
    assert_eq!(size(97., 1. / 3., 0., COST), Some(500));
    assert_eq!(size(97., 1. / 3., 0.2, COST), Some(600));
    assert_eq!(size(97., 1. / 3., 1., COST), None);
    assert_eq!(
        size(
            97.,
            1. / 3.,
            0.,
            Charges {
                swap_cost: 9.,
                ..COST
            }
        ),
        None
    );
    assert_eq!(
        size(
            97.,
            1. / 3.,
            0.,
            Charges {
                commission: 5.,
                ..COST
            }
        ),
        None
    );
    assert_eq!(size(96., 0.5, 0., COST), None);
    assert!(t
        .plan("s1:test", GRID, 102.99, 99., 0.5, window(), 0., COST)
        .is_none());
    assert!(t
        .plan("s1:test", GRID, 103.001, 99., 0.5, window(), 0., COST)
        .is_none());
    let grid = VolumeLimits { min: 500, ..GRID };
    assert!(t
        .plan("s1:test", grid, 103., 99., 0.5, window(), 0., COST)
        .is_none());
    let mut full = t;
    full.0.max_close = 900;
    assert_eq!(
        full.plan("s1:test", grid, 103., 99., 0.5, window(), 0., COST)
            .unwrap()
            .volume,
        900
    );
}

#[test]
fn reviewed_quote_side_and_expiry_are_strict() {
    let at = window();
    let p = ticket()
        .plan("s1:test", GRID, 103., 99., 0.33, at, 0., COST)
        .unwrap();
    let S1Protection::Reviewed(ref review) = p.terminal else {
        panic!()
    };
    assert!(review.current(ACCOUNT, at));
    assert!(!review.current(ACCOUNT + 1, at));
    assert!(!review.current(ACCOUNT, at - chrono::Duration::seconds(1)));
    assert!(!review.current(ACCOUNT, at + chrono::Duration::minutes(5)));
    let guard = EntryGuard {
        connection_generation: 1,
        account_revision: 1,
        account_id: ACCOUNT,
        symbol_id: 22,
        side: Side::Buy,
        cost: None,
        signal: Signal::S1Partial(p.clone()),
        expires: tokio::time::Instant::now() + MAX_QUOTE_AGE,
    };
    let mut quote = crate::entry_guard::Quote {
        bid: Some((103., at)),
        ask: Some((103.01, at - chrono::Duration::milliseconds(1))),
    };
    let check =
        |q: &crate::entry_guard::Quote| guard.validate(Some(q), 1, at, tokio::time::Instant::now());
    assert!(check(&quote).is_err());
    quote.ask = Some((103.01, at));
    assert!(check(&quote).is_ok());
    assert!(!p.in_range(Side::Buy, 102.99, 103.01));
    assert!(p.in_range(Side::Buy, 103., 103.01));
    let mut t = ticket();
    t.0.buy = false;
    t.0.stop_e5 = 10_100_000;
    t.0.target_e5 = 9_700_000;
    let p = t
        .plan("s1:test", GRID, 97., 101., 0.5, at, 0., COST)
        .unwrap();
    assert!(!p.in_range(Side::Sell, 96.99, 97.01));
    assert!(p.in_range(Side::Sell, 96.99, 97.));
}

#[test]
fn live_requires_a_unique_trade_grant_and_matching_full_access_login() {
    let mut g = crate::TokenGrant {
        permission_scope: Some("SCOPE_TRADE".into()),
        accounts: vec![crate::GrantedAccount {
            ctid: LIVE_ACCOUNT,
            is_live: Some(true),
            trader_login: Some(LIVE_LOGIN),
        }],
    };
    assert!(live_grant(&g));
    g.accounts.push(g.accounts[0].clone());
    assert!(!live_grant(&g));
    g.accounts.pop();
    for flag in [None, Some(false)] {
        g.accounts[0].is_live = flag;
        assert!(!live_grant(&g));
    }
    g.accounts[0].is_live = Some(true);
    g.accounts[0].trader_login = Some(LIVE_LOGIN + 1);
    assert!(!live_grant(&g));
    g.accounts[0].trader_login = None;
    g.permission_scope = Some("SCOPE_VIEW".into());
    assert!(!live_grant(&g));
    let trader = pb::ProtoOaTrader {
        ctid_trader_account_id: LIVE_ACCOUNT,
        trader_login: Some(LIVE_LOGIN),
        account_type: Some(HEDGED),
        access_rights: Some(0),
        broker_name: Some("Pepperstone".into()),
        ..Default::default()
    };
    assert!(verify_account(LIVE_ACCOUNT, &trader).is_ok());
    assert!(verify_account(ACCOUNT, &trader).is_err());
    for invalid in [
        pb::ProtoOaTrader {
            trader_login: None,
            ..trader.clone()
        },
        pb::ProtoOaTrader {
            trader_login: Some(LIVE_LOGIN + 1),
            ..trader.clone()
        },
        pb::ProtoOaTrader {
            account_type: Some(1),
            ..trader.clone()
        },
        pb::ProtoOaTrader {
            access_rights: Some(3),
            ..trader.clone()
        },
        pb::ProtoOaTrader {
            broker_name: Some("Another broker".into()),
            ..trader.clone()
        },
        pb::ProtoOaTrader {
            ctid_trader_account_id: LIVE_ACCOUNT + 1,
            ..trader
        },
    ] {
        assert!(verify_account(LIVE_ACCOUNT, &invalid).is_err());
    }
}

#[test]
fn live_short_cannot_cross_accounts_change_grid_or_inherit_a_demo_ticket() {
    assert!(live_tickets("[{},{}]").is_none());
    let at = window();
    let mut t = ticket();
    t.1 = LIVE_ACCOUNT;
    t.0.buy = false;
    t.0.stop_e5 = 10_100_000;
    t.0.target_e5 = 9_700_000;
    t.0.max_close = 900;
    let plan = |grid| t.plan("s1:test", grid, 97., 101., 0.5, at, 0., COST);
    assert!(plan(GRID).is_none());
    let grid = VolumeLimits { min: 900, ..GRID };
    let part = plan(grid).unwrap();
    assert_eq!(part.volume, part.total);
    assert!(!part.in_range(Side::Sell, 96., 97.01));
    assert!(part.in_range(Side::Sell, 96.99, 97.));
    let S1Protection::Reviewed(protection) = &part.terminal else {
        panic!()
    };
    assert!(protection.current(LIVE_ACCOUNT, at));
    assert!(!protection.current(ACCOUNT, at));
    assert!(!protection.current(LIVE_ACCOUNT, at + chrono::Duration::minutes(5)));
    let mut p = pb::ProtoOaPosition {
        position_id: 77,
        price: Some(100.),
        stop_loss: Some(101.),
        money_digits: Some(2),
        trade_data: pb::ProtoOaTradeData {
            symbol_id: 1,
            volume: 900,
            trade_side: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(protection.matches(&part, Side::Sell, &p));
    let mut changed = part.clone();
    changed.first = 96.;
    assert!(!protection.matches(&changed, Side::Sell, &p));
    changed = part.clone();
    changed.limits.min = 100;
    assert!(!protection.matches(&changed, Side::Sell, &p));
    p.trade_data.symbol_id = 10027;
    assert!(!protection.matches(&part, Side::Sell, &p));
    p.trade_data.symbol_id = 1;
    p.take_profit = Some(96.);
    assert!(!protection.matches(&part, Side::Sell, &p));
    p.take_profit = None;
    p.swap = -10000;
    assert!(!protection.matches(&part, Side::Sell, &p));
    t.0.symbol = "ETHUSD".into();
    assert!(!t.instrument_matches(1));
    assert!(t.instrument_matches(10027));
}

#[test]
fn only_one_verified_zero_fill_cancellation_allows_a_fresh_live_eth_review() {
    let mut t = ticket();
    t.1 = LIVE_ACCOUNT;
    t.0.buy = false;
    t.0.symbol = "ETHUSD".into();
    t.0.max_close = 900;
    t.0.stop_e5 = 10_100_000;
    t.0.target_e5 = 9_700_000;
    let mut orders = pb::ProtoOaOrderListByPositionIdRes {
        ctid_trader_account_id: LIVE_ACCOUNT,
        order: vec![
            pb::ProtoOaOrder {
                order_id: 81,
                position_id: Some(77),
                order_status: 5,
                closing_order: Some(true),
                trade_data: pb::ProtoOaTradeData {
                    symbol_id: 10027,
                    trade_side: 1,
                    volume: 900,
                    ..Default::default()
                },
                executed_volume: Some(0),
                ..Default::default()
            },
            pb::ProtoOaOrder {
                order_id: 79,
                position_id: Some(77),
                order_status: pb::ProtoOaOrderStatus::OrderStatusFilled as i32,
                trade_data: pb::ProtoOaTradeData {
                    symbol_id: 10027,
                    trade_side: 2,
                    volume: 900,
                    ..Default::default()
                },
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut deals = pb::ProtoOaDealListByPositionIdRes {
        ctid_trader_account_id: LIVE_ACCOUNT,
        deal: vec![pb::ProtoOaDeal {
            position_id: 77,
            symbol_id: 10027,
            trade_side: 2,
            order_id: 79,
            deal_id: 16,
            deal_status: pb::ProtoOaDealStatus::Filled as i32,
            filled_volume: 900,
            ..Default::default()
        }],
        ..Default::default()
    };
    let replacement = t
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .unwrap();
    let plan = replacement
        .plan(
            "s1:test",
            VolumeLimits { min: 900, ..GRID },
            97.,
            101.,
            0.5,
            window(),
            0.,
            COST,
        )
        .unwrap();
    assert_eq!(plan.key(), "s1-tp1-recovery:s1:test");
    assert_eq!(plan.cancelled_order(), Some(81));
    assert!(replacement
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .is_none());
    assert!(t
        .after_zero_fill_cancel(82, 10027, &orders, &deals)
        .is_none());
    assert!(ticket()
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .is_none());
    for v in [None, Some(1), Some(900)] {
        orders.order[0].executed_volume = v;
        assert!(t
            .after_zero_fill_cancel(81, 10027, &orders, &deals)
            .is_none());
    }
    orders.order[0].executed_volume = Some(0);
    orders.has_more = true;
    assert!(t
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .is_none());
    orders.has_more = false;
    deals.has_more = true;
    assert!(t
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .is_none());
    deals.has_more = false;
    deals.deal[0].deal_status = pb::ProtoOaDealStatus::Rejected as i32;
    assert!(t
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .is_none());
    deals.deal[0].deal_status = pb::ProtoOaDealStatus::Filled as i32;
    orders.order[1].executed_volume = Some(800);
    assert!(t
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .is_none());
    orders.order[1].executed_volume = Some(900);
    deals.deal[0].order_id = 81;
    assert!(t
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .is_none());
    deals.deal[0].order_id = 79;
    let opening = orders.order.pop().unwrap();
    assert!(t
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .is_none());
    orders.order.push(opening);
    deals.deal.clear();
    assert!(t
        .after_zero_fill_cancel(81, 10027, &orders, &deals)
        .is_none());
}

#[derive(Default)]
struct Log(Mutex<Vec<String>>, i64);

impl Ledger for Log {
    fn admission_namespace(&self) -> String {
        format!("reviewed-{self:p}")
    }
    async fn margin_floor_pct(&self, _: i64) -> Result<f64, String> {
        Ok(250.)
    }
    async fn owns_position(&self, id: i64, pos: i64) -> Result<bool, String> {
        Ok(id == ACCOUNT && pos == 77)
    }
    async fn management_authority(&self, id: i64, pos: i64) -> Result<ManagementAuthority, String> {
        assert!(self.owns_position(id, pos).await?);
        Ok(ManagementAuthority {
            entry_key: "s1:test".into(),
            symbol_id: 22,
            side: Side::Buy,
            remaining_volume: self.1,
        })
    }
    async fn record_intent(&self, i: &Intent) -> Result<IntentWrite, String> {
        let mut keys = self.0.lock().unwrap();
        if keys.contains(&i.entry_key) {
            return Ok(IntentWrite::AlreadyRecorded);
        }
        keys.push(i.entry_key.clone());
        Ok(IntentWrite::Recorded)
    }
    async fn record_event(&self, _: &EventRecord) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn writer_checks_broker_protection_and_closes_once_leaving_the_stop() {
    writer_case(false).await;
}

#[tokio::test]
async fn writer_closes_only_the_residual_and_cannot_send_twice_after_reconnect() {
    writer_case(true).await;
}

async fn writer_case(second: bool) {
    let current = if second { 300 } else { 900 };
    let position = pb::ProtoOaPosition {
        position_id: 77,
        position_status: 1,
        price: Some(100.),
        stop_loss: Some(99.),
        money_digits: Some(2),
        trade_data: pb::ProtoOaTradeData {
            symbol_id: 22,
            volume: current,
            trade_side: 1,
            label: Some("jiaoyi-s1".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let broker = FakeBroker {
        account_id: ACCOUNT,
        trader: Some(pb::ProtoOaTrader {
            ctid_trader_account_id: ACCOUNT,
            trader_login: Some(crate::trading::demo::LOGIN),
            account_type: Some(HEDGED),
            access_rights: Some(0),
            ..Default::default()
        }),
        positions: Default::default(),
        pending_entries: Some(Default::default()), // fixture includes broker timestamps
        quotes: HashMap::from([(22, vec![(Some(10_300_000), Some(10_301_000))])]),
        ..Default::default()
    };
    let positions = broker.positions.clone();
    positions.lock().unwrap().push(position.clone());
    let (conn, log) = broker.spawn();
    let allow = Allowlist::parse(Some(&ACCOUNT.to_string())).unwrap();
    conn.application_auth("id", &Secret::new("secret"))
        .await
        .unwrap();
    let s = conn
        .account_auth(&allow.permit(ACCOUNT).unwrap(), &Secret::new("tok"))
        .await
        .unwrap();
    let mut spots = conn.spot_events();
    s.subscribe_spots(&[22]).await.unwrap();
    spots.recv().await.unwrap();
    let ledger = Log(Mutex::new(Vec::new()), current);
    let ticket = if second {
        ticket().residual(fill()).unwrap()
    } else {
        ticket()
    };
    let fraction = if second { 1. } else { 1. / 3. };
    let policy = Policy {
        edge: Ok(()),
        max_risk: f64::INFINITY,
    };
    let guard = || EntryGuard {
        connection_generation: conn.entry_generation(),
        account_revision: conn.entry_revision(ACCOUNT),
        account_id: ACCOUNT,
        symbol_id: 22,
        side: Side::Buy,
        cost: None,
        signal: Signal::S1Partial(
            ticket
                .plan("s1:test", GRID, 103., 99., fraction, window(), 0., COST)
                .unwrap(),
        ),
        expires: tokio::time::Instant::now() + MAX_QUOTE_AGE,
    };
    let send =
        async |g| send_s1_partial(&s, &allow, &ledger, &policy, &g, Duration::from_secs(1)).await;
    for changed in [
        pb::ProtoOaPosition {
            take_profit: Some(106.),
            ..position.clone()
        },
        pb::ProtoOaPosition {
            stop_loss: Some(98.),
            ..position.clone()
        },
        pb::ProtoOaPosition {
            swap: -9_999,
            ..position.clone()
        },
        pb::ProtoOaPosition {
            trade_data: pb::ProtoOaTradeData {
                label: None,
                ..position.trade_data.clone()
            },
            ..position.clone()
        },
    ] {
        positions.lock().unwrap()[0] = changed;
        assert!(send(guard()).await.is_err());
    }
    assert!(log.lock().unwrap().closes.is_empty());
    assert!(ledger.0.lock().unwrap().is_empty());
    positions.lock().unwrap()[0] = position.clone();
    send(guard()).await.unwrap();
    if second {
        assert!(positions.lock().unwrap().is_empty());
    } else {
        assert_eq!(positions.lock().unwrap()[0].trade_data.volume, 600);
        assert_eq!(positions.lock().unwrap()[0].stop_loss, Some(99.));
    }
    // Simulate stale broker state after reconnect. Durable intent wins.
    *positions.lock().unwrap() = vec![position];
    assert!(send(guard()).await.is_err());
    assert_eq!(
        *ledger.0.lock().unwrap(),
        [if second {
            "s1-tp2:s1:test"
        } else {
            "s1-tp1:s1:test"
        }]
    );
    let sent = log.lock().unwrap();
    assert_eq!(sent.closes.len(), 1);
    assert_eq!(sent.closes[0].volume, 300);
    assert!(sent.amends.is_empty());
}
