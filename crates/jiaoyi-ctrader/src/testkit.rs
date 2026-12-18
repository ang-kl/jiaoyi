//! A scripted, in-memory cTrader proxy for tests. It speaks the real framing
//! and the real protobuf messages over an in-memory pipe, so the client under
//! test runs exactly the code it runs against the broker.
//!
//! There are no broker credentials where this code is built; every frame the
//! fake sends is constructed from the .proto definitions, not recorded.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prost::Message;

use crate::client::Connection;
use crate::frame::{read_frame, write_frame};
use crate::pb::{self, ProtoMessage, ProtoOaPayloadType as Oa, ProtoPayloadType as Common};

/// A history-response revision, optionally delayed while the connection
/// remains free to answer another correlated read.
#[derive(Debug, Clone)]
pub struct ScriptedDealReply {
    pub delay: Duration,
    pub deals: Vec<pb::ProtoOaDeal>,
}

/// One scripted spot update: (bid, ask), either side may be absent.
pub type SidedQuote = (Option<u64>, Option<u64>);

/// What the fake broker serves.
#[derive(Debug, Clone, Default)]
pub struct FakeBroker {
    /// The one account this fake knows. Others get CH_CTID_TRADER_ACCOUNT_NOT_FOUND.
    pub account_id: i64,
    /// Access tokens the fake treats as expired (OA_AUTH_TOKEN_EXPIRED).
    pub expired_tokens: HashSet<String>,
    /// Refuse this many account authorisations with CH_ACCESS_TOKEN_INVALID,
    /// whatever the token. Shared by clones, so it spans connections.
    pub auth_rejections: Arc<std::sync::atomic::AtomicUsize>,
    /// Reply to a refresh: (access, refresh, expires_in seconds).
    pub refresh_reply: Option<(String, String, i64)>,
    pub light_symbols: Vec<pb::ProtoOaLightSymbol>,
    pub symbols: Vec<pb::ProtoOaSymbol>,
    /// D1 bars per symbol id.
    pub bars: HashMap<i64, Vec<pb::ProtoOaTrendbar>>,
    /// Optional delays for successive trendbar replies. Delayed reads leave
    /// the connection free to process quotes and trading requests.
    pub trendbar_reply_delays: Arc<Mutex<VecDeque<Duration>>>,
    /// M30 bars per symbol id (Strategy 3), served for M30 requests.
    pub m30_bars: HashMap<i64, Vec<pb::ProtoOaTrendbar>>,
    /// Independent broker M15 bars for reviewed ATR tests.
    pub m15_bars: HashMap<i64, Vec<pb::ProtoOaTrendbar>>,
    /// Quotes (bid, ask) sent per symbol id after a spot subscription.
    pub quotes: HashMap<i64, Vec<SidedQuote>>,
    /// At most this many bars per trendbar response (0 = unlimited); more sets hasMore.
    pub max_bars_per_response: usize,
    /// Close the socket right after sending the quotes that follow a spot
    /// subscription, as a broker disconnect would.
    pub close_after_spots: bool,
    /// Send `ProtoOAAccountsTokenInvalidatedEvent` for the account right after
    /// the quotes that follow a spot subscription, keeping the socket open (as
    /// a token refresh elsewhere does).
    pub invalidate_after_spots: bool,
    /// Historical ticks per (symbol id, `ProtoOAQuoteType` 1 bid / 2 ask):
    /// (timestamp ms, price e5), in any order.
    pub tick_history: HashMap<(i64, i32), Vec<(i64, i64)>>,
    /// At most this many ticks per response (0 = unlimited); more sets hasMore.
    pub max_ticks_per_response: usize,
    /// Refuse every tick request whose window starts before this time (ms)
    /// with BLOCKED_PAYLOAD_TYPE and retryAfter 0, as a rate limit would.
    pub block_ticks_before: Option<i64>,
    /// Balance operations returned to the read-only cash-flow history request.
    pub cash_flows: Vec<pb::ProtoOaDepositWithdraw>,
    /// Deal history of the account.
    pub deals: Vec<pb::ProtoOaDeal>,
    /// Scoped ownership recovery history; shared across reconnects.
    pub authority_orders: Arc<Mutex<Vec<pb::ProtoOaOrder>>>,
    pub authority_deals: Arc<Mutex<Vec<pb::ProtoOaDeal>>>,
    pub next_position_id: Arc<std::sync::atomic::AtomicI64>,
    /// Ordered read snapshots, shared by clones. Empty means `deals` as usual.
    pub scripted_deal_replies: Arc<Mutex<VecDeque<ScriptedDealReply>>>,
    /// At most this many deals per response (0 = unlimited); more sets hasMore.
    pub max_deals_per_response: usize,
    /// The trader record; a default one when `None`.
    pub trader: Option<pb::ProtoOaTrader>,
    /// Explicit margin replies; None gives a well-funded synthetic account.
    pub margin_reply: Option<pb::ProtoOaExpectedMarginRes>,
    /// Per-request simulated broker latency; independent reads can overlap.
    pub expected_margin_delay: Duration,
    /// Shared switch for delaying the other independent admission reads.
    pub admission_read_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    /// Optional test gate in addition to the simulated latency.
    pub margin_reply_gate: Option<Arc<tokio::sync::Semaphore>>,
    pub margin_calls_reply: Option<pb::ProtoOaMarginCallListRes>,
    /// Ordered account-read replies; empty queues use the normal fake state.
    pub scripted_traders: Arc<Mutex<VecDeque<pb::ProtoOaTrader>>>,
    /// Test-only delays for successive trader responses; other traffic keeps flowing.
    pub trader_reply_delays: Arc<Mutex<VecDeque<Duration>>>,
    pub scripted_books: Arc<Mutex<VecDeque<pb::ProtoOaReconcileRes>>>,
    pub scripted_pnl: Arc<Mutex<VecDeque<pb::ProtoOaGetPositionUnrealizedPnLRes>>>,
    /// The token's grant (`ProtoOAGetAccountListByAccessTokenRes`). `None`:
    /// the fake's own account, demo. An account the grant omits is refused
    /// authorisation with CH_ACCESS_TOKEN_INVALID, as the broker does.
    pub grant: Option<Vec<GrantEntry>>,
    /// A grant for one access token, overriding `grant` for that token.
    pub grant_by_token: HashMap<String, Vec<GrantEntry>>,
    /// Wait this long before answering an account-list request for this
    /// access token (to order concurrent tasks in a test).
    pub account_list_delays: HashMap<String, Duration>,
    /// Token pairs (access, refresh). A refresh spends the refresh token it
    /// used and, when listed here, its access token: both are refused from
    /// then on, as the broker does. Spent tokens are shared by clones.
    pub pairs: Vec<(String, String)>,
    pub spent: Arc<Mutex<HashSet<String>>>,
    /// The account's assets (id, name), answered to ProtoOAAssetListReq.
    pub assets: Vec<(i64, String)>,
    /// Refuse the asset-list request (UNSUPPORTED_MESSAGE) instead.
    pub assets_refused: bool,
    /// Refresh requests received, shared by clones (spans connections).
    pub refresh_count: Arc<std::sync::atomic::AtomicUsize>,
    /// A token event hub shared by fakes: every refresh on any of them sends
    /// ProtoOAAccountsTokenInvalidatedEvent for its account on all of them, as
    /// a refresh does to every session using the old token.
    pub token_events: Option<tokio::sync::broadcast::Sender<()>>,
    /// Test-controlled spots use the real wire path after an observable
    /// barrier, instead of relying on wall-clock quote schedules.
    pub spot_events: Option<tokio::sync::broadcast::Sender<pb::ProtoOaSpotEvent>>,
    /// Hold a logged close before replying, so tests can exercise a
    /// busy actor without timing assumptions. Closing the gate ends the fake.
    pub close_reply_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// Count requests of this payload type down (the counter is shared by
    /// clones, so it spans connections); the request that reaches 0 gets
    /// ProtoOAAccountsTokenInvalidatedEvent and ACCOUNT_NOT_AUTHORIZED, and
    /// every later account request on that connection ACCOUNT_NOT_AUTHORIZED
    /// until the account is authorised again.
    pub invalidate_on: Option<(i32, Arc<std::sync::atomic::AtomicUsize>)>,
    /// The account's open positions, shared by clones (spans connections).
    /// A filled order adds one; a close removes it; reconcile reads them.
    pub positions: Arc<Mutex<Vec<pb::ProtoOaPosition>>>,
    /// When configured, accept LIMIT/STOP entries into a cancellable broker book.
    pub pending_entries: Option<Arc<Mutex<Vec<pb::ProtoOaOrder>>>>,
    /// Reject this client order ID while exercising the pending book.
    pub reject_pending_key: Option<String>,
    /// The (bid, ask) a market order fills at, per symbol id.
    pub fill_quotes: HashMap<i64, (f64, f64)>,
    /// Reject every new order with this error code (ORDER_REJECTED).
    pub reject_orders: Option<String>,
    /// Answer new orders with this execution event, correlated to the request.
    pub new_order_execution: Option<pb::ProtoOaExecutionEvent>,
    /// Answer no trading request at all (the client then waits and gives up).
    pub silent_orders: bool,
    /// Reject this many close requests (ORDER_REJECTED), then fill them.
    /// Shared by clones.
    pub reject_closes: Arc<std::sync::atomic::AtomicUsize>,
    /// Net unrealized P&L (deposit cents) answered for every open position.
    pub unrealized_net: i64,
    /// Answer a new order with ORDER_ACCEPTED at once and fill it this much
    /// later (the position appears at the fill), as a slow market would.
    pub fill_delay: Option<Duration>,
    /// Spot quotes in one global order across symbols, each this many
    /// milliseconds after the spot subscription: (ms, symbol id, quote).
    /// Sent after `quotes`, for the subscribed symbols only.
    pub quote_sequence: Vec<(u64, i64, SidedQuote)>,
    /// Fill a new order in these deals instead: (ms after the order, volume
    /// in cents, price). Each deal before the order is complete is
    /// ORDER_PARTIAL_FILL, the one completing it ORDER_FILLED; each event
    /// carries its own deal and the aggregate position (volume, VWAP price;
    /// the stop set from the first deal).
    pub fill_parts: Vec<(u64, i64, f64)>,
    /// After `fill_parts`, cancel what is left of the order (ORDER_CANCELLED).
    pub cancel_remainder: bool,
    /// The broker's own execution messages (a stop hit, say: see
    /// [`server_fill`]), each this many milliseconds after the spot
    /// subscription: (ms, payload type, payload).
    // Claude · № 17,103 25-Oct (ordered: owner approved the instrument plan, "show your instrument design")
    pub execution_sequence: Vec<(u64, u32, Vec<u8>)>,
}

/// One account in a token's grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantEntry {
    pub ctid: i64,
    pub is_live: Option<bool>,
    pub login: Option<i64>,
}

fn token_invalidated(account_id: i64) -> ProtoMessage {
    reply(
        None,
        Oa::ProtoOaAccountsTokenInvalidatedEvent as i32,
        pb::ProtoOaAccountsTokenInvalidatedEvent {
            payload_type: None,
            ctid_trader_account_ids: vec![account_id],
            reason: Some("Access Token is expired or recalled".into()),
        }
        .encode_to_vec(),
    )
}

/// What the fake saw.
#[derive(Debug, Clone, Default)]
pub struct FakeLog {
    pub margin_requests: Vec<(i64, Vec<i64>)>,
    pub payload_types: Vec<u32>,
    pub trendbar_requests: Vec<(i64, i64, i64)>,
    pub tick_requests: Vec<(i64, i32, i64, i64)>,
    pub deal_requests: Vec<(i64, i64)>,
    pub account_auths: Vec<i64>,
    pub orders: Vec<pb::ProtoOaNewOrderReq>,
    pub last_new_order_received_at: Option<std::time::Instant>,
    pub cancelled: Vec<i64>,
    pub amends: Vec<pb::ProtoOaAmendPositionSltpReq>,
    pub closes: Vec<pb::ProtoOaClosePositionReq>,
}

fn execution(
    id: Option<String>,
    account_id: i64,
    kind: pb::ProtoOaExecutionType,
    position: Option<pb::ProtoOaPosition>,
    deal: Option<pb::ProtoOaDeal>,
) -> ProtoMessage {
    reply(
        id,
        Oa::ProtoOaExecutionEvent as i32,
        pb::ProtoOaExecutionEvent {
            payload_type: None,
            ctid_trader_account_id: account_id,
            execution_type: kind as i32,
            position,
            deal,
            ..Default::default()
        }
        .encode_to_vec(),
    )
}

fn pending_event(
    id: Option<String>,
    account: i64,
    kind: pb::ProtoOaExecutionType,
    order: pb::ProtoOaOrder,
) -> ProtoMessage {
    reply(
        id,
        Oa::ProtoOaExecutionEvent as i32,
        pb::ProtoOaExecutionEvent {
            ctid_trader_account_id: account,
            execution_type: kind as i32,
            order: Some(order),
            ..Default::default()
        }
        .encode_to_vec(),
    )
}

fn reply(id: Option<String>, pt: i32, payload: Vec<u8>) -> ProtoMessage {
    ProtoMessage {
        payload_type: pt as u32,
        payload: Some(payload),
        client_msg_id: id,
    }
}

fn oa_error(id: Option<String>, code: &str) -> ProtoMessage {
    reply(
        id,
        Oa::ProtoOaErrorRes as i32,
        pb::ProtoOaErrorRes {
            error_code: code.into(),
            description: Some(format!("fake broker: {code}")),
            ..Default::default()
        }
        .encode_to_vec(),
    )
}

impl FakeBroker {
    fn remember_open(
        &self,
        req: &pb::ProtoOaNewOrderReq,
        p: &pb::ProtoOaPosition,
        d: &pb::ProtoOaDeal,
    ) {
        remember_open(&self.authority_orders, &self.authority_deals, req, p, d);
    }
    /// Start the fake and return a client connection to it, plus its log.
    /// Refused as expired: listed in `expired_tokens`, or spent by a refresh.
    fn expired(&self, token: &str) -> bool {
        self.expired_tokens.contains(token) || self.spent.lock().unwrap().contains(token)
    }

    fn grant_entries(&self, token: &str) -> Vec<GrantEntry> {
        if let Some(g) = self.grant_by_token.get(token) {
            return g.clone();
        }
        self.grant.clone().unwrap_or_else(|| {
            vec![GrantEntry {
                ctid: self.account_id,
                is_live: Some(false),
                login: None,
            }]
        })
    }

    pub fn spawn(self) -> (Connection, Arc<Mutex<FakeLog>>) {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let (client_side, server) = tokio::io::duplex(1 << 22);
        let (mut rd, wr) = tokio::io::split(server);
        let wr = Arc::new(tokio::sync::Mutex::new(wr));
        let log = Arc::new(Mutex::new(FakeLog::default()));
        let log2 = log.clone();
        let invalidated = Arc::new(AtomicBool::new(false));
        let events_task = self.token_events.as_ref().map(|tx| {
            let mut rx = tx.subscribe();
            let (wr, inv, account) = (wr.clone(), invalidated.clone(), self.account_id);
            tokio::spawn(async move {
                while rx.recv().await.is_ok() {
                    inv.store(true, SeqCst);
                    if write_frame(&mut *wr.lock().await, &token_invalidated(account))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
        let spots_task = self.spot_events.as_ref().map(|tx| {
            let mut rx = tx.subscribe();
            let wr = wr.clone();
            tokio::spawn(async move {
                while let Ok(event) = rx.recv().await {
                    let message = reply(None, Oa::ProtoOaSpotEvent as i32, event.encode_to_vec());
                    if write_frame(&mut *wr.lock().await, &message).await.is_err() {
                        return;
                    }
                }
            })
        });
        tokio::spawn(async move {
            let serve = async {
                while let Ok(msg) = read_frame(&mut rd).await {
                    let id = msg.client_msg_id.clone();
                    let body = msg.payload.clone().unwrap_or_default();
                    {
                        let mut log = log2.lock().unwrap();
                        log.payload_types.push(msg.payload_type);
                        if msg.payload_type == Oa::ProtoOaNewOrderReq as u32 {
                            log.last_new_order_received_at = Some(std::time::Instant::now());
                        }
                    }
                    let mut out: Vec<ProtoMessage> = Vec::new();
                    let pt = msg.payload_type as i32;
                    let session_free = pt == Oa::ProtoOaApplicationAuthReq as i32
                        || pt == Oa::ProtoOaAccountAuthReq as i32
                        || pt == Oa::ProtoOaRefreshTokenReq as i32
                        || pt == Oa::ProtoOaGetAccountsByAccessTokenReq as i32;
                    if pt == Common::HeartbeatEvent as i32 {
                        continue;
                    } else if invalidated.load(SeqCst) && !session_free {
                        out.push(oa_error(id, "ACCOUNT_NOT_AUTHORIZED"));
                    } else if self.invalidate_on.as_ref().is_some_and(|(t, c)| {
                        *t == pt && c.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1)) == Ok(1)
                    }) {
                        // The broker ends the session: the event, then the
                        // request's own refusal.
                        invalidated.store(true, SeqCst);
                        out.push(token_invalidated(self.account_id));
                        out.push(oa_error(id, "ACCOUNT_NOT_AUTHORIZED"));
                    } else if pt == Oa::ProtoOaGetAccountsByAccessTokenReq as i32 {
                        let req =
                            pb::ProtoOaGetAccountListByAccessTokenReq::decode(body.as_slice())
                                .unwrap();
                        if let Some(d) = self.account_list_delays.get(&req.access_token) {
                            tokio::time::sleep(*d).await;
                        }
                        if self.expired(&req.access_token) {
                            out.push(oa_error(id, "CH_ACCESS_TOKEN_INVALID"));
                        } else {
                            let entries = self.grant_entries(&req.access_token);
                            out.push(reply(
                                id,
                                Oa::ProtoOaGetAccountsByAccessTokenRes as i32,
                                pb::ProtoOaGetAccountListByAccessTokenRes {
                                    payload_type: None,
                                    access_token: req.access_token,
                                    permission_scope: Some(1),
                                    ctid_trader_account: entries
                                        .into_iter()
                                        .map(|g| pb::ProtoOaCtidTraderAccount {
                                            ctid_trader_account_id: g.ctid as u64,
                                            is_live: g.is_live,
                                            trader_login: g.login,
                                            ..Default::default()
                                        })
                                        .collect(),
                                }
                                .encode_to_vec(),
                            ));
                        }
                    } else if pt == Oa::ProtoOaApplicationAuthReq as i32 {
                        out.push(reply(id, Oa::ProtoOaApplicationAuthRes as i32, vec![]));
                    } else if pt == Oa::ProtoOaAccountAuthReq as i32 {
                        let req = pb::ProtoOaAccountAuthReq::decode(body.as_slice()).unwrap();
                        log2.lock()
                            .unwrap()
                            .account_auths
                            .push(req.ctid_trader_account_id);
                        let reject = self
                            .auth_rejections
                            .fetch_update(
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                                |n| n.checked_sub(1),
                            )
                            .is_ok();
                        if reject {
                            out.push(oa_error(id, "CH_ACCESS_TOKEN_INVALID"));
                        } else if req.ctid_trader_account_id != self.account_id {
                            out.push(oa_error(id, "CH_CTID_TRADER_ACCOUNT_NOT_FOUND"));
                        } else if self.expired(&req.access_token) {
                            out.push(oa_error(id, "OA_AUTH_TOKEN_EXPIRED"));
                        } else if !self
                            .grant_entries(&req.access_token)
                            .iter()
                            .any(|g| g.ctid == req.ctid_trader_account_id)
                        {
                            // What the broker does for an account the grant omits.
                            out.push(oa_error(id, "CH_ACCESS_TOKEN_INVALID"));
                        } else {
                            invalidated.store(false, SeqCst);
                            out.push(reply(
                                id,
                                Oa::ProtoOaAccountAuthRes as i32,
                                pb::ProtoOaAccountAuthRes {
                                    payload_type: None,
                                    ctid_trader_account_id: req.ctid_trader_account_id,
                                }
                                .encode_to_vec(),
                            ));
                        }
                    } else if pt == Oa::ProtoOaRefreshTokenReq as i32 {
                        let req = pb::ProtoOaRefreshTokenReq::decode(body.as_slice()).unwrap();
                        if self.expired(&req.refresh_token) {
                            // A refresh token is single-use.
                            out.push(oa_error(id, "CH_ACCESS_TOKEN_INVALID"));
                        } else {
                            {
                                let mut spent = self.spent.lock().unwrap();
                                spent.insert(req.refresh_token.clone());
                                for (a, r) in &self.pairs {
                                    if *r == req.refresh_token {
                                        spent.insert(a.clone());
                                    }
                                }
                            }
                            self.refresh_count.fetch_add(1, SeqCst);
                            if let Some(tx) = &self.token_events {
                                let _ = tx.send(());
                            }
                            match &self.refresh_reply {
                                Some((a, r, e)) => out.push(reply(
                                    id,
                                    Oa::ProtoOaRefreshTokenRes as i32,
                                    pb::ProtoOaRefreshTokenRes {
                                        payload_type: None,
                                        access_token: a.clone(),
                                        token_type: "bearer".into(),
                                        expires_in: *e,
                                        refresh_token: r.clone(),
                                    }
                                    .encode_to_vec(),
                                )),
                                None => out.push(oa_error(id, "CH_ACCESS_TOKEN_INVALID")),
                            }
                        }
                    } else if pt == Oa::ProtoOaAssetListReq as i32 {
                        match (!self.assets_refused).then_some(&self.assets) {
                            Some(list) => out.push(reply(
                                id,
                                Oa::ProtoOaAssetListRes as i32,
                                pb::ProtoOaAssetListRes {
                                    payload_type: None,
                                    ctid_trader_account_id: self.account_id,
                                    asset: list
                                        .iter()
                                        .map(|(a, n)| pb::ProtoOaAsset {
                                            asset_id: *a,
                                            name: n.clone(),
                                            display_name: None,
                                            digits: Some(2),
                                        })
                                        .collect(),
                                }
                                .encode_to_vec(),
                            )),
                            None => out.push(oa_error(id, "UNSUPPORTED_MESSAGE")),
                        }
                    } else if pt == Oa::ProtoOaSymbolsForConversionReq as i32 {
                        let req =
                            pb::ProtoOaSymbolsForConversionReq::decode(body.as_slice()).unwrap();
                        match crate::margin::conversion_path(
                            &self.light_symbols,
                            req.first_asset_id,
                            req.last_asset_id,
                        ) {
                            Ok(path) => out.push(reply(
                                id,
                                Oa::ProtoOaSymbolsForConversionRes as i32,
                                pb::ProtoOaSymbolsForConversionRes {
                                    payload_type: None,
                                    ctid_trader_account_id: self.account_id,
                                    symbol: self
                                        .light_symbols
                                        .iter()
                                        .filter(|s| {
                                            path.iter().any(|leg| leg.symbol_id == s.symbol_id)
                                        })
                                        .cloned()
                                        .collect(),
                                }
                                .encode_to_vec(),
                            )),
                            Err(_) => out.push(oa_error(id, "CONVERSION_CHAIN_UNAVAILABLE")),
                        }
                    } else if pt == Oa::ProtoOaSymbolsListReq as i32 {
                        out.push(reply(
                            id,
                            Oa::ProtoOaSymbolsListRes as i32,
                            pb::ProtoOaSymbolsListRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                                symbol: self.light_symbols.clone(),
                                archived_symbol: vec![],
                            }
                            .encode_to_vec(),
                        ));
                    } else if pt == Oa::ProtoOaSymbolByIdReq as i32 {
                        let req = pb::ProtoOaSymbolByIdReq::decode(body.as_slice()).unwrap();
                        out.push(reply(
                            id,
                            Oa::ProtoOaSymbolByIdRes as i32,
                            pb::ProtoOaSymbolByIdRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                                symbol: self
                                    .symbols
                                    .iter()
                                    .filter(|s| req.symbol_id.contains(&s.symbol_id))
                                    .cloned()
                                    .collect(),
                                archived_symbol: vec![],
                            }
                            .encode_to_vec(),
                        ));
                    } else if pt == Oa::ProtoOaGetTrendbarsReq as i32 {
                        let req = pb::ProtoOaGetTrendbarsReq::decode(body.as_slice()).unwrap();
                        let from = req.from_timestamp.unwrap_or(0);
                        let to = req.to_timestamp.unwrap_or(i64::MAX);
                        log2.lock()
                            .unwrap()
                            .trendbar_requests
                            .push((req.symbol_id, from, to));
                        let mut bars: Vec<_> =
                            match pb::ProtoOaTrendbarPeriod::try_from(req.period) {
                                Ok(pb::ProtoOaTrendbarPeriod::M30) => &self.m30_bars,
                                Ok(pb::ProtoOaTrendbarPeriod::M15) => &self.m15_bars,
                                _ => &self.bars,
                            }
                            .get(&req.symbol_id)
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|b| {
                                let ms =
                                    i64::from(b.utc_timestamp_in_minutes.unwrap_or(0)) * 60_000;
                                ms >= from && ms <= to
                            })
                            .collect();
                        let mut has_more = false;
                        if self.max_bars_per_response > 0 && bars.len() > self.max_bars_per_response
                        {
                            // Newest first, back from toTimestamp, like `count`.
                            bars.sort_by_key(|b| b.utc_timestamp_in_minutes);
                            bars = bars.split_off(bars.len() - self.max_bars_per_response);
                            has_more = true;
                        }
                        let message = reply(
                            id,
                            Oa::ProtoOaGetTrendbarsRes as i32,
                            pb::ProtoOaGetTrendbarsRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                                period: req.period,
                                trendbar: bars,
                                symbol_id: Some(req.symbol_id),
                                has_more: Some(has_more),
                                ..Default::default()
                            }
                            .encode_to_vec(),
                        );
                        let delay = self
                            .trendbar_reply_delays
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or_default();
                        if delay.is_zero() {
                            out.push(message);
                        } else {
                            let writer = wr.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(delay).await;
                                let _ = write_frame(&mut *writer.lock().await, &message).await;
                            });
                        }
                    } else if pt == Oa::ProtoOaSubscribeSpotsReq as i32 {
                        let req = pb::ProtoOaSubscribeSpotsReq::decode(body.as_slice()).unwrap();
                        out.push(reply(
                            id,
                            Oa::ProtoOaSubscribeSpotsRes as i32,
                            pb::ProtoOaSubscribeSpotsRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                            }
                            .encode_to_vec(),
                        ));
                        let seq: Vec<(u64, i64, SidedQuote)> = self
                            .quote_sequence
                            .iter()
                            .filter(|(_, s, _)| req.symbol_id.contains(s))
                            .cloned()
                            .collect();
                        if !seq.is_empty() {
                            let (wr, account) = (wr.clone(), self.account_id);
                            tokio::spawn(async move {
                                let start = tokio::time::Instant::now();
                                for (ms, sid, (bid, ask)) in seq {
                                    tokio::time::sleep_until(start + Duration::from_millis(ms))
                                        .await;
                                    let m = reply(
                                        None,
                                        Oa::ProtoOaSpotEvent as i32,
                                        pb::ProtoOaSpotEvent {
                                            ctid_trader_account_id: account,
                                            symbol_id: sid,
                                            bid,
                                            ask,
                                            ..Default::default()
                                        }
                                        .encode_to_vec(),
                                    );
                                    if write_frame(&mut *wr.lock().await, &m).await.is_err() {
                                        return;
                                    }
                                }
                            });
                        }
                        if !self.execution_sequence.is_empty() {
                            let (wr, seq) = (wr.clone(), self.execution_sequence.clone());
                            tokio::spawn(async move {
                                let start = tokio::time::Instant::now();
                                for (ms, pt, payload) in seq {
                                    tokio::time::sleep_until(start + Duration::from_millis(ms))
                                        .await;
                                    let m = reply(None, pt as i32, payload);
                                    if write_frame(&mut *wr.lock().await, &m).await.is_err() {
                                        return;
                                    }
                                }
                            });
                        }
                        for sid in &req.symbol_id {
                            for (bid, ask) in self.quotes.get(sid).cloned().unwrap_or_default() {
                                out.push(reply(
                                    None,
                                    Oa::ProtoOaSpotEvent as i32,
                                    pb::ProtoOaSpotEvent {
                                        ctid_trader_account_id: self.account_id,
                                        symbol_id: *sid,
                                        bid,
                                        ask,
                                        timestamp: self
                                            .pending_entries
                                            .as_ref()
                                            .map(|_| chrono::Utc::now().timestamp_millis()),
                                        ..Default::default()
                                    }
                                    .encode_to_vec(),
                                ));
                            }
                        }
                    } else if pt == Oa::ProtoOaGetTickdataReq as i32 {
                        let req = pb::ProtoOaGetTickDataReq::decode(body.as_slice()).unwrap();
                        let (from, to) = (
                            req.from_timestamp.unwrap_or(0),
                            req.to_timestamp.unwrap_or(i64::MAX),
                        );
                        log2.lock().unwrap().tick_requests.push((
                            req.symbol_id,
                            req.r#type,
                            from,
                            to,
                        ));
                        if self.block_ticks_before.is_some_and(|b| from < b) {
                            out.push(reply(
                                id,
                                Oa::ProtoOaErrorRes as i32,
                                pb::ProtoOaErrorRes {
                                    error_code: "BLOCKED_PAYLOAD_TYPE".into(),
                                    description: Some("fake broker: rate limit".into()),
                                    retry_after: Some(0),
                                    ..Default::default()
                                }
                                .encode_to_vec(),
                            ));
                            for m in out {
                                if write_frame(&mut *wr.lock().await, &m).await.is_err() {
                                    return;
                                }
                            }
                            continue;
                        }
                        let mut ticks: Vec<(i64, i64)> = self
                            .tick_history
                            .get(&(req.symbol_id, req.r#type))
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|(ts, _)| *ts >= from && *ts <= to)
                            .collect();
                        // Newest first; a stable sort keeps the scripted order of
                        // ticks that share a millisecond.
                        ticks.sort_by(|a, b| b.0.cmp(&a.0));
                        let mut has_more = false;
                        if self.max_ticks_per_response > 0
                            && ticks.len() > self.max_ticks_per_response
                        {
                            ticks.truncate(self.max_ticks_per_response);
                            has_more = true;
                        }
                        // First absolute, then differences from the previous tick.
                        let mut data = Vec::with_capacity(ticks.len());
                        let mut prev: Option<(i64, i64)> = None;
                        for (ts, p) in ticks {
                            data.push(match prev {
                                None => pb::ProtoOaTickData {
                                    timestamp: ts,
                                    tick: p,
                                },
                                Some((pts, pp)) => pb::ProtoOaTickData {
                                    timestamp: ts - pts,
                                    tick: p - pp,
                                },
                            });
                            prev = Some((ts, p));
                        }
                        out.push(reply(
                            id,
                            Oa::ProtoOaGetTickdataRes as i32,
                            pb::ProtoOaGetTickDataRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                                tick_data: data,
                                has_more,
                            }
                            .encode_to_vec(),
                        ));
                    } else if pt == Oa::ProtoOaDealListReq as i32 {
                        let req = pb::ProtoOaDealListReq::decode(body.as_slice()).unwrap();
                        let (from, to) = (
                            req.from_timestamp.unwrap_or(0),
                            req.to_timestamp.unwrap_or(i64::MAX),
                        );
                        log2.lock().unwrap().deal_requests.push((from, to));
                        let scripted = self.scripted_deal_replies.lock().unwrap().pop_front();
                        let (delay, available) = scripted
                            .map(|r| (r.delay, r.deals))
                            .unwrap_or_else(|| (Duration::ZERO, self.deals.clone()));
                        let mut deals: Vec<pb::ProtoOaDeal> = available
                            .iter()
                            .filter(|d| {
                                d.execution_timestamp >= from && d.execution_timestamp <= to
                            })
                            .cloned()
                            .collect();
                        let mut has_more = false;
                        if self.max_deals_per_response > 0
                            && deals.len() > self.max_deals_per_response
                        {
                            deals.truncate(self.max_deals_per_response);
                            has_more = true;
                        }
                        let message = reply(
                            id,
                            Oa::ProtoOaDealListRes as i32,
                            pb::ProtoOaDealListRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                                deal: deals,
                                has_more,
                            }
                            .encode_to_vec(),
                        );
                        if delay.is_zero() {
                            out.push(message);
                        } else {
                            let writer = wr.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(delay).await;
                                let _ = write_frame(&mut *writer.lock().await, &message).await;
                            });
                        }
                    } else if pt == Oa::ProtoOaExpectedMarginReq as i32 {
                        let request =
                            pb::ProtoOaExpectedMarginReq::decode(body.as_slice()).unwrap();
                        log2.lock()
                            .unwrap()
                            .margin_requests
                            .push((request.symbol_id, request.volume.clone()));
                        let message = reply(
                            id,
                            Oa::ProtoOaExpectedMarginRes as i32,
                            self.margin_reply
                                .clone()
                                .unwrap_or_else(|| pb::ProtoOaExpectedMarginRes {
                                    payload_type: None,
                                    ctid_trader_account_id: self.account_id,
                                    money_digits: Some(2),
                                    margin: request
                                        .volume
                                        .into_iter()
                                        .map(|volume| pb::ProtoOaExpectedMargin {
                                            volume,
                                            buy_margin: volume,
                                            sell_margin: volume,
                                        })
                                        .collect(),
                                })
                                .encode_to_vec(),
                        );
                        if !self.expected_margin_delay.is_zero() || self.margin_reply_gate.is_some()
                        {
                            let gate = self.margin_reply_gate.clone();
                            let delay = self.expected_margin_delay;
                            let writer = wr.clone();
                            tokio::spawn(async move {
                                if let Some(gate) = gate {
                                    let Ok(permit) = gate.acquire().await else {
                                        return;
                                    };
                                    permit.forget();
                                }
                                if !delay.is_zero() {
                                    tokio::time::sleep(delay).await;
                                }
                                let _ = write_frame(&mut *writer.lock().await, &message).await;
                            });
                        } else {
                            out.push(message);
                        }
                    } else if pt == Oa::ProtoOaMarginCallListReq as i32 {
                        out.push(reply(
                            id,
                            Oa::ProtoOaMarginCallListRes as i32,
                            self.margin_calls_reply
                                .clone()
                                .unwrap_or_else(|| pb::ProtoOaMarginCallListRes {
                                    payload_type: None,
                                    margin_call: vec![pb::ProtoOaMarginCall {
                                        margin_call_type: 61,
                                        margin_level_threshold: 150.0,
                                        utc_last_update_timestamp: None,
                                    }],
                                })
                                .encode_to_vec(),
                        ));
                    } else if pt == Oa::ProtoOaTraderReq as i32 {
                        let trader = self
                            .scripted_traders
                            .lock()
                            .unwrap()
                            .pop_front()
                            .or_else(|| self.trader.clone())
                            .unwrap_or(pb::ProtoOaTrader {
                                ctid_trader_account_id: self.account_id,
                                balance: 1_000_000,
                                deposit_asset_id: 1,
                                money_digits: Some(2),
                                ..Default::default()
                            });
                        let message = reply(
                            id,
                            Oa::ProtoOaTraderRes as i32,
                            pb::ProtoOaTraderRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                                trader,
                            }
                            .encode_to_vec(),
                        );
                        let delay = self
                            .trader_reply_delays
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or_default();
                        if delay.is_zero() {
                            out.push(message);
                        } else {
                            let writer = wr.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(delay).await;
                                let _ = write_frame(&mut *writer.lock().await, &message).await;
                            });
                        }
                    } else if self.silent_orders
                        && (pt == Oa::ProtoOaNewOrderReq as i32
                            || pt == Oa::ProtoOaAmendPositionSltpReq as i32
                            || pt == Oa::ProtoOaClosePositionReq as i32)
                    {
                        // No answer; the request is still logged.
                        if pt == Oa::ProtoOaNewOrderReq as i32 {
                            let req =
                                pb::ProtoOaNewOrderReq::decode(body.as_slice()).unwrap_or_default();
                            log2.lock().unwrap().orders.push(req);
                        }
                    } else if pt == Oa::ProtoOaNewOrderReq as i32 {
                        let req =
                            pb::ProtoOaNewOrderReq::decode(body.as_slice()).unwrap_or_default();
                        log2.lock().unwrap().orders.push(req.clone());
                        if let Some(book) = self
                            .pending_entries
                            .as_ref()
                            .filter(|_| matches!(req.order_type, 2 | 3))
                        {
                            let reject = self.reject_pending_key.is_some()
                                && self.reject_pending_key == req.client_order_id;
                            let order = pb::ProtoOaOrder {
                                order_id: 1001 + self.next_position_id.fetch_add(1, SeqCst),
                                trade_data: pb::ProtoOaTradeData {
                                    symbol_id: req.symbol_id,
                                    trade_side: req.trade_side,
                                    volume: req.volume,
                                    label: req.label,
                                    ..Default::default()
                                },
                                order_type: req.order_type,
                                executed_volume: Some(0),
                                order_status: if reject {
                                    pb::ProtoOaOrderStatus::OrderStatusRejected
                                } else {
                                    pb::ProtoOaOrderStatus::OrderStatusAccepted
                                } as i32,
                                client_order_id: req.client_order_id,
                                stop_price: req.stop_price,
                                limit_price: req.limit_price,
                                time_in_force: req.time_in_force,
                                expiration_timestamp: req.expiration_timestamp,
                                stop_loss: req.stop_loss,
                                take_profit: req.take_profit,
                                ..Default::default()
                            };
                            let kind = if reject {
                                pb::ProtoOaExecutionType::OrderRejected
                            } else {
                                book.lock().unwrap().push(order.clone());
                                pb::ProtoOaExecutionType::OrderAccepted
                            };
                            out.push(pending_event(id, self.account_id, kind, order));
                        } else if !self.fill_parts.is_empty() {
                            out.push(execution(
                                id.clone(),
                                self.account_id,
                                pb::ProtoOaExecutionType::OrderAccepted,
                                None,
                                None,
                            ));
                            let position_id = 1001
                                + self
                                    .next_position_id
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let (wr, positions, parts, cancel, account) = (
                                wr.clone(),
                                self.positions.clone(),
                                self.fill_parts.clone(),
                                self.cancel_remainder,
                                self.account_id,
                            );
                            let (authority_orders, authority_deals) =
                                (self.authority_orders.clone(), self.authority_deals.clone());
                            tokio::spawn(async move {
                                let start = tokio::time::Instant::now();
                                let buy = req.trade_side == pb::ProtoOaTradeSide::Buy as i32;
                                let rel = req.relative_stop_loss.unwrap_or(0) as f64 / 100_000.0;
                                let (mut filled, mut notional) = (0i64, 0.0f64);
                                for (n, (ms, volume, price)) in parts.into_iter().enumerate() {
                                    tokio::time::sleep_until(start + Duration::from_millis(ms))
                                        .await;
                                    filled += volume;
                                    notional += volume as f64 * price;
                                    let vwap = notional / filled as f64;
                                    let position = {
                                        let mut ps = positions.lock().unwrap();
                                        if n == 0 {
                                            ps.push(pb::ProtoOaPosition {
                                                position_id,
                                                trade_data: pb::ProtoOaTradeData {
                                                    symbol_id: req.symbol_id,
                                                    volume: 0,
                                                    trade_side: req.trade_side,
                                                    open_timestamp: Some(0),
                                                    label: req.label.clone(),
                                                    ..Default::default()
                                                },
                                                position_status:
                                                    pb::ProtoOaPositionStatus::PositionStatusOpen
                                                        as i32,
                                                swap: 0,
                                                used_margin: Some(100),
                                                money_digits: Some(2),
                                                stop_loss: (rel > 0.0).then_some(if buy {
                                                    price - rel
                                                } else {
                                                    price + rel
                                                }),
                                                ..Default::default()
                                            });
                                        }
                                        let p = ps
                                            .iter_mut()
                                            .find(|p| p.position_id == position_id)
                                            .unwrap();
                                        p.trade_data.volume = filled;
                                        p.price = Some(vwap);
                                        p.clone()
                                    };
                                    let deal = pb::ProtoOaDeal {
                                        deal_id: position_id * 10 + n as i64,
                                        order_id: position_id * 10 + 9,
                                        position_id,
                                        volume: req.volume,
                                        filled_volume: volume,
                                        symbol_id: req.symbol_id,
                                        create_timestamp: 0,
                                        execution_timestamp: 0,
                                        execution_price: Some(price),
                                        trade_side: req.trade_side,
                                        deal_status: pb::ProtoOaDealStatus::Filled as i32,
                                        ..Default::default()
                                    };
                                    let kind = if filled >= req.volume {
                                        pb::ProtoOaExecutionType::OrderFilled
                                    } else {
                                        pb::ProtoOaExecutionType::OrderPartialFill
                                    };
                                    remember_open(
                                        &authority_orders,
                                        &authority_deals,
                                        &req,
                                        &position,
                                        &deal,
                                    );
                                    let m = execution(
                                        id.clone(),
                                        account,
                                        kind,
                                        Some(position),
                                        Some(deal),
                                    );
                                    if write_frame(&mut *wr.lock().await, &m).await.is_err() {
                                        return;
                                    }
                                }
                                if cancel && filled < req.volume {
                                    let m = execution(
                                        id,
                                        account,
                                        pb::ProtoOaExecutionType::OrderCancelled,
                                        None,
                                        None,
                                    );
                                    let _ = write_frame(&mut *wr.lock().await, &m).await;
                                }
                            });
                        } else if let Some(event) = &self.new_order_execution {
                            out.push(reply(
                                id,
                                Oa::ProtoOaExecutionEvent as i32,
                                event.encode_to_vec(),
                            ));
                        } else if let Some(code) = &self.reject_orders {
                            let mut m = execution(
                                id,
                                self.account_id,
                                pb::ProtoOaExecutionType::OrderRejected,
                                None,
                                None,
                            );
                            let mut ev =
                                pb::ProtoOaExecutionEvent::decode(m.payload.as_deref().unwrap())
                                    .unwrap();
                            ev.error_code = Some(code.clone());
                            m.payload = Some(ev.encode_to_vec());
                            out.push(m);
                        } else {
                            let (bid, ask) = self
                                .fill_quotes
                                .get(&req.symbol_id)
                                .copied()
                                .unwrap_or((1.0, 1.0));
                            let buy = req.trade_side == pb::ProtoOaTradeSide::Buy as i32;
                            let price = if buy { ask } else { bid };
                            let rel = req.relative_stop_loss.unwrap_or(0) as f64 / 100_000.0;
                            let rel_tp = req.relative_take_profit.unwrap_or(0) as f64 / 100_000.0;
                            let mut positions = self.positions.lock().unwrap();
                            let position_id = 1001
                                + self
                                    .next_position_id
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let position = pb::ProtoOaPosition {
                                position_id,
                                trade_data: pb::ProtoOaTradeData {
                                    symbol_id: req.symbol_id,
                                    volume: req.volume,
                                    trade_side: req.trade_side,
                                    open_timestamp: Some(0),
                                    label: req.label.clone(),
                                    ..Default::default()
                                },
                                position_status: pb::ProtoOaPositionStatus::PositionStatusOpen
                                    as i32,
                                swap: 0,
                                used_margin: Some(100),
                                money_digits: Some(2),
                                price: Some(price),
                                stop_loss: (rel > 0.0).then_some(if buy {
                                    price - rel
                                } else {
                                    price + rel
                                }),
                                take_profit: (rel_tp > 0.0).then_some(if buy {
                                    price + rel_tp
                                } else {
                                    price - rel_tp
                                }),
                                ..Default::default()
                            };
                            if self.fill_delay.is_none() {
                                positions.push(position.clone());
                            }
                            drop(positions);
                            let deal = pb::ProtoOaDeal {
                                deal_id: position_id * 10,
                                order_id: position_id * 10 + 1,
                                position_id,
                                volume: req.volume,
                                filled_volume: req.volume,
                                symbol_id: req.symbol_id,
                                create_timestamp: 0,
                                execution_timestamp: 0,
                                execution_price: Some(price),
                                trade_side: req.trade_side,
                                deal_status: pb::ProtoOaDealStatus::Filled as i32,
                                ..Default::default()
                            };
                            out.push(execution(
                                id.clone(),
                                self.account_id,
                                pb::ProtoOaExecutionType::OrderAccepted,
                                Some(position.clone()),
                                None,
                            ));
                            let filled = execution(
                                id,
                                self.account_id,
                                pb::ProtoOaExecutionType::OrderFilled,
                                Some(position.clone()),
                                Some(deal),
                            );
                            match self.fill_delay {
                                None => {
                                    self.remember_open(&req, &position, &deal);
                                    out.push(filled);
                                }
                                Some(delay) => {
                                    // The fill comes later, on its own.
                                    let (wr, positions) = (wr.clone(), self.positions.clone());
                                    let (authority_orders, authority_deals) = (
                                        self.authority_orders.clone(),
                                        self.authority_deals.clone(),
                                    );
                                    tokio::spawn(async move {
                                        tokio::time::sleep(delay).await;
                                        remember_open(
                                            &authority_orders,
                                            &authority_deals,
                                            &req,
                                            &position,
                                            &deal,
                                        );
                                        positions.lock().unwrap().push(position);
                                        let _ = write_frame(&mut *wr.lock().await, &filled).await;
                                    });
                                }
                            }
                        }
                    } else if pt == Oa::ProtoOaAmendPositionSltpReq as i32 {
                        let req = pb::ProtoOaAmendPositionSltpReq::decode(body.as_slice())
                            .unwrap_or_default();
                        log2.lock().unwrap().amends.push(req);
                        let mut positions = self.positions.lock().unwrap();
                        match positions
                            .iter_mut()
                            .find(|p| p.position_id == req.position_id)
                        {
                            Some(p) => {
                                // The amend replaces the protection, as the
                                // broker's does: a field not sent is removed.
                                p.stop_loss = req.stop_loss;
                                p.take_profit = req.take_profit;
                                let p = p.clone();
                                drop(positions);
                                out.push(execution(
                                    id,
                                    self.account_id,
                                    pb::ProtoOaExecutionType::OrderReplaced,
                                    Some(p),
                                    None,
                                ));
                            }
                            None => {
                                drop(positions);
                                out.push(oa_error(id, "POSITION_NOT_FOUND"));
                            }
                        }
                    } else if pt == Oa::ProtoOaClosePositionReq as i32 {
                        let req = pb::ProtoOaClosePositionReq::decode(body.as_slice())
                            .unwrap_or_default();
                        log2.lock().unwrap().closes.push(req);
                        if let Some(gate) = &self.close_reply_gate {
                            match gate.acquire().await {
                                Ok(permit) => permit.forget(),
                                Err(_) => return,
                            }
                        }
                        let rejected = self
                            .reject_closes
                            .fetch_update(
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                                |n| n.checked_sub(1),
                            )
                            .is_ok();
                        let mut positions = self.positions.lock().unwrap();
                        let found = positions
                            .iter()
                            .position(|p| p.position_id == req.position_id);
                        match found {
                            Some(_) if rejected => {
                                drop(positions);
                                let mut m = execution(
                                    id,
                                    self.account_id,
                                    pb::ProtoOaExecutionType::OrderRejected,
                                    None,
                                    None,
                                );
                                let mut ev = pb::ProtoOaExecutionEvent::decode(
                                    m.payload.as_deref().unwrap(),
                                )
                                .unwrap();
                                ev.error_code = Some("MARKET_CLOSED".into());
                                m.payload = Some(ev.encode_to_vec());
                                out.push(m);
                            }
                            // A partial close: the rest stays open with its protection.
                            Some(i) if req.volume < positions[i].trade_data.volume => {
                                positions[i].trade_data.volume -= req.volume;
                                let p = positions[i].clone();
                                drop(positions);
                                let deal = pb::ProtoOaDeal {
                                    deal_id: p.position_id * 10 + 5,
                                    order_id: p.position_id * 10 + 6,
                                    position_id: p.position_id,
                                    volume: req.volume,
                                    filled_volume: req.volume,
                                    symbol_id: p.trade_data.symbol_id,
                                    trade_side: if p.trade_data.trade_side == 1 { 2 } else { 1 },
                                    execution_timestamp: chrono::Utc::now().timestamp_millis(),
                                    deal_status: pb::ProtoOaDealStatus::Filled as i32,
                                    // O-1: live closing fills include this detail;
                                    // absence made duplicate-close controls unreachable.
                                    close_position_detail: Some(pb::ProtoOaClosePositionDetail {
                                        entry_price: p.price.unwrap_or_default(),
                                        closed_volume: Some(req.volume),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                };
                                self.authority_deals.lock().unwrap().push(deal);
                                out.push(execution(
                                    id,
                                    self.account_id,
                                    pb::ProtoOaExecutionType::OrderFilled,
                                    Some(p),
                                    Some(deal),
                                ));
                            }
                            Some(i) => {
                                let mut p = positions.remove(i);
                                drop(positions);
                                let deal = pb::ProtoOaDeal {
                                    deal_id: p.position_id * 10 + 8,
                                    order_id: p.position_id * 10 + 7,
                                    position_id: p.position_id,
                                    symbol_id: p.trade_data.symbol_id,
                                    volume: p.trade_data.volume,
                                    filled_volume: p.trade_data.volume,
                                    trade_side: if p.trade_data.trade_side == 1 { 2 } else { 1 },
                                    execution_timestamp: chrono::Utc::now().timestamp_millis(),
                                    deal_status: pb::ProtoOaDealStatus::Filled as i32,
                                    close_position_detail: Some(pb::ProtoOaClosePositionDetail {
                                        closed_volume: Some(p.trade_data.volume),
                                        entry_price: p.price.unwrap_or_default(),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                };
                                self.authority_deals.lock().unwrap().push(deal);
                                p.trade_data.volume = 0;
                                p.position_status =
                                    pb::ProtoOaPositionStatus::PositionStatusClosed as i32;
                                out.push(execution(
                                    id,
                                    self.account_id,
                                    pb::ProtoOaExecutionType::OrderFilled,
                                    Some(p),
                                    Some(deal),
                                ));
                            }
                            None => {
                                drop(positions);
                                out.push(oa_error(id, "POSITION_NOT_FOUND"));
                            }
                        }
                    } else if pt == Oa::ProtoOaOrderListByPositionIdReq as i32 {
                        let req =
                            pb::ProtoOaOrderListByPositionIdReq::decode(body.as_slice()).unwrap();
                        let order = self
                            .authority_orders
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|o| o.position_id == Some(req.position_id))
                            .cloned()
                            .collect();
                        out.push(reply(
                            id,
                            Oa::ProtoOaOrderListByPositionIdRes as i32,
                            pb::ProtoOaOrderListByPositionIdRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                                order,
                                has_more: false,
                            }
                            .encode_to_vec(),
                        ));
                    } else if pt == Oa::ProtoOaDealListByPositionIdReq as i32 {
                        let req =
                            pb::ProtoOaDealListByPositionIdReq::decode(body.as_slice()).unwrap();
                        let mut deal = self
                            .deals
                            .iter()
                            .filter(|d| d.position_id == req.position_id)
                            .cloned()
                            .collect::<Vec<_>>();
                        deal.extend(
                            self.authority_deals
                                .lock()
                                .unwrap()
                                .iter()
                                .filter(|d| d.position_id == req.position_id)
                                .cloned(),
                        );
                        deal.sort_by_key(|d| d.deal_id);
                        deal.dedup_by_key(|d| d.deal_id);
                        out.push(reply(
                            id,
                            Oa::ProtoOaDealListByPositionIdRes as i32,
                            pb::ProtoOaDealListByPositionIdRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                                deal,
                                has_more: false,
                            }
                            .encode_to_vec(),
                        ));
                    } else if pt == Oa::ProtoOaCashFlowHistoryListReq as i32 {
                        let req =
                            pb::ProtoOaCashFlowHistoryListReq::decode(body.as_slice()).unwrap();
                        out.push(reply(
                            id,
                            Oa::ProtoOaCashFlowHistoryListRes as i32,
                            pb::ProtoOaCashFlowHistoryListRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                                deposit_withdraw: self
                                    .cash_flows
                                    .iter()
                                    .filter(|r| {
                                        r.change_balance_timestamp >= req.from_timestamp
                                            && r.change_balance_timestamp <= req.to_timestamp
                                    })
                                    .cloned()
                                    .collect(),
                            }
                            .encode_to_vec(),
                        ));
                    } else if pt == Oa::ProtoOaCancelOrderReq as i32
                        && self.pending_entries.is_some()
                    {
                        let req = pb::ProtoOaCancelOrderReq::decode(body.as_slice()).unwrap();
                        let mut book = self.pending_entries.as_ref().unwrap().lock().unwrap();
                        if let Some(index) = book.iter().position(|o| {
                            o.order_id == req.order_id
                                && req.ctid_trader_account_id == self.account_id
                        }) {
                            let mut order = book.remove(index);
                            order.order_status =
                                pb::ProtoOaOrderStatus::OrderStatusCancelled as i32;
                            log2.lock().unwrap().cancelled.push(order.order_id);
                            out.push(pending_event(
                                id,
                                self.account_id,
                                pb::ProtoOaExecutionType::OrderCancelled,
                                order,
                            ));
                        } else {
                            out.push(oa_error(id, "ORDER_NOT_FOUND"));
                        }
                    } else if pt == Oa::ProtoOaReconcileReq as i32 {
                        let positions = self.positions.lock().unwrap().clone();
                        out.push(reply(
                            id,
                            Oa::ProtoOaReconcileRes as i32,
                            self.scripted_books
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or_else(|| pb::ProtoOaReconcileRes {
                                    payload_type: None,
                                    ctid_trader_account_id: self.account_id,
                                    position: positions,
                                    order: self
                                        .pending_entries
                                        .as_ref()
                                        .map(|book| book.lock().unwrap().clone())
                                        .unwrap_or_default(),
                                })
                                .encode_to_vec(),
                        ));
                    } else if pt == Oa::ProtoOaGetPositionUnrealizedPnlReq as i32 {
                        let positions = self.positions.lock().unwrap().clone();
                        out.push(reply(
                            id,
                            Oa::ProtoOaGetPositionUnrealizedPnlRes as i32,
                            self.scripted_pnl
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or_else(|| pb::ProtoOaGetPositionUnrealizedPnLRes {
                                    payload_type: None,
                                    ctid_trader_account_id: self.account_id,
                                    position_unrealized_pn_l: positions
                                        .iter()
                                        .map(|p| pb::ProtoOaPositionUnrealizedPnL {
                                            position_id: p.position_id,
                                            gross_unrealized_pn_l: self.unrealized_net,
                                            net_unrealized_pn_l: self.unrealized_net,
                                        })
                                        .collect(),
                                    money_digits: 2,
                                })
                                .encode_to_vec(),
                        ));
                    } else if pt == Oa::ProtoOaUnsubscribeSpotsReq as i32 {
                        out.push(reply(
                            id,
                            Oa::ProtoOaUnsubscribeSpotsRes as i32,
                            pb::ProtoOaUnsubscribeSpotsRes {
                                payload_type: None,
                                ctid_trader_account_id: self.account_id,
                            }
                            .encode_to_vec(),
                        ));
                    } else {
                        out.push(oa_error(id, "UNSUPPORTED_MESSAGE"));
                    }
                    let delay_ms = self.admission_read_delay_ms.load(SeqCst);
                    if delay_ms > 0
                        && !out.is_empty()
                        && matches!(
                            Oa::try_from(pt).ok(),
                            Some(
                                Oa::ProtoOaTraderReq
                                    | Oa::ProtoOaSymbolByIdReq
                                    | Oa::ProtoOaSymbolsListReq
                                    | Oa::ProtoOaReconcileReq
                                    | Oa::ProtoOaGetPositionUnrealizedPnlReq
                                    | Oa::ProtoOaMarginCallListReq
                            )
                        )
                    {
                        let writer = wr.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            for message in out {
                                if write_frame(&mut *writer.lock().await, &message)
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        });
                        continue;
                    }
                    for m in out {
                        if write_frame(&mut *wr.lock().await, &m).await.is_err() {
                            return;
                        }
                    }
                    if self.invalidate_after_spots && pt == Oa::ProtoOaSubscribeSpotsReq as i32 {
                        let ev = token_invalidated(self.account_id);
                        if write_frame(&mut *wr.lock().await, &ev).await.is_err() {
                            return;
                        }
                    }
                    if self.close_after_spots && pt == Oa::ProtoOaSubscribeSpotsReq as i32 {
                        // Dropping the server halves closes the client's read side.
                        return;
                    }
                }
            };
            serve.await;
            if let Some(t) = events_task {
                t.abort();
            }
            if let Some(t) = spots_task {
                t.abort();
            }
            drop(wr);
        });
        (
            Connection::from_stream(client_side, Duration::from_secs(5)),
            log,
        )
    }
}

fn remember_open(
    orders: &Arc<Mutex<Vec<pb::ProtoOaOrder>>>,
    deals: &Arc<Mutex<Vec<pb::ProtoOaDeal>>>,
    req: &pb::ProtoOaNewOrderReq,
    p: &pb::ProtoOaPosition,
    d: &pb::ProtoOaDeal,
) {
    let order = pb::ProtoOaOrder {
        order_id: d.order_id,
        trade_data: pb::ProtoOaTradeData {
            volume: req.volume,
            ..p.trade_data.clone()
        },
        order_type: pb::ProtoOaOrderType::Market as i32,
        order_status: pb::ProtoOaOrderStatus::OrderStatusFilled as i32,
        executed_volume: Some(p.trade_data.volume),
        client_order_id: req.client_order_id.clone(),
        position_id: Some(p.position_id),
        closing_order: Some(false),
        ..Default::default()
    };
    let mut os = orders.lock().unwrap();
    if let Some(old) = os.iter_mut().find(|o| o.order_id == order.order_id) {
        *old = order;
    } else {
        os.push(order);
    }
    deals.lock().unwrap().push(*d);
}

/// A broker-side fill: ORDER_FILLED with no client message id and the
/// position as it was. `closing`: the position's stop-loss/take-profit order
/// (or, with `stop_out`, a stop-out) and its closing deal of `volume` cents
/// at `price`; otherwise a late opening deal of a market order.
pub fn server_fill(
    account_id: i64,
    position: pb::ProtoOaPosition,
    deal_id: i64,
    price: f64,
    volume: i64,
    closing: bool,
    stop_out: bool,
) -> crate::ReceivedExecution {
    let open_side = position.trade_data.trade_side;
    let exit_side = match open_side {
        1 => 2,
        _ => 1,
    };
    let deal_side = if closing { exit_side } else { open_side };
    let order = pb::ProtoOaOrder {
        order_id: deal_id + 1,
        trade_data: pb::ProtoOaTradeData {
            trade_side: deal_side,
            ..position.trade_data.clone()
        },
        order_type: if closing {
            pb::ProtoOaOrderType::StopLossTakeProfit as i32
        } else {
            pb::ProtoOaOrderType::Market as i32
        },
        order_status: pb::ProtoOaOrderStatus::OrderStatusFilled as i32,
        closing_order: Some(closing),
        position_id: Some(position.position_id),
        is_stop_out: Some(stop_out),
        ..Default::default()
    };
    let deal = pb::ProtoOaDeal {
        deal_id,
        order_id: deal_id + 1,
        position_id: position.position_id,
        volume,
        filled_volume: volume,
        symbol_id: position.trade_data.symbol_id,
        execution_price: Some(price),
        trade_side: deal_side,
        deal_status: pb::ProtoOaDealStatus::Filled as i32,
        close_position_detail: closing.then(|| pb::ProtoOaClosePositionDetail {
            entry_price: position.price.unwrap_or_default(),
            closed_volume: Some(volume),
            ..Default::default()
        }),
        ..Default::default()
    };
    crate::ReceivedExecution {
        received_instant: None,
        received_at: chrono::Utc::now(),
        client_msg_id: None,
        payload_type: Oa::ProtoOaExecutionEvent as u32,
        payload: pb::ProtoOaExecutionEvent {
            payload_type: None,
            ctid_trader_account_id: account_id,
            execution_type: pb::ProtoOaExecutionType::OrderFilled as i32,
            position: Some(position),
            order: Some(order),
            deal: Some(deal),
            ..Default::default()
        }
        .encode_to_vec(),
    }
}

/// An M30 trendbar from exact relative prices (1/100000) opening at `open_time`.
pub fn m30_bar(
    open_time: chrono::DateTime<chrono::Utc>,
    open: i64,
    high: i64,
    low: i64,
    close: i64,
    volume: i64,
) -> pb::ProtoOaTrendbar {
    pb::ProtoOaTrendbar {
        volume,
        period: Some(pb::ProtoOaTrendbarPeriod::M30 as i32),
        low: Some(low),
        delta_open: Some((open - low) as u64),
        delta_close: Some((close - low) as u64),
        delta_high: Some((high - low) as u64),
        utc_timestamp_in_minutes: Some((open_time.timestamp() / 60) as u32),
    }
}

/// A D1 trendbar from exact relative prices (1/100000) at a UTC day start.
pub fn d1_bar(
    day: chrono::NaiveDate,
    open: i64,
    high: i64,
    low: i64,
    close: i64,
    volume: i64,
) -> pb::ProtoOaTrendbar {
    let minutes = day.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp() / 60;
    pb::ProtoOaTrendbar {
        volume,
        period: Some(pb::ProtoOaTrendbarPeriod::D1 as i32),
        low: Some(low),
        delta_open: Some((open - low) as u64),
        delta_close: Some((close - low) as u64),
        delta_high: Some((high - low) as u64),
        utc_timestamp_in_minutes: Some(minutes as u32),
    }
}
