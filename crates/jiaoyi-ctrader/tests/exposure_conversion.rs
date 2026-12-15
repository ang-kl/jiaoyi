//! №18,392: manual JPY exposure must be valued before a USD candidate.
use jiaoyi_core::{allowlist::Allowlist, secret::Secret};
use jiaoyi_ctrader::{
    margin, messages as pb,
    testkit::FakeBroker,
    trading::{Command, Side, VolumeLimits},
};
use std::collections::HashMap;
use std::time::Duration;

const ACCOUNT: i64 = 49236051;
fn symbol(id: i64, base: i64, quote: i64) -> pb::ProtoOaLightSymbol {
    pb::ProtoOaLightSymbol {
        symbol_id: id,
        base_asset_id: Some(base),
        quote_asset_id: Some(quote),
        ..Default::default()
    }
}

#[tokio::test]
async fn foreign_manual_position_warms_broker_chain_once_and_margin_check_accepts_usd_candidate() {
    let trader = pb::ProtoOaTrader {
        ctid_trader_account_id: ACCOUNT,
        balance: 100_000,
        deposit_asset_id: 1,
        money_digits: Some(2),
        ..Default::default()
    };
    let fake = FakeBroker {
        account_id: ACCOUNT,
        trader: Some(trader.clone()),
        light_symbols: vec![symbol(10, 10, 2), symbol(20, 20, 1), symbol(30, 1, 2)],
        symbols: vec![pb::ProtoOaSymbol {
            symbol_id: 30,
            schedule_time_zone: Some("UTC".into()),
            schedule: vec![pb::ProtoOaInterval {
                start_second: 0,
                end_second: 604800,
            }],
            ..Default::default()
        }],
        quotes: HashMap::from([(30, vec![(Some(15_000_000), Some(15_100_000))])]),
        ..Default::default()
    };
    fake.positions.lock().unwrap().push(pb::ProtoOaPosition {
        position_id: 99,
        position_status: 1,
        price: Some(40_000.0),
        stop_loss: Some(39_850.0),
        used_margin: Some(100),
        money_digits: Some(2),
        trade_data: pb::ProtoOaTradeData {
            symbol_id: 10,
            volume: 100,
            trade_side: 1,
            ..Default::default()
        },
        ..Default::default()
    });
    let (conn, log) = fake.spawn();
    conn.application_auth("id", &Secret::new("secret"))
        .await
        .unwrap();
    let allow = Allowlist::parse(Some("49236051")).unwrap();
    let session = conn
        .account_auth(&allow.permit(ACCOUNT).unwrap(), &Secret::new("token"))
        .await
        .unwrap();
    let book = session.margin_book().await.unwrap();
    let mut spots = conn.spot_events();
    // Even with an empty book and a separate unresolved candidate, a valid
    // candidate is ready before entry. A later holding reuses this subscription.
    let empty = pb::ProtoOaReconcileRes {
        ctid_trader_account_id: ACCOUNT,
        ..Default::default()
    };
    let refusal = margin::warm_account_and_candidate_conversions(
        &session,
        &trader,
        &empty,
        &[999, 10, 10, 20],
    )
    .await
    .unwrap_err();
    assert!(refusal.contains("symbol 999"));
    tokio::time::timeout(Duration::from_secs(1), spots.recv())
        .await
        .unwrap()
        .unwrap();
    margin::warm_account_conversions(&session, &trader, &book)
        .await
        .unwrap();
    let status = conn.conversion_status(ACCOUNT);
    assert_eq!(status["paths"][0]["state"], "fresh");
    assert_eq!(status["paths"][0]["subscribed"], true);
    let observation = &status["paths"][0]["quote_observations"][0];
    assert_eq!(observation["symbol_id"], 30);
    assert!(observation["bid_age_ms"].is_i64() && observation["ask_age_ms"].is_i64());
    assert_eq!(status["paths"][0]["legs"][0]["inverse"], true);
    assert_eq!(
        conn.conversion_status(ACCOUNT + 1)["paths"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let command = Command::Open {
        symbol_id: 20,
        side: Side::Buy,
        volume: 100,
        relative_stop: 100_000,
        relative_take_profit: None,
        limits: VolumeLimits {
            min: 1,
            step: 1,
            max: Some(100_000),
            digits: 2,
        },
        quote_to_deposit: Some(1.0),
        label: "jiaoyi-s3".into(),
    };
    let receipt = margin::check(&session, &trader, &book, &command, 200.0)
        .await
        .unwrap();
    let proof = receipt.fx_guard.unwrap();
    assert_eq!(proof.existing_book_exposures.len(), 1);
    assert_eq!(proof.existing_book_exposures[0].stop_cash_quote, -150.0);
    let q = conn.quote_snapshot(ACCOUNT, 30).unwrap();
    assert!(
        (margin::foreign_reserve(
            &proof.existing_book_exposures,
            chrono::Utc::now(),
            |_| Some(&q)
        )
        .unwrap()
            - 1.0)
            .abs()
            < 1e-9
    );
    let log = log.lock().unwrap();
    assert_eq!(
        log.payload_types
            .iter()
            .filter(|&&p| p == pb::ProtoOaPayloadType::ProtoOaSymbolsForConversionReq as u32)
            .count(),
        1
    );
    assert_eq!(
        log.payload_types
            .iter()
            .filter(|&&p| p == pb::ProtoOaPayloadType::ProtoOaSubscribeSpotsReq as u32)
            .count(),
        1
    );
    assert!(log.orders.is_empty());
}

#[tokio::test]
async fn margin_reads_are_bounded_parallel_and_preserve_exact_reserves() {
    let trader = pb::ProtoOaTrader {
        ctid_trader_account_id: ACCOUNT,
        balance: 100_000,
        deposit_asset_id: 1,
        money_digits: Some(2),
        ..Default::default()
    };
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let fake = FakeBroker {
        account_id: ACCOUNT,
        trader: Some(trader.clone()),
        light_symbols: (10..14).map(|id| symbol(id, id, 1)).collect(),
        margin_reply_gate: Some(gate.clone()),
        ..Default::default()
    };
    for id in 10..13 {
        fake.positions.lock().unwrap().push(pb::ProtoOaPosition {
            position_id: id,
            position_status: 1,
            price: Some(100.0),
            stop_loss: Some(99.0),
            used_margin: Some(100),
            money_digits: Some(2),
            trade_data: pb::ProtoOaTradeData {
                symbol_id: id,
                volume: 100,
                trade_side: 1,
                ..Default::default()
            },
            ..Default::default()
        });
    }
    let (conn, log) = fake.spawn();
    conn.application_auth("id", &Secret::new("secret"))
        .await
        .unwrap();
    let allow = Allowlist::parse(Some("49236051")).unwrap();
    let session = conn
        .account_auth(&allow.permit(ACCOUNT).unwrap(), &Secret::new("token"))
        .await
        .unwrap();
    let book = session.margin_book().await.unwrap();
    let command = Command::Open {
        symbol_id: 13,
        side: Side::Buy,
        volume: 100,
        relative_stop: 100_000,
        relative_take_profit: None,
        limits: VolumeLimits {
            min: 1,
            step: 1,
            max: None,
            digits: 2,
        },
        quote_to_deposit: Some(1.0),
        label: "jiaoyi-s3".into(),
    };
    let release_batches = async {
        for expected in [2, 4] {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let seen = log.lock().unwrap().margin_requests.len();
                    if seen >= expected {
                        assert_eq!(seen, expected, "at most two estimates may be in flight");
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("independent estimates must not wait for one another's reply");
            gate.add_permits(2);
        }
    };
    let (receipt, ()) = tokio::join!(
        margin::check(&session, &trader, &book, &command, 250.0),
        release_batches
    );
    let receipt = receipt.unwrap();
    assert_eq!(receipt.projected_level_pct, Some(25_000.0));
    assert_eq!(receipt.stressed_level_pct, Some(24_900.0));
    let proof = receipt.fx_guard.unwrap();
    assert_eq!(proof.base_loss_reserve, 4.0);
    assert_eq!(proof.projected_margin, 4.0);
    let log = log.lock().unwrap();
    assert_eq!(log.margin_requests.len(), 4);
    assert!(log.orders.is_empty());
    assert!(log.amends.is_empty());
    assert!(log.closes.is_empty());
}
