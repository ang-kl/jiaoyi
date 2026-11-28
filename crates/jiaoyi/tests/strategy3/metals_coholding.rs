use super::*;
use jiaoyi_core::strategy3::{production_sessions as prod, sessions::SessionRule};

pub(super) const GOLD: i64 = BTC;
pub(super) const SILVER: i64 = BTC + 1;

/// The two symbols share a synthetic USD price scale, so both directions use
/// the same impulse, spread, stop distance, and retest. Native-session bars
/// and the executable opening quotes go through the normal preparation code.
pub(super) async fn pair_fixture(
    pool: &PgPool,
    names: [&str; 2],
    class: AssetClass,
) -> (FakeBroker, Session) {
    market_fixture(pool, names, class, true).await
}

pub(super) async fn market_fixture(
    pool: &PgPool,
    names: [&str; 2],
    class: AssetClass,
    with_pullback_history: bool,
) -> (FakeBroker, Session) {
    market_fixture_for_account(pool, names, class, with_pullback_history, DEMO).await
}

pub(super) async fn market_fixture_for_account(
    pool: &PgPool,
    names: [&str; 2],
    class: AssetClass,
    with_pullback_history: bool,
    account: i64,
) -> (FakeBroker, Session) {
    store::upsert_account(pool, account, Environment::Demo)
        .await
        .unwrap();
    store::history::record_account_snapshot(
        pool,
        &store::history::AccountSnapshot {
            account_id: account,
            trader_login: None,
            deposit_asset_id: 1,
            balance: 1_000_000,
            money_digits: Some(2),
            registration_at: None,
            raw: vec![],
        },
    )
    .await
    .unwrap();
    let session = london_fixture();
    let mut broker = fake((60_455.0, 60_460.0));
    broker.account_id = account;
    broker.trader.as_mut().unwrap().ctid_trader_account_id = account;
    broker.grant.as_mut().unwrap()[0].ctid = account;
    settings::change(
        pool,
        "trading.margin_level_floor_pct",
        None,
        Some(json!(250)),
        "test",
        "exercise the production margin floor",
    )
    .await
    .unwrap();
    settings::change(
        pool,
        "universe.symbols",
        Some(account),
        Some(json!(
            names.map(|name| json!({"name":name,"class":class.as_str()}))
        )),
        "test",
        "paired market",
    )
    .await
    .unwrap();
    store::ticks::ensure_partitions(pool, session.open.date_naive(), 1)
        .await
        .unwrap();
    let run = store::start_run(pool, account).await.unwrap();
    for (id, name) in [GOLD, SILVER].into_iter().zip(names) {
        broker
            .light_symbols
            .iter_mut()
            .find(|s| s.symbol_id == id)
            .unwrap()
            .symbol_name = Some(name.to_owned());
        let metadata = broker.symbols.iter().find(|s| s.symbol_id == id).unwrap();
        store::upsert_symbol(
            pool,
            &loader::symbol_row(account, name, class, Some(true), metadata, Utc::now()),
        )
        .await
        .unwrap();
        let moment = (Utc::now() - Duration::days(1)).timestamp_millis();
        let commission_sample = ProtoOaDeal {
            deal_id: id,
            order_id: id,
            position_id: id,
            symbol_id: id,
            volume: 100,
            filled_volume: 100,
            trade_side: 1,
            deal_status: 2,
            create_timestamp: moment,
            execution_timestamp: moment,
            execution_price: Some(OPEN),
            commission: Some(-300),
            money_digits: Some(2),
            ..Default::default()
        };
        store::history::upsert_deals(
            pool,
            account,
            &[history::deal_row(&commission_sample)],
            Utc::now(),
        )
        .await
        .unwrap();
        store::record_resolution(
            pool,
            run,
            account,
            name,
            class,
            &Resolution::Resolved { symbol_id: id },
        )
        .await
        .unwrap();
        if with_pullback_history {
            let Some(SessionRule::Production(market)) = prod::rule_for(name, class) else {
                panic!("expected a registered production market for {name}");
            };
            assert!(prod::windows_on(market, session.date).contains(&session));
            let mut history = Vec::new();
            for prior in prod::same_slot_before(market, session.open, 20) {
                for minute in (0..(prior.close - prior.open).num_minutes()).step_by(30) {
                    history.push(m30_bar(
                        prior.open + Duration::minutes(minute),
                        e5(OPEN),
                        e5(OPEN + 500.0),
                        e5(OPEN - 500.0),
                        e5(OPEN + 450.0),
                        100,
                    ));
                }
            }
            broker.m30_bars.insert(id, history);
        }
        broker.fill_quotes.insert(id, (60_455.0, 60_460.0));
        store::ticks::insert(
            pool,
            &[store::ticks::TickRow {
                account_id: account,
                session_id: format!("native-opening-{id}"),
                seq: 0,
                broker_symbol_id: id,
                received_at: session.open,
                broker_timestamp: Some(session.open.timestamp_millis()),
                bid_e5: Some(e5(OPEN - 2.5)),
                ask_e5: Some(e5(OPEN + 2.5)),
            }],
        )
        .await
        .unwrap();
    }
    store::finish_run(
        pool,
        run,
        "ok",
        &store::RunSummary {
            listed_symbols: Some(
                json!([{"id":GOLD,"quote_asset_id":1},{"id":SILVER,"quote_asset_id":1}]),
            ),
            assets: Some(json!([{"asset_id":1,"name":"USD"}])),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    (broker, session)
}

pub(super) async fn metal_fixture(pool: &PgPool) -> (FakeBroker, Session) {
    pair_fixture(pool, ["XAUUSD", "XAGUSD"], AssetClass::Metal).await
}

async fn coholding_fills(pool: &PgPool, env: Environment, first: i64, second: i64) {
    let (mut f, session) = metal_fixture(pool).await;
    f.grant.as_mut().unwrap()[0].is_live = Some(env == Environment::Live);
    store::upsert_account(pool, DEMO, env).await.unwrap();
    let at = session.open + Duration::minutes(30);
    with_trader!(pool, f, env, |t, log| {
        // Arm both independently. The second arm must survive the first fill.
        for id in [second, first] {
            t.on_quote(id, Some(60_912.5), Some(60_917.5), at)
                .await
                .unwrap();
            assert!(
                t.syms[&id].pullback.is_some(),
                "{:?}",
                decisions(pool).await
            );
        }
        let armed_at = t.syms[&second].pullback.unwrap().armed_at;
        for (idx, id) in [first, second].into_iter().enumerate() {
            let ts = at + Duration::milliseconds(100 * idx as i64);
            t.on_quote(
                id,
                Some(60_380.885),
                Some(60_385.885),
                ts + Duration::milliseconds(10),
            )
            .await
            .unwrap();
            assert_eq!(orders(&log).len(), idx, "a touch is not a turn");
            t.on_quote(
                id,
                Some(60_455.0),
                Some(60_460.0),
                ts + Duration::milliseconds(20),
            )
            .await
            .unwrap();
            assert_eq!(orders(&log).len(), idx + 1, "{:?}", decisions(pool).await);
            t.reconcile(ts + Duration::milliseconds(21)).await.unwrap();
            assert!(
                t.own.values().any(|p| p.symbol_id == id),
                "broker fill must be independently owned"
            );
            if idx == 0 {
                assert_eq!(t.syms[&second].pullback.unwrap().armed_at, armed_at);
                let persisted: serde_json::Value = sqlx::query_scalar(
                    "SELECT detail->'state' FROM trading_decisions
                     WHERE account_id=$1 AND symbol=$2 AND kind='s3_pullback_state'
                     ORDER BY id DESC LIMIT 1",
                )
                .bind(DEMO)
                .bind(&t.syms[&second].name)
                .fetch_one(pool)
                .await
                .unwrap();
                assert_eq!(
                    persisted["armed_at"],
                    json!(armed_at),
                    "the first fill must not tombstone the sibling arm"
                );
            }
        }
        let broker = log.lock().unwrap();
        assert_eq!(
            broker
                .orders
                .iter()
                .map(|r| r.symbol_id)
                .collect::<Vec<_>>(),
            [first, second]
        );
        assert!(broker
            .orders
            .iter()
            .all(|r| r.relative_stop_loss.is_some() && r.relative_take_profit.is_some()));
        assert!(broker.closes.is_empty());
        assert_eq!(t.own.len(), 2);
    });
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn demo_owned_silver_and_armed_gold_fill_together(pool: PgPool) {
    coholding_fills(&pool, Environment::Demo, SILVER, GOLD).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn live_owned_silver_and_armed_gold_fill_together(pool: PgPool) {
    coholding_fills(&pool, Environment::Live, SILVER, GOLD).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn live_owned_gold_and_armed_silver_fill_together(pool: PgPool) {
    coholding_fills(&pool, Environment::Live, GOLD, SILVER).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn demo_owned_gold_and_armed_silver_fill_together(pool: PgPool) {
    coholding_fills(&pool, Environment::Demo, GOLD, SILVER).await;
}

async fn prepared_coholding(pool: &PgPool, env: Environment) {
    use jiaoyi_ctrader::messages::ProtoOaSpotEvent;
    use std::time::Duration as StdDuration;

    let (mut fake, window) = metal_fixture(pool).await;
    fake.grant.as_mut().unwrap()[0].is_live = Some(env == Environment::Live);
    store::upsert_account(pool, DEMO, env).await.unwrap();
    let (spots, _) = tokio::sync::broadcast::channel(64);
    fake.spot_events = Some(spots.clone());
    let (conn, log) = fake.spawn();
    let session = loader::authorise(pool, &conn, &broker(), &permitted())
        .await
        .unwrap();
    let mut ends = conn.session_ends();
    let list = allowlist();
    let (stop, mut shutdown) = shutdown::channel();
    let live = trading::LivenessMap::default();
    let offset = window.open + Duration::minutes(30) - Utc::now();
    let actor = strategy3::run_session_with_policy(
        pool,
        &list,
        env,
        &session,
        &live,
        &mut ends,
        &mut shutdown,
        offset,
        ALL_ENTRIES,
    );
    tokio::pin!(actor);
    let quote = |id, mid| {
        spots
            .send(ProtoOaSpotEvent {
                ctid_trader_account_id: DEMO,
                symbol_id: id,
                bid: Some(e5(mid - 2.5) as u64),
                ask: Some(e5(mid + 2.5) as u64),
                ..Default::default()
            })
            .unwrap();
    };
    let exercise = async {
        let mut after = Utc::now();
        for (id, symbol) in [(SILVER, "XAGUSD"), (GOLD, "XAUUSD")] {
            // Wait for an actual, published successful warm plan. For gold its
            // completion timestamp must postdate silver's durable broker fill.
            loop {
                quote(SILVER, if id == SILVER { 60_915.0 } else { 60_457.5 });
                quote(GOLD, 60_915.0);
                tokio::time::sleep(StdDuration::from_millis(25)).await;
                let snapshot = live.lock().unwrap();
                let prep = snapshot
                    .get(&DEMO)
                    .and_then(|l| l.triggers.get(symbol))
                    .map(|s| &s["entry_preparation"]);
                if prep.is_some_and(|p| {
                    p["prepared_now"] == true
                        && p["last_completed_attempt"]["completed_at"]
                            .as_str()
                            .and_then(|s| s.parse::<DateTime<Utc>>().ok())
                            .is_some_and(|t| t >= after)
                }) {
                    break;
                }
            }
            quote(id, 60_383.385);
            tokio::time::timeout(StdDuration::from_secs(5), async {
                loop {
                    let touched: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM trading_decisions WHERE account_id=$1
                         AND symbol=$2 AND kind='s3_pullback_state' AND reason='pullback_zone_touched')",
                    )
                    .bind(DEMO)
                    .bind(symbol)
                    .fetch_one(pool)
                    .await
                    .unwrap();
                    if touched {
                        break;
                    }
                    tokio::time::sleep(StdDuration::from_millis(10)).await;
                }
            }).await.expect("actor records the band touch before the later turn");
            quote(id, 60_457.5);
            loop {
                let filled: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM strategy3_fills f
                     JOIN strategy3_orders o USING(account_id,entry_key)
                     WHERE f.account_id=$1 AND f.symbol=$2 AND f.kind='open'
                       AND f.outcome='filled' AND o.detail->'prepared_admission' IS NOT NULL)",
                )
                .bind(DEMO)
                .bind(symbol)
                .fetch_one(pool)
                .await
                .unwrap();
                if filled {
                    break;
                }
                tokio::time::sleep(StdDuration::from_millis(10)).await;
            }
            after = Utc::now();
        }
        stop.fire();
    };
    tokio::select! {
        result = &mut actor => panic!("actor stopped before both prepared fills: {result:?}"),
        result = tokio::time::timeout(StdDuration::from_secs(25),exercise) => {
            if result.is_err() {
                panic!("timed out waiting for prepared fills: {:?}; {:?}", decisions(pool).await, live.lock().unwrap().get(&DEMO).map(|l|&l.triggers));
            }
        }
    }
    actor.await.unwrap();
    let book = log.lock().unwrap();
    assert_eq!(
        book.orders.iter().map(|r| r.symbol_id).collect::<Vec<_>>(),
        [SILVER, GOLD]
    );
    assert!(book.closes.is_empty());
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn live_gold_uses_a_fresh_background_admission_after_silver_fills(pool: PgPool) {
    prepared_coholding(&pool, Environment::Live).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn demo_gold_uses_a_fresh_background_admission_after_silver_fills(pool: PgPool) {
    prepared_coholding(&pool, Environment::Demo).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn live_gold_fills_with_an_accounted_pending_silver_market_order(pool: PgPool) {
    use jiaoyi_ctrader::messages::{ProtoOaOrder, ProtoOaReconcileRes};
    let (mut broker, window) = metal_fixture(&pool).await;
    broker.grant.as_mut().unwrap()[0].is_live = Some(true);
    store::upsert_account(&pool, DEMO, Environment::Live)
        .await
        .unwrap();
    let key = "s3:test:pending-silver";
    sqlx::query(
        "INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,symbol_id,side,volume,relative_stop,risk,max_risk)
         VALUES($1,$2,'pending-silver','open',$3,'sell',100,100000,1,1)",
    )
    .bind(DEMO).bind(key).bind(SILVER).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO trading_events(account_id,entry_key,client_msg_id,payload_type,kind,order_id,label,raw,received_at)
         VALUES($1,$2,'pending-silver',2126,'ORDER_ACCEPTED',33,'jiaoyi-s3',''::bytea,now())",
    )
    .bind(DEMO).bind(key).execute(&pool).await.unwrap();

    // As for an accepted native market order, the broker confirms its relative
    // stop and unfilled volume without assigning a trigger price.
    let book = ProtoOaReconcileRes {
        ctid_trader_account_id: DEMO,
        order: vec![ProtoOaOrder {
            order_id: 33,
            order_type: 1,
            order_status: 1,
            trade_data: ProtoOaTradeData {
                symbol_id: SILVER,
                trade_side: 2,
                volume: 100,
                label: Some(strategy3::LABEL.into()),
                ..Default::default()
            },
            client_order_id: Some(key.into()),
            relative_stop_loss: Some(100_000),
            executed_volume: Some(0),
            ..Default::default()
        }],
        ..Default::default()
    };
    broker.scripted_books.lock().unwrap().extend(vec![book; 64]);
    let at = window.open + Duration::minutes(30);
    with_trader!(&pool, broker, Environment::Live, |t, log| {
        t.on_quote(SILVER, Some(60_912.5), Some(60_917.5), at)
            .await
            .unwrap();
        t.on_quote(GOLD, Some(60_912.5), Some(60_917.5), at)
            .await
            .unwrap();
        assert!(t.syms[&GOLD].pullback.is_some());
        t.on_quote(
            GOLD,
            Some(60_380.885),
            Some(60_385.885),
            at + Duration::milliseconds(10),
        )
        .await
        .unwrap();
        t.on_quote(
            GOLD,
            Some(60_455.0),
            Some(60_460.0),
            at + Duration::milliseconds(20),
        )
        .await
        .unwrap();
        let sent = orders(&log);
        assert_eq!(sent.len(), 1, "{:?}", decisions(&pool).await);
        assert_eq!(log.lock().unwrap().orders[0].symbol_id, GOLD);
        let fills: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM trading_events WHERE account_id=$1 AND symbol_id=$2
             AND kind='ORDER_FILLED' AND label='jiaoyi-s3' AND position_id>0 AND volume>0",
        )
        .bind(DEMO)
        .bind(GOLD)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(fills, 1, "the broker must confirm the gold fill");
    });
}
