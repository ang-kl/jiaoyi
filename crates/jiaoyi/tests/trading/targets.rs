//! Synthetic prices, accounts and risk multiples only. No broker connection.
use super::*;

async fn configure(pool: &PgPool) {
    set(pool, "trading.s1_tp1_pct_r", json!(50)).await;
    set(pool, "trading.s1_tp2_pct_r", json!(100)).await;
    set(pool, "trading.s1_tp1_close_pct", json!(50)).await;
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn s1_targets_preserve_tp2_and_stop_across_a_single_tp1_and_restart(pool: PgPool) {
    loaded(&pool).await;
    configure(&pool).await;
    let mut f = fake(vec![(3608., 3611.)]);
    let opened = trade(&pool, &f, 2, Environment::Demo).await;
    let entry = opened.lock().unwrap().orders.clone();
    assert_eq!(entry.len(), 1, "{:?}", decisions(&pool).await);
    assert_eq!(entry[0].relative_stop_loss, Some(12_000_000));
    assert_eq!(entry[0].relative_take_profit, Some(12_000_000));
    assert_eq!(entry[0].volume, 5);
    let p = f.positions.lock().unwrap()[0].clone();
    assert_eq!((p.stop_loss, p.take_profit), (Some(3491.), Some(3731.)));
    // Restart after both a configuration change and a pause. The original plan
    // still owns the exit. A high ask alone cannot trigger the partial.
    set(&pool, "trading.s1_tp1_close_pct", json!(0)).await;
    owner_sets_pause(&pool, 1).await;
    f.quotes.clear();
    f.quote_sequence = vec![
        (0, ETH, q(3669., 3672.)),
        (700, ETH, q(3671., 3673.)),
        (1900, ETH, q(3690., 3692.)),
    ];
    let log = trade(&pool, &f, 4, Environment::Demo).await;
    let seen = log.lock().unwrap().clone();
    let records = decisions(&pool).await;
    assert!(seen.orders.is_empty());
    assert_eq!(seen.closes.len(), 1, "{records:?}");
    assert_eq!(
        (seen.closes[0].position_id, seen.closes[0].volume),
        (p.position_id, 2)
    );
    assert!(seen.amends.iter().all(|a| a.take_profit == Some(3731.)));
    let remaining = f.positions.lock().unwrap()[0].clone();
    assert_eq!(remaining.trade_data.volume, 3);
    assert_eq!(remaining.take_profit, Some(3731.));
    assert!(remaining.stop_loss > p.stop_loss);
    let receipt: (i64, f64, String) = sqlx::query_as(
        "SELECT volume,decision_price,outcome FROM strategy1_fills WHERE kind='tp1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipt, (2, 3671., "filled".into()));
    let retry = trade(&pool, &f, 3, Environment::Demo).await;
    assert!(retry.lock().unwrap().closes.is_empty());
    assert_eq!(f.positions.lock().unwrap()[0].trade_data.volume, 3);
    assert!(decisions(&pool)
        .await
        .iter()
        .any(|(_, s)| s.contains("tp2_verified_tp1_intent_recorded")));
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn s1_targets_minimum_live_volume_sends_only_broker_tp1(pool: PgPool) {
    loaded(&pool).await;
    trading::apply_seed(&pool, trading::SEED_FILE)
        .await
        .unwrap();
    configure(&pool).await;
    let mut f = fake_on(&[ETH], 4750);
    f.trader.as_mut().unwrap().balance = 3_898;
    f.fill_quotes.insert(ETH, (3636., 3638.));
    f.quote_sequence = vec![(0, ETH, q(3636., 3638.)), (500, ETH, q(3781., 3782.))];
    let log = trade(&pool, &f, 3, Environment::Live).await;
    let seen = log.lock().unwrap().clone();
    let records = decisions(&pool).await;
    assert_eq!(seen.orders.len(), 1, "{records:?}");
    assert_eq!(seen.orders[0].volume, 1);
    assert_eq!(seen.orders[0].relative_stop_loss, Some(28_500_000));
    assert_eq!(seen.orders[0].relative_take_profit, Some(14_250_000));
    assert!(seen.closes.is_empty());
    assert!(records
        .iter()
        .any(|(_, s)| s.contains("single_tp1_verified")));
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn s1_targets_do_not_retrofit_existing_positions_or_leak_between_accounts(pool: PgPool) {
    loaded(&pool).await;
    assert!(settings::change(
        &pool,
        "trading.s1_tp1_close_pct",
        None,
        Some(json!(50)),
        "test",
        "global"
    )
    .await
    .is_err());
    set(&pool, "trading.s1_tp1_pct_r", json!(50)).await;
    settings::change(
        &pool,
        "trading.s1_tp1_close_pct",
        Some(LIVE),
        Some(json!(50)),
        "test",
        "isolated",
    )
    .await
    .unwrap();
    let mut f = fake(vec![(3608., 3611.)]);
    let opened = trade(&pool, &f, 2, Environment::Demo).await;
    assert_eq!(opened.lock().unwrap().orders[0].relative_take_profit, None);
    configure(&pool).await;
    f.quotes.clear();
    f.quote_sequence = vec![(0, ETH, q(3680., 3681.))];
    let log = trade(&pool, &f, 2, Environment::Demo).await;
    assert!(log.lock().unwrap().closes.is_empty());
    assert!(f.positions.lock().unwrap()[0].take_profit.is_none());
    assert!(decisions(&pool)
        .await
        .iter()
        .any(|(_, s)| s.contains("trailing_only_no_target_plan")));
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn s1_targets_missing_or_changed_protection_disarms_tp1(pool: PgPool) {
    loaded(&pool).await;
    configure(&pool).await;
    let mut f = fake(vec![(3608., 3611.)]);
    trade(&pool, &f, 2, Environment::Demo).await;
    f.quotes.clear();
    f.quote_sequence = vec![(0, ETH, q(3680., 3681.))];
    for (tp, reason) in [
        (None, "broker_target_missing"),
        (Some(3900.), "broker_target_mismatch"),
    ] {
        f.positions.lock().unwrap()[0].take_profit = tp;
        let log = trade(&pool, &f, 2, Environment::Demo).await;
        let records = decisions(&pool).await;
        assert!(log.lock().unwrap().closes.is_empty(), "{records:?}");
        assert_eq!(f.positions.lock().unwrap()[0].take_profit, tp);
        assert!(
            records.iter().any(|(_, s)| s.contains(reason)),
            "{records:?}"
        );
    }
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn s1_targets_uncertain_close_is_never_repeated_on_restart(pool: PgPool) {
    loaded(&pool).await;
    configure(&pool).await;
    set(&pool, "trading.order_wait_secs", json!(1)).await;
    let mut f = fake(vec![(3608., 3611.)]);
    trade(&pool, &f, 2, Environment::Demo).await;
    f.quotes.clear();
    f.quote_sequence = vec![(0, ETH, q(3671., 3672.))];
    f.close_reply_gate = Some(std::sync::Arc::new(tokio::sync::Semaphore::new(0)));
    let first = trade(&pool, &f, 3, Environment::Demo).await;
    assert_eq!(first.lock().unwrap().closes.len(), 1);
    assert_eq!(f.positions.lock().unwrap()[0].trade_data.volume, 5);
    f.close_reply_gate.take().unwrap().close();
    f.quote_sequence = vec![(0, ETH, q(3680., 3681.))];
    let restart = trade(&pool, &f, 2, Environment::Demo).await;
    assert!(restart.lock().unwrap().closes.is_empty());
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM trading_intents WHERE kind='close'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(attempts, 1);
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn s1_targets_incomplete_opt_in_never_opens_without_a_target(pool: PgPool) {
    loaded(&pool).await;
    set(&pool, "trading.s1_tp1_close_pct", json!(50)).await;
    let f = fake(vec![(3608., 3611.)]);
    let log = trade(&pool, &f, 2, Environment::Demo).await;
    assert!(log.lock().unwrap().orders.is_empty());
    assert!(decisions(&pool)
        .await
        .iter()
        .any(|(k, _)| k == "s1_target_refused"));
}

const DESIGNATED: i64 = 46_130_058;

async fn designated(pool: &PgPool, env: Environment) -> FakeBroker {
    let (account, login) = match env {
        Environment::Demo => (DESIGNATED, 5_203_012),
        Environment::Live => (LIVE, 1_251_442),
    };
    loaded_for(
        pool,
        account,
        env,
        &[(ETH, "ETHUSD", AssetClass::Crypto, 1)],
    )
    .await;
    trading::apply_seed(pool, trading::SEED_FILE).await.unwrap();
    let mut f = fake(vec![(3608., 3611.)]);
    f.account_id = account;
    f.grant = Some(vec![GrantEntry {
        ctid: account,
        is_live: Some(env == Environment::Live),
        login: Some(login),
    }]);
    let trader = f.trader.as_mut().unwrap();
    trader.ctid_trader_account_id = account;
    trader.trader_login = Some(login);
    trader.broker_name = Some("Pepperstone".into());
    trader.access_rights = Some(0);
    f.assets = vec![(1, "USD".to_string())];
    f.pending_entries = Some(Default::default());
    f.light_symbols[0].symbol_name = Some("ETHUSD".into());
    f.symbols = vec![ProtoOaSymbol {
        symbol_id: ETH,
        digits: 2,
        pip_position: 2,
        min_volume: Some(1),
        step_volume: Some(1),
        tp_distance: Some(1),
        ..Default::default()
    }];
    f
}

async fn assert_automatic(pool: &PgPool, env: Environment) {
    let f = designated(pool, env).await;
    let log = trade(pool, &f, 2, env).await;
    let orders = log.lock().unwrap().orders.clone();
    let notes: Vec<(String, String)> =
        sqlx::query_as("SELECT kind,reason FROM trading_decisions ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(orders.len(), 1, "{notes:?}");
    assert_eq!(orders[0].relative_take_profit, Some(12_000_000));
    assert_eq!(orders[0].relative_take_profit, orders[0].relative_stop_loss);
    assert_eq!(f.positions.lock().unwrap()[0].take_profit, Some(3731.));
    assert!(
        notes.iter().any(|(_, s)| s.contains("single_tp1_verified")),
        "{notes:?}"
    );
    let saved: serde_json::Value =
        sqlx::query_scalar("SELECT s1_take_profit FROM trading_intents WHERE kind='open'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(saved["broker_e5"], 12_000_000);
    assert_eq!(saved["partial"], serde_json::Value::Null);
}
#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_demo_tp_is_on_the_opening_frame(pool: PgPool) {
    assert_automatic(&pool, Environment::Demo).await;
}
#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_live_tp_is_on_the_opening_frame(pool: PgPool) {
    assert_automatic(&pool, Environment::Live).await;
}

async fn history(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT kind,reason FROM trading_decisions WHERE account_id=$1 ORDER BY id")
        .bind(DESIGNATED)
        .fetch_all(pool)
        .await
        .unwrap()
}

fn restart_quotes(f: &mut FakeBroker) {
    // The scripted broker timestamps the subscription snapshot. Its delayed
    // quote sequence has no broker timestamp and must not permit an amend.
    f.quotes.insert(ETH, vec![q(3609., 3611.)]);
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_restores_missing_tp_once_preserving_tighter_stop(pool: PgPool) {
    let mut f = designated(&pool, Environment::Demo).await;
    trade(&pool, &f, 2, Environment::Demo).await;
    {
        let mut positions = f.positions.lock().unwrap();
        positions[0].take_profit = None;
        positions[0].stop_loss = Some(3540.);
    }
    restart_quotes(&mut f);
    let log = trade(&pool, &f, 5, Environment::Demo).await;
    let seen = log.lock().unwrap().clone();
    let records = history(&pool).await;
    assert_eq!(seen.amends.len(), 1, "{records:?}");
    assert_eq!(
        (seen.amends[0].stop_loss, seen.amends[0].take_profit),
        (Some(3540.), Some(3731.))
    );
    assert!(seen.orders.is_empty() && seen.closes.is_empty());
    assert!(records
        .iter()
        .any(|(_, m)| m.contains("broker_target_missing")));
    assert!(
        records
            .iter()
            .any(|(_, m)| m.contains("native=native_full_tp_verified")),
        "{records:?}"
    );
    // Simulate disappearing protection after a persisted request.
    f.positions.lock().unwrap()[0].take_profit = None;
    let retry = trade(&pool, &f, 4, Environment::Demo).await;
    assert!(retry.lock().unwrap().amends.is_empty());
    assert!(history(&pool)
        .await
        .iter()
        .any(|(_, s)| s.contains("native_tp_missing_after_intent")));
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_leaves_existing_different_tp_alone(pool: PgPool) {
    let mut f = designated(&pool, Environment::Demo).await;
    trade(&pool, &f, 2, Environment::Demo).await;
    f.positions.lock().unwrap()[0].take_profit = Some(3812.);
    restart_quotes(&mut f);
    let log = trade(&pool, &f, 4, Environment::Demo).await;
    assert!(log.lock().unwrap().amends.is_empty());
    assert!(history(&pool)
        .await
        .iter()
        .any(|(_, m)| m.contains("broker_target_mismatch")));
    assert_eq!(f.positions.lock().unwrap()[0].take_profit, Some(3812.));
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_legacy_tp_uses_original_r_only_after_opt_out_removed(pool: PgPool) {
    let mut f = designated(&pool, Environment::Demo).await;
    settings::change(
        &pool,
        "trading.s1_tp1_close_pct",
        Some(DESIGNATED),
        Some(json!(0)),
        "test",
        "opt out",
    )
    .await
    .unwrap();
    let log = trade(&pool, &f, 2, Environment::Demo).await;
    assert_eq!(log.lock().unwrap().orders[0].relative_take_profit, None);
    assert!(f.positions.lock().unwrap()[0].take_profit.is_none());
    f.positions.lock().unwrap()[0].stop_loss = Some(3550.);
    settings::change(
        &pool,
        "trading.s1_tp1_close_pct",
        Some(DESIGNATED),
        None,
        "test",
        "enable automatic",
    )
    .await
    .unwrap();
    restart_quotes(&mut f);
    let log = trade(&pool, &f, 5, Environment::Demo).await;
    let seen = log.lock().unwrap().clone();
    let notes = history(&pool).await;
    assert_eq!(seen.amends.len(), 1, "{notes:?}");
    assert_eq!(
        (seen.amends[0].stop_loss, seen.amends[0].take_profit),
        (Some(3550.), Some(3731.))
    );
    assert!(notes
        .iter()
        .any(|(_, m)| m.contains("native_full_tp_verified")));
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_never_replaces_a_linked_tp_or_interferes_with_an_uncertain_close(pool: PgPool) {
    use jiaoyi_ctrader::messages::ProtoOaOrder;
    let mut f = designated(&pool, Environment::Demo).await;
    trade(&pool, &f, 2, Environment::Demo).await;
    restart_quotes(&mut f);
    let id = {
        let mut positions = f.positions.lock().unwrap();
        positions[0].take_profit = None;
        positions[0].stop_loss = Some(3540.);
        positions[0].position_id
    };
    f.pending_entries
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .push(ProtoOaOrder {
            position_id: Some(id),
            order_type: 4, // STOP_LOSS_TAKE_PROFIT
            take_profit: Some(3812.),
            ..Default::default()
        });
    let log = trade(&pool, &f, 5, Environment::Demo).await;
    assert!(log.lock().unwrap().amends.is_empty());
    let notes = history(&pool).await;
    assert!(
        notes.iter().any(|(k, m)| k == "s1_native_tp_refused"
            && m.contains("protection or closing order changed")),
        "{notes:?}"
    );
    f.pending_entries.as_ref().unwrap().lock().unwrap().clear();
    sqlx::query(
        "INSERT INTO trading_intents (account_id,entry_key,client_msg_id,kind,position_id,max_risk)
        VALUES ($1,'other-close','other','close',$2,0)",
    )
    .bind(DESIGNATED)
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let log = trade(&pool, &f, 5, Environment::Demo).await;
    assert!(log.lock().unwrap().amends.is_empty());
    assert!(history(&pool)
        .await
        .iter()
        .any(|(k, m)| k == "s1_tp_repair_held" && m.contains("close already attempted")));
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_detects_silent_loss_with_no_ticks_and_does_not_use_stale_quote(pool: PgPool) {
    let f = designated(&pool, Environment::Demo).await;
    let run = trade(&pool, &f, 34, Environment::Demo);
    let remove = async {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let mut positions = f.positions.lock().unwrap();
        assert_eq!(positions[0].take_profit.take(), Some(3731.));
    };
    let (log, ()) = tokio::join!(run, remove);
    let notes = history(&pool).await;
    assert!(
        notes
            .iter()
            .any(|(_, m)| m.contains("broker_target_missing")),
        "{notes:?}"
    );
    assert!(log.lock().unwrap().amends.is_empty());
}

async fn open_split(pool: &PgPool) -> FakeBroker {
    let f = designated(pool, Environment::Demo).await;
    for (key, value) in [
        ("trading.s1_tp1_pct_r", 60),
        ("trading.s1_tp2_pct_r", 125),
        ("trading.s1_tp1_close_pct", 40),
    ] {
        settings::change(
            pool,
            key,
            Some(DESIGNATED),
            Some(json!(value)),
            "test",
            "split",
        )
        .await
        .unwrap();
    }
    let initial = trade(pool, &f, 2, Environment::Demo).await;
    assert_eq!(
        initial.lock().unwrap().orders[0].relative_take_profit,
        Some(15_000_000)
    );
    f
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_preserves_explicit_split_and_restores_only_its_terminal(pool: PgPool) {
    let mut f = open_split(&pool).await;
    f.positions.lock().unwrap()[0].take_profit = None;
    restart_quotes(&mut f);
    let log = trade(&pool, &f, 5, Environment::Demo).await;
    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.amends.len(), 1, "{:?}", history(&pool).await);
    assert_eq!(seen.amends[0].take_profit, Some(3761.));
    assert!(seen.closes.is_empty());
    assert!(history(&pool)
        .await
        .iter()
        .any(|(_, m)| m.contains("tp2_verified_tp1_armed native=native_final_tp_verified")));
}

async fn missing_tp2_after_partial(pool: &PgPool) -> FakeBroker {
    let mut f = open_split(pool).await;
    f.quotes.insert(ETH, vec![q(3684., 3686.)]);
    let log = trade(pool, &f, 3, Environment::Demo).await;
    let count = log.lock().unwrap().closes.len();
    assert_eq!(count, 1, "{:?}", history(pool).await);
    {
        let mut pos = f.positions.lock().unwrap();
        assert_eq!(pos[0].trade_data.volume, 3);
        assert_eq!(pos[0].take_profit.take(), Some(3761.));
    }
    restart_quotes(&mut f);
    f
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_repairs_missing_tp2_after_proven_tp1_once(pool: PgPool) {
    let f = missing_tp2_after_partial(&pool).await;
    let stop = f.positions.lock().unwrap()[0].stop_loss;
    // A settled partial must never re-arm TP1. Restore the frozen terminal
    // even when the active configuration subsequently changes.
    settings::change(
        &pool,
        "trading.s1_tp2_pct_r",
        Some(DESIGNATED),
        Some(json!(140)),
        "test",
        "change",
    )
    .await
    .unwrap();
    let repair = trade(&pool, &f, 4, Environment::Demo).await;
    let seen = repair.lock().unwrap().clone();
    assert!(seen.orders.is_empty() && seen.closes.is_empty());
    assert_eq!(seen.amends.len(), 1, "{:?}", history(&pool).await);
    assert_eq!(
        (seen.amends[0].stop_loss, seen.amends[0].take_profit),
        (stop, Some(3761.))
    );
    let again = trade(&pool, &f, 3, Environment::Demo).await;
    let after = again.lock().unwrap().clone();
    assert!(after.orders.is_empty() && after.closes.is_empty() && after.amends.is_empty());
    assert_eq!(f.positions.lock().unwrap()[0].trade_data.volume, 3);
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_tp2_repair_is_held_for_a_second_close_intent(pool: PgPool) {
    let f = missing_tp2_after_partial(&pool).await;
    let id = f.positions.lock().unwrap()[0].position_id;
    sqlx::query("INSERT INTO trading_intents(account_id,entry_key,client_msg_id,kind,position_id,volume,max_risk)
        VALUES($1,'uncertain-second-close','new','close',$2,1,0)")
        .bind(DESIGNATED).bind(id).execute(&pool).await.unwrap();
    let log = trade(&pool, &f, 4, Environment::Demo).await;
    let seen = log.lock().unwrap().clone();
    assert!(seen.orders.is_empty() && seen.closes.is_empty() && seen.amends.is_empty());
    assert!(history(&pool)
        .await
        .iter()
        .any(|(k, reason)| k == "s1_tp_repair_held" && reason.contains("remainder unverified")));
}

#[sqlx::test(migrator = "store::MIGRATOR")]
async fn automatic_live_recovery_requires_login_and_only_repairs_the_owned_opening(pool: PgPool) {
    let mut f = designated(&pool, Environment::Live).await;
    trade(&pool, &f, 2, Environment::Live).await;
    restart_quotes(&mut f);
    let id = {
        let mut positions = f.positions.lock().unwrap();
        let p = &mut positions[0];
        p.take_profit = None;
        p.stop_loss = Some(3540.);
        let owned = p.clone();
        // Same symbol, side, volume and entry. Even a matching label alone
        // must never confer management authority.
        for (index, label) in [None, Some("jiaoyi-s3"), Some("jiaoyi-s1")]
            .into_iter()
            .enumerate()
        {
            let mut extra = owned.clone();
            extra.position_id += 100 + index as i64;
            extra.trade_data.label = label.map(str::to_owned);
            positions.push(extra);
        }
        owned.position_id
    };
    f.trader.as_mut().unwrap().trader_login = Some(42);
    let denied = trade(&pool, &f, 4, Environment::Live).await;
    assert!(denied.lock().unwrap().amends.is_empty());
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM trading_decisions WHERE account_id=$1
         AND kind='s1_tp_repair_held' AND reason LIKE '%account authority unverified%')",
    )
    .bind(LIVE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(held);
    f.trader.as_mut().unwrap().trader_login = Some(1_251_442);
    let log = trade(&pool, &f, 5, Environment::Live).await;
    let sent = log.lock().unwrap().clone();
    assert_eq!(sent.amends.len(), 1);
    assert_eq!(sent.amends[0].position_id, id);
    assert_eq!(sent.amends[0].take_profit, Some(3731.));
    assert!(sent.closes.is_empty() && sent.orders.is_empty());
    assert!(f
        .positions
        .lock()
        .unwrap()
        .iter()
        .skip(1)
        .all(|p| p.take_profit.is_none()));
}
