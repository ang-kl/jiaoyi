use super::input::SYMBOLS;
use anyhow::{anyhow, ensure, Context, Result};
use chrono::Utc;
use jiaoyi_ctrader::{margin::conversion_bounds, messages as pb, AccountSession};
use std::{collections::HashMap, time::Duration};
use tokio::{sync::broadcast::error::RecvError, time};

fn by_id(list: &pb::ProtoOaSymbolsListRes, id: i64) -> Result<&pb::ProtoOaLightSymbol> {
    ensure!(id > 0, "invalid broker symbol ID");
    let mut matches = list.symbol.iter().filter(|s| s.symbol_id == id);
    let found = matches.next().context("broker symbol ID missing")?;
    ensure!(matches.next().is_none(), "ambiguous broker symbol ID {id}");
    ensure!(found.enabled != Some(false), "broker symbol {id} disabled");
    Ok(found)
}

pub(super) fn resolve(list: &pb::ProtoOaSymbolsListRes, symbol: &str) -> Result<i64> {
    ensure!(
        SYMBOLS.iter().any(|name| name.eq_ignore_ascii_case(symbol)),
        "symbol {symbol} outside batch universe"
    );
    // Pepperstone lists the WTI cash contract as SpotCrude (docs/storage.md).
    let mut matches = list.symbol.iter().filter(|s| {
        s.symbol_name
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(symbol))
    });
    let found = matches
        .next()
        .with_context(|| format!("broker catalog has no exact match for {symbol}"))?;
    ensure!(matches.next().is_none(), "ambiguous broker name {symbol}");
    Ok(by_id(list, found.symbol_id)?.symbol_id)
}

pub(super) async fn conversion(
    session: &AccountSession<'_>,
    list: &pb::ProtoOaSymbolsListRes,
    symbol_id: i64,
    deposit: i64,
) -> Result<f64> {
    let account = session.account().id();
    ensure!(
        list.ctid_trader_account_id == account,
        "symbol catalog account mismatch"
    );
    ensure!(deposit > 0, "invalid deposit asset");
    let quote = by_id(list, symbol_id)?
        .quote_asset_id
        .filter(|id| *id > 0)
        .context("missing broker quote asset")?;
    if quote == deposit {
        return Ok(1.0);
    }
    let conn = session.connection();
    let revision = conn.entry_revision(account);
    let mut events = conn.spot_events();
    let path = session.exposure_conversion_path(quote, deposit).await?;
    let deadline = time::Instant::now() + Duration::from_secs(5);
    loop {
        ensure!(
            session.closed_reason().is_none()
                && session.session_ended().is_none()
                && conn.entry_revision(account) == revision,
            "account changed during currency conversion"
        );
        // Require fresh source timestamps for both sides, including the first
        // snapshot on subscription, which can contain a prior session's prices.
        let prices: HashMap<_, _> = path
            .iter()
            .filter_map(|l| {
                conn.broker_dated_quote_snapshot(account, l.symbol_id)
                    .map(|q| (l.symbol_id, q))
            })
            .collect();
        let reason =
            match conversion_bounds(&path, quote, deposit, Utc::now(), |id| prices.get(&id)) {
                Ok((_, loss_rate)) => return Ok(loss_rate),
                Err(reason) => reason,
            };
        match time::timeout_at(deadline, events.recv()).await {
            Ok(Ok(_)) | Ok(Err(RecvError::Lagged(_))) if time::Instant::now() < deadline => {
                continue
            }
            Ok(Err(RecvError::Closed)) => return Err(anyhow!("broker spot stream closed")),
            _ => return Err(anyhow!("fresh broker FX unavailable: {reason}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_core::{allowlist::Allowlist, secret::Secret};
    use jiaoyi_ctrader::testkit::FakeBroker;
    use prost::Message;

    fn symbol(name: &str, id: i64, base: i64, quote: i64) -> pb::ProtoOaLightSymbol {
        pb::ProtoOaLightSymbol {
            symbol_id: id,
            symbol_name: Some(name.to_owned()),
            enabled: Some(true),
            base_asset_id: Some(base),
            quote_asset_id: Some(quote),
            ..Default::default()
        }
    }

    #[test]
    fn exact_names_only_and_each_identity_is_unique() {
        let mut list = pb::ProtoOaSymbolsListRes {
            symbol: vec![symbol("SpotCrude-F", 5, 2, 1), symbol("SpotBrent", 6, 3, 1)],
            ..Default::default()
        };
        assert!(resolve(&list, "SPOTCRUDE").is_err());
        assert!(resolve(&list, "SpotBrent").is_err());
        list.symbol.push(symbol("SpotCrude", 7, 5, 1));
        assert_eq!(resolve(&list, "SPOTCRUDE").unwrap(), 7);
        list.symbol.push(symbol("SpotCrude", 8, 9, 1));
        assert!(resolve(&list, "SPOTCRUDE").is_err());
        list.symbol[3] = symbol("Gas", 7, 4, 1);
        assert!(resolve(&list, "SPOTCRUDE").is_err());
        list.symbol.pop();
        list.symbol[2].enabled = Some(false);
        assert!(resolve(&list, "SPOTCRUDE").is_err());
    }

    #[tokio::test]
    async fn loss_uses_inverse_bid_on_authenticated_account() {
        const ACCOUNT: i64 = 46130058;
        let fx = pb::ProtoOaSpotEvent {
            ctid_trader_account_id: ACCOUNT,
            symbol_id: 22,
            bid: Some(15_000_000),
            ask: Some(15_100_000),
            timestamp: Some(Utc::now().timestamp_millis()),
            ..Default::default()
        };
        let broker = FakeBroker {
            account_id: ACCOUNT,
            light_symbols: vec![symbol("AUDJPY", 21, 3, 2), symbol("USDJPY", 22, 1, 2)],
            execution_sequence: vec![(
                1,
                pb::ProtoOaPayloadType::ProtoOaSpotEvent as u32,
                fx.encode_to_vec(),
            )],
            ..Default::default()
        };
        let (conn, _) = broker.spawn();
        let secret = Secret::new("test");
        conn.application_auth("app", &secret).await.unwrap();
        let allow = Allowlist::parse(Some("46130058")).unwrap();
        let account = allow.permit(ACCOUNT).unwrap();
        let session = conn.account_auth(&account, &secret).await.unwrap();
        let mut list = session.symbols_list().await.unwrap();
        assert_eq!(conversion(&session, &list, 21, 2).await.unwrap(), 1.0);
        assert_eq!(
            conversion(&session, &list, 21, 1).await.unwrap(),
            1.0 / 150.0
        );
        assert!(conversion(&session, &list, 21, 4).await.is_err());
        list.ctid_trader_account_id += 1;
        assert!(conversion(&session, &list, 21, 2).await.is_err());
    }
}
