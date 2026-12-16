//! A single alternative trigger, confined to one quote connection and session.
//! The actor still owns sizing, costs, permissions, the durable key and the writer.
use super::*;

type Metadata = (String, i32, i64);

pub(super) struct Candidate {
    id: i64,
    metadata: Metadata,
    session: Session,
    side: Dir,
    bounds: (i64, i64),
    revision: u64,
    origin: String,
    start: i64,
    expires: i64,
    previous: Quote,
    returned: bool,
}

impl Candidate {
    pub(super) fn after_veto(
        account: i64,
        first: &FeedEvent,
        metadata: &Metadata,
        bounds: Option<(i64, i64)>,
        q: Quote,
    ) -> Option<Self> {
        if !matches!(first.signal, Err("spread_over_quarter_r"))
            || first.recross_of.is_some()
            || first.name != metadata.0
            || metadata.2 <= 0
            || !SYMBOLS.contains(&first.name.as_str())
        {
            return None;
        }
        let at = first.trigger_at?;
        let start = at.timestamp_millis();
        let session = first.session;
        let (low, high) = bounds?;
        let side = first.side?;
        // Never arm from an admission refusal, a persisted decision, a stale
        // trigger, or a rolling crypto event. Reproduce the detector result.
        if q.at() != start
            || !q.valid(start)
            || cash_session(&first.name, at) != Some(session)
            || at < session.open + chrono::Duration::minutes(5)
            || !matches!(
                orb::breakout_setup(side, low, high, q, metadata.1, session),
                Err("spread_over_quarter_r")
            )
        {
            return None;
        }
        Some(Self {
            id: first.id,
            metadata: metadata.clone(),
            session,
            side,
            bounds: (low, high),
            revision: first.revision?,
            origin: first.signal_id(account)?,
            start,
            expires: (start + 60_000)
                .min(session.close.timestamp_millis())
                .min(session.open.timestamp_millis() + 95 * 60_000),
            previous: q,
            returned: false,
        })
    }

    pub(super) fn expired(&self, now: DateTime<Utc>) -> bool {
        now.timestamp_millis() >= self.expires
    }

    /// None waits for evidence. Both terminal results consume the token.
    pub(super) fn observe(
        &mut self,
        metadata: &Metadata,
        q: Quote,
        now: DateTime<Utc>,
        checked: Instant,
        revision: u64,
    ) -> Option<Result<FeedEvent, &'static str>> {
        let ms = now.timestamp_millis();
        if self.expired(now) || !self.session.trading_at(now) {
            return Some(Err("window_ended"));
        }
        if revision != self.revision || metadata != &self.metadata {
            return Some(Err("context_changed"));
        }
        if !q.valid(ms)
            || q.at() - self.previous.at() > orb::MAX_AGE_MS
            || q.bid_ms < self.previous.bid_ms
            || q.ask_ms < self.previous.ask_ms
        {
            return Some(Err("incomplete_evidence"));
        }
        let later = q.at() > self.previous.at();
        self.previous = q;
        let (low, high) = self.bounds;
        if q.bid >= low && q.ask <= high {
            self.returned |= later && q.bid_ms.min(q.ask_ms) > self.start;
            return None;
        }
        let (same, opposite) = match self.side {
            Dir::Buy => (q.bid > high, q.ask < low),
            Dir::Sell => (q.ask < low, q.bid > high),
        };
        if opposite {
            return Some(Err("opposite_break"));
        }
        if !self.returned || !same {
            return None;
        }
        let deadline = self.expires.min(q.bid_ms.min(q.ask_ms) + orb::MAX_AGE_MS);
        if !later || deadline <= ms {
            return Some(Err("ambiguous_or_expired_cross"));
        }
        let setup = orb::breakout_setup(self.side, low, high, q, metadata.1, self.session);
        Some(setup.map(|s| FeedEvent {
            id: self.id,
            name: self.metadata.0.clone(),
            session: self.session,
            received: None,
            trigger_at: DateTime::from_timestamp_millis(q.at()),
            detected: checked,
            side: Some(self.side),
            revision: Some(self.revision),
            recross_of: Some(self.origin.clone()),
            signal: Ok((
                s,
                q,
                checked + Duration::from_millis((deadline - ms) as u64),
            )),
        }))
    }
}

#[cfg(test)]
mod tests;
