//! Time-stamped samples of the S3 actor's sibling reservation view. A sample
//! describes that actor at its sampling time; it is never an entry decision.
use chrono::{DateTime, Duration, Utc};
use jiaoyi_core::strategy3::macro_pullback::CORE;
use std::sync::{Arc, Mutex};

const MAX_SAMPLE_AGE: Duration = Duration::seconds(2);

#[derive(Clone, Copy)]
struct Sample {
    at: DateTime<Utc>,
    symbols: [Option<(i64, bool)>; CORE.len()],
}

#[derive(Clone, Default)]
pub(crate) struct ReservationBook(Arc<Mutex<[Option<Sample>; 3]>>);

pub(crate) struct Evidence {
    pub(crate) state: &'static str,
    pub(crate) sampled_at: Option<DateTime<Utc>>,
}

impl ReservationBook {
    /// Called on the actor's existing one-second tick. An empty sample means
    /// that the actor could not verify its broker book at this tick.
    pub(crate) fn record(&self, at: DateTime<Utc>, symbols: impl IntoIterator<Item = (i64, bool)>) {
        let Ok(mut history) = self.0.try_lock() else {
            return;
        };
        let mut sample = Sample {
            at,
            symbols: [None; CORE.len()],
        };
        for (slot, symbol) in sample.symbols.iter_mut().zip(symbols) {
            *slot = Some(symbol);
        }
        if history[0].is_some_and(|previous| previous.at > at) {
            history.fill(None);
        }
        history.rotate_right(1);
        history[0] = Some(sample);
    }

    /// Read only a sample that already existed when the execution-side quote
    /// was received. Later samples never classify earlier opportunities.
    pub(crate) fn at(&self, symbol_id: i64, quote_at: DateTime<Utc>) -> Evidence {
        let sample = self
            .0
            .try_lock()
            .ok()
            .and_then(|history| history.iter().flatten().find(|s| s.at <= quote_at).copied());
        let occupied = sample
            .filter(|s| quote_at - s.at <= MAX_SAMPLE_AGE)
            .and_then(|s| {
                s.symbols
                    .into_iter()
                    .flatten()
                    .find(|(id, _)| *id == symbol_id)
                    .map(|(_, occupied)| occupied)
            });
        Evidence {
            state: match occupied {
                Some(true) => "peer_occupied_at_sample",
                Some(false) => "peer_clear_at_sample",
                None => "unknown",
            },
            sampled_at: sample.map(|s| s.at),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_only_the_most_recent_causal_sample_without_looking_through_stale_books() {
        let start = DateTime::from_timestamp(100, 0).unwrap();
        let book = ReservationBook::default();
        let before = start - Duration::microseconds(1);
        book.record(start, [(5, true), (6, false)]);
        book.record(start + Duration::seconds(1), []);
        book.record(start + Duration::seconds(2), [(5, false)]);
        assert_eq!(book.at(5, before).sampled_at, None);
        let during = book.at(5, start + Duration::milliseconds(999));
        assert_eq!(during.state, "peer_occupied_at_sample");
        assert_eq!(during.sampled_at, Some(start));
        assert_eq!(book.at(6, start).state, "peer_clear_at_sample");
        assert_eq!(book.at(5, start + Duration::seconds(1)).state, "unknown");
        assert_eq!(
            book.at(5, start + Duration::seconds(4)).state,
            "peer_clear_at_sample"
        );
        assert_eq!(
            book.at(5, start + Duration::milliseconds(4001)).state,
            "unknown"
        );
        assert_eq!(book.at(987, start).state, "unknown");
    }

    #[test]
    fn missing_or_busy_session_history_returns_unknown_without_blocking() {
        let now = Utc::now();
        let book = ReservationBook::default();
        let reader = book.clone();
        book.record(now, [(5, true)]);
        assert_eq!(ReservationBook::default().at(5, now).state, "unknown");
        let _lock = book.0.lock().unwrap();
        assert_eq!(reader.at(5, now).state, "unknown");
        reader.record(now, [(5, false)]);
    }
}
