//! Read-only breakout research on the S3 session's existing spot broadcast.
//! The worker owns neither a broker writer nor a database connection.

mod detector;
pub(crate) mod reservation;

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use jiaoyi_core::{allowlist::Environment, strategy3::macro_pullback};
use jiaoyi_ctrader::ReceivedSpot;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use crate::shutdown::Shutdown;
use detector::{Detector, Signal};
use reservation::ReservationBook;

pub(crate) fn enabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

pub(crate) struct Observer {
    symbols: watch::Sender<HashMap<i64, String>>,
    reservations: ReservationBook,
    task: JoinHandle<()>,
}

impl Observer {
    pub(crate) fn start(
        mut quotes: broadcast::Receiver<ReceivedSpot>,
        account: i64,
        env: Environment,
        connection_generation: u64,
        names: HashMap<i64, String>,
        mut shutdown: Shutdown,
    ) -> Self {
        let session_id = format!(
            "{}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_micros(),
            connection_generation
        );
        let (symbols, mut updates) = watch::channel(names);
        let reservations = ReservationBook::default();
        let book = reservations.clone();
        let task = tokio::spawn(async move {
            let mut feed = Feed::default();
            let mut names = updates.borrow_and_update().clone();
            let mut lost_messages = 0u64;
            let emit = |symbol_id: i64, name: &str, signal: Signal| {
                log_signal(account, env, &session_id, symbol_id, name, signal, &book);
            };
            tracing::info!(account, environment = env.as_str(), %session_id, symbols = names.len(),
                "breakout shadow observer started");
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.wait() => return,
                    changed = updates.changed() => {
                        if changed.is_err() { return; }
                        names = updates.borrow_and_update().clone();
                    }
                    result = quotes.recv() => match result {
                        Ok(spot) => feed.observe(account, &names, spot, emit),
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            lost_messages = lost_messages.saturating_add(n);
                            // Broadcast loss does not identify the affected symbols.
                            feed.reset();
                            tracing::warn!(account, %session_id, lost = n, lost_messages,
                                "breakout shadow feed gap; warming all symbols again");
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            // The broadcast was drained. Its last receipt group is complete.
                            feed.finish(&names, emit);
                            return;
                        }
                    }
                }
            }
        });
        Self {
            symbols,
            reservations,
            task,
        }
    }

    pub(crate) fn reservations(&self) -> &ReservationBook {
        &self.reservations
    }

    pub(crate) fn update_symbols(&self, symbols: HashMap<i64, String>) {
        self.symbols.send_replace(symbols);
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The event identity includes the feed session, so two connections with the
/// same account, timestamp and broker symbol cannot merge distinct observations.
fn log_signal(
    account: i64,
    env: Environment,
    session_id: &str,
    symbol_id: i64,
    symbol: &str,
    signal: Signal,
    book: &ReservationBook,
) {
    // entry_us is the next executable quote, not the later quote that lets
    // the worker finalize same-timestamp updates.
    let entry_at = DateTime::from_timestamp_micros(signal.entry_us)
        .expect("signal uses the original spot receipt");
    let evidence = book.at(symbol_id, entry_at);
    let event_id = format!(
        "{account}/{session_id}/{symbol_id}/{}/{}/{}",
        signal.breach_us, signal.edge, signal.pattern
    );
    tracing::info!(
        rule = "breakout_reclaim_15m_v1",
        %event_id,
        session_id,
        account,
        environment = env.as_str(),
        symbol_id,
        symbol,
        in_s3_core = macro_pullback::CORE.contains(&symbol),
        edge = signal.edge,
        pattern = signal.pattern,
        side = signal.side,
        frozen_level = signal.level,
        frozen_buffer = signal.buffer,
        breach_us = signal.breach_us,
        confirmation_us = signal.confirmation_us,
        entry_us = signal.entry_us,
        breach_bid_e5 = signal.breach_bid_e5,
        breach_ask_e5 = signal.breach_ask_e5,
        confirmation_bid_e5 = signal.confirmation_bid_e5,
        confirmation_ask_e5 = signal.confirmation_ask_e5,
        entry_bid_e5 = signal.entry_bid_e5,
        entry_ask_e5 = signal.entry_ask_e5,
        reservation_state = evidence.state,
        reservation_sampled_at = ?evidence.sampled_at,
        price_basis = "hypothetical_next_quote",
        "breakout shadow signal"
    );
}

#[derive(Default)]
struct Feed {
    detectors: HashMap<i64, Detector>,
}

impl Feed {
    fn observe(
        &mut self,
        account: i64,
        names: &HashMap<i64, String>,
        spot: ReceivedSpot,
        mut emit: impl FnMut(i64, &str, Signal),
    ) {
        let event = spot.event;
        if event.ctid_trader_account_id != account {
            return;
        }
        let Some(name) = names.get(&event.symbol_id) else {
            return;
        };
        let detector = self.detectors.entry(event.symbol_id).or_default();
        for signal in detector.push(spot.received_at.timestamp_micros(), event.bid, event.ask) {
            emit(event.symbol_id, name, signal);
        }
    }

    fn finish(&mut self, names: &HashMap<i64, String>, mut emit: impl FnMut(i64, &str, Signal)) {
        for (&id, detector) in &mut self.detectors {
            if let Some(name) = names.get(&id) {
                for signal in detector.finish() {
                    emit(id, name, signal);
                }
            }
        }
    }

    fn reset(&mut self) {
        self.detectors.clear();
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::io::{Result, Write};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Captured {
        pub(crate) fn install() -> (Self, tracing::subscriber::DefaultGuard) {
            let bytes = Self::default();
            let writer = bytes.clone();
            let guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .without_time()
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    .finish(),
            );
            (bytes, guard)
        }

        pub(crate) fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    pub(crate) async fn wait_for_closed_feed(observer: &mut super::Observer) {
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut observer.task)
            .await
            .expect("observer did not drain its closed feed")
            .expect("observer task panicked");
    }

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiaoyi_ctrader::messages::ProtoOaSpotEvent;

    const GOLD: i64 = 4;
    const ACCOUNT: i64 = 71;

    fn spot(account: i64, symbol_id: i64, sec: i64, bid: u64) -> ReceivedSpot {
        ReceivedSpot {
            received_instant: tokio::time::Instant::now(),
            received_at: DateTime::from_timestamp(sec, 0).unwrap(),
            event: ProtoOaSpotEvent {
                ctid_trader_account_id: account,
                symbol_id,
                bid: Some(bid),
                ask: Some(bid + 2),
                ..Default::default()
            },
        }
    }

    #[test]
    fn only_explicit_opt_in_starts_observing() {
        for v in [None, Some(""), Some("false"), Some("1"), Some("enabled")] {
            assert!(!enabled(v));
        }
        assert!(enabled(Some(" TRUE ")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn observer_logs_one_hypothetical_reserved_gold_signal_from_the_session_receiver() {
        let (bytes, _capture) = test_support::Captured::install();
        // Synthetic receipt times cover the full warm-up without a 15-minute live feed.
        // This is the same bounded receiver and worker used by the strategy session.
        let (quotes, receiver) = broadcast::channel(2048);
        let (_trigger, stop) = crate::shutdown::channel();
        let mut observer = Observer::start(
            receiver,
            ACCOUNT,
            Environment::Demo,
            1,
            HashMap::new(),
            stop,
        );
        observer.update_symbols(HashMap::from([(GOLD, "XAUUSD".to_owned())]));
        observer
            .reservations()
            .record(DateTime::from_timestamp(1_022, 0).unwrap(), [(GOLD, true)]);
        // Overflow before the worker is polled. The surviving messages still
        // contain a complete gold warm-up, and unmapped symbols stay ignored.
        for _ in 0..2048 {
            quotes.send(spot(ACCOUNT, GOLD + 1, 0, 10_000)).unwrap();
        }
        // End at the first executable quote. There is no following heartbeat.
        for sec in 0..=1_023 {
            let bid = if sec < 1_020 { 10_000 } else { 10_010 };
            quotes.send(spot(ACCOUNT, GOLD, sec, bid)).unwrap();
        }
        drop(quotes);
        // Closing the source drains pending quotes before the receiver reports Closed.
        test_support::wait_for_closed_feed(&mut observer).await;
        let log = bytes.text();
        assert!(log.contains("breakout shadow feed gap"), "{log}");
        let rows: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("breakout shadow signal"))
            .collect();
        assert_eq!(rows.len(), 1, "{log}");
        for field in [
            "XAUUSD",
            "peer_occupied_at_sample",
            "hypothetical_next_quote",
            "entry_us=1023000000",
            "buy",
        ] {
            assert!(rows[0].contains(field), "missing {field}: {}", rows[0]);
        }
    }

    #[test]
    fn reserved_gold_breach_emits_once_and_broadcast_loss_requires_new_warmup() {
        let names = HashMap::from([(GOLD, "XAUUSD".to_owned())]);
        let book = ReservationBook::default();
        let mut feed = Feed::default();
        for sec in 0..1_020 {
            feed.observe(
                ACCOUNT,
                &names,
                spot(ACCOUNT, GOLD, sec, 10_000),
                |_, _, _| panic!("flat prices cannot cross the range"),
            );
        }
        feed.observe(
            ACCOUNT,
            &names,
            spot(ACCOUNT + 1, GOLD, 1_020, 9_000),
            |_, _, _| panic!("wrong account"),
        );
        feed.observe(
            ACCOUNT,
            &names,
            spot(ACCOUNT, GOLD + 1, 1_020, 9_000),
            |_, _, _| panic!("unmapped broker symbol"),
        );
        assert_eq!(feed.detectors.len(), 1);
        book.record(DateTime::from_timestamp(1_022, 0).unwrap(), [(GOLD, true)]);
        let mut observed = Vec::new();
        for sec in 1_020..1_030 {
            feed.observe(
                ACCOUNT,
                &names,
                spot(ACCOUNT, GOLD, sec, 10_010),
                |id, name, signal| {
                    let at = DateTime::from_timestamp_micros(signal.entry_us).unwrap();
                    observed.push((id, name.to_owned(), signal.side, book.at(id, at).state));
                },
            );
        }
        assert_eq!(
            observed,
            [(GOLD, "XAUUSD".into(), "buy", "peer_occupied_at_sample")]
        );
        feed.reset();
        for sec in 1_030..1_090 {
            feed.observe(
                ACCOUNT,
                &names,
                spot(ACCOUNT, GOLD, sec, 9_980),
                |_, _, _| panic!("a gap invalidates the old range and breach"),
            );
        }
    }
}
