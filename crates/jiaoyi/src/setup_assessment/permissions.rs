//! Read-only new-entry permissions. These never change a held position's exits.
use std::collections::{HashMap, HashSet};

use crate::strategy3::opening_range as orb;
use chrono::{DateTime, Utc};
use jiaoyi_core::allowlist::Environment;
use jiaoyi_core::strategy3::{production_sessions as prod, sessions};
use jiaoyi_ctrader::trading::PROGRAM_LABELS;
use jiaoyi_store::sqlx::PgPool;
use jiaoyi_store::trading as ts;

use super::evaluate::{Capacity, Input, PermissionEvidence, StrategyEvidence};

pub(super) fn strategy_key(e: &StrategyEvidence) -> Option<&'static str> {
    if matches!(e.strategy.as_str(), "s1" | "strategy1" | "jiaoyi-s1")
        || e.strategy == crate::trading::STRATEGY
    {
        Some("s1")
    } else if matches!(e.strategy.as_str(), "s3" | "strategy3" | "jiaoyi-s3")
        || e.strategy == crate::strategy3::STRATEGY
    {
        Some(if orb::is_breakout(Some(&e.entry_key)) {
            "orb"
        } else {
            "s3"
        })
    } else {
        None
    }
}

fn capacity(
    key: &str,
    input: &Input,
    environment: Option<Environment>,
    unresolved: Option<&[ts::UnresolvedIntent]>,
) -> Option<Capacity> {
    let live = environment? == Environment::Live;
    if !live && key != "orb" {
        return Some(Capacity::Uncapped);
    }
    let book = jiaoyi_ctrader::messages::ProtoOaReconcileRes {
        position: input
            .positions
            .iter()
            .filter(|p| p.position_status == 1)
            .cloned()
            .collect(),
        order: input
            .orders
            .iter()
            .filter(|o| o.order_status == 1)
            .cloned()
            .collect(),
        ..Default::default()
    };
    if key == "s1" {
        let ours = |label: &Option<String>| {
            label
                .as_deref()
                .is_some_and(|l| PROGRAM_LABELS.contains(&l))
        };
        let occupied = book
            .position
            .iter()
            .any(|p| ours(&p.trade_data.label))
            // This read includes protective children omitted by live_minimum's reconcile.
            || jiaoyi_ctrader::trading::pending_entry_orders(&book).any(|o| ours(&o.trade_data.label))
            || unresolved?
                .iter()
                .any(|r| crate::admission::program_intent(&r.entry_key));
        return Some(Capacity::MinimumOnly { occupied });
    }
    // Count a partly filled S3 intent and its position once, exactly as in admission.
    let snapshot = crate::admission::check_s3_concurrency(book, unresolved?.to_vec(), None).ok()?;
    Some(Capacity::Slots {
        used: snapshot.slots,
        pending: !snapshot.orders.is_empty()
            || !snapshot.unresolved.is_empty()
            || snapshot.other_unresolved,
    })
}

pub async fn collect(pool: &PgPool, input: &Input) -> HashMap<String, PermissionEvidence> {
    collect_at(pool, input, Utc::now()).await
}

async fn collect_at(
    pool: &PgPool,
    input: &Input,
    observed_at: DateTime<Utc>,
) -> HashMap<String, PermissionEvidence> {
    let mut held: HashMap<&str, HashSet<i64>> = HashMap::new();
    for p in &input.positions {
        if p.position_status != 1 {
            continue;
        }
        if let Some(key) = input.strategy.get(&p.position_id).and_then(strategy_key) {
            held.entry(key).or_default().insert(p.trade_data.symbol_id);
        }
    }
    if held.is_empty() {
        return HashMap::new();
    }
    let environment = jiaoyi_store::sqlx::query_scalar::<_, String>(
        "SELECT environment FROM accounts WHERE account_id=$1 AND enabled",
    )
    .bind(input.account_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .and_then(|s| match s.as_str() {
        "demo" => Some(Environment::Demo),
        "live" => Some(Environment::Live),
        _ => None,
    });
    let settings = jiaoyi_store::settings::snapshot(pool, Some(input.account_id))
        .await
        .ok();
    let unresolved = if environment == Some(Environment::Live) || held.contains_key("orb") {
        ts::open_intents_unresolved(pool, input.account_id)
            .await
            .ok()
    } else {
        None
    };
    let mut out = HashMap::new();
    for (key, symbols) in held {
        let pause_key = if key == "s1" {
            "trading.s1_paused"
        } else {
            "trading.s3_paused"
        };
        let mut evidence = PermissionEvidence {
            observed_at,
            book_revision: input.revision,
            owner_paused: settings
                .as_ref()
                .and_then(|s| s.integer(pause_key).ok())
                .map(|v| v == 1),
            cost_veto_by_symbol: HashMap::new(),
            entry_recorded_by_symbol: HashMap::new(),
            capacity: capacity(key, input, environment, unresolved.as_deref()),
            window_ends: HashMap::new(),
            rolling_symbols: HashSet::new(),
            s1_edge_passed: None,
        };
        if key == "s1" {
            if let Some(env) = environment {
                if let Ok(rules) = crate::trading::rules(pool, input.account_id, env).await {
                    evidence.s1_edge_passed = crate::trading::edge_gate(pool, &rules)
                        .await
                        .ok()
                        .map(|r| r.is_ok());
                }
            }
        } else if let (Some(settings), Ok(resolutions)) = (
            &settings,
            jiaoyi_store::latest_resolutions(pool, input.account_id).await,
        ) {
            if let Ok(universe) = settings.universe("universe.symbols") {
                let universe = crate::strategy3::data_universe(universe);
                let hash = crate::strategy3::prereg_hash();
                for symbol in symbols {
                    let matches: Vec<_> = universe
                        .iter()
                        .filter_map(|(name, class)| {
                            resolutions
                                .iter()
                                .any(|r| {
                                    r.name == *name
                                        && r.status == "resolved"
                                        && r.broker_symbol_id == Some(symbol)
                                })
                                .then_some((name, class))
                        })
                        .collect();
                    // A symbol alias ambiguity must not pick an arbitrary session.
                    let [(name, class)] = matches.as_slice() else {
                        continue;
                    };
                    if key == "orb" {
                        // The rolling detector's 61-minute rearm is connection-local.
                        // A calendar-date query cannot establish that state.
                        if matches!(name.as_str(), "BTCUSD" | "ETHUSD") {
                            evidence.rolling_symbols.insert(symbol);
                            continue;
                        }
                        let Some(window) = orb::cash_session(name, observed_at) else {
                            continue;
                        };
                        let end = window
                            .close
                            .min(window.open + chrono::Duration::minutes(95));
                        evidence.window_ends.insert(symbol, end);
                        let intent = orb::orb_entry_key(input.account_id, symbol, window.open);
                        if let Ok(recorded) = ts::intent_exists(pool, &intent).await {
                            evidence.entry_recorded_by_symbol.insert(symbol, recorded);
                        }
                        continue;
                    }
                    let Some(rule) = prod::rule_for(name, **class) else {
                        continue;
                    };
                    let Some(session) = sessions::session_at(&rule, observed_at) else {
                        continue;
                    };
                    evidence.window_ends.insert(symbol, session.close);
                    let (veto, opens) = tokio::join!(
                        jiaoyi_store::strategy3::cost_skipped_in_window(
                            pool,
                            input.account_id,
                            name,
                            session.open,
                            &hash
                        ),
                        jiaoyi_store::strategy3::opens_in_window(
                            pool,
                            input.account_id,
                            symbol,
                            session.open,
                            &hash
                        )
                    );
                    if let Ok(veto) = veto {
                        evidence.cost_veto_by_symbol.insert(symbol, veto);
                    }
                    if let Ok(count) = opens {
                        evidence
                            .entry_recorded_by_symbol
                            .insert(symbol, crate::strategy3::session_already_entered(count));
                    }
                }
            }
        }
        out.insert(key.into(), evidence);
    }
    out
}

#[cfg(test)]
#[path = "../../test_support/setup_assessment_permissions.rs"]
mod tests;
