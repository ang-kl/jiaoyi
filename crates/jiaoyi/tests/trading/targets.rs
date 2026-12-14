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
