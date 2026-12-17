//! Quote-only, connection-local follow-up. No dependency on actor admission,
//! broker replies, the order writer, or a database connection.
use super::*;
#[cfg(test)]
mod tests;

const HORIZONS_S: [i64; 3] = [5, 30, 60];

struct Signal {
    id: String,
    name: String,
    side: Dir,
    trigger: Quote,
    next: usize,
    // A quote-only same-side latency sample. Never passed to pricing.
    entry_proxy: Option<Value>,
    recross: Option<Recross>,
}

// Quote diagnostic only, bounded by the existing 60s follow-up. No event
// sender, rearm, new request or extra write. A geometry pass is not a fill.
struct Recross {
    session: Session,
    bounds: (i64, i64),
    digits: i32,
    previous: i64,
    inside: Option<i64>,
    outcome: Option<Value>,
}

impl Recross {
    fn observe(&mut self, side: Dir, trigger: i64, q: Quote, now: i64, digits: i32) {
        if self.outcome.is_some() {
            return;
        }
        let (low, high) = self.bounds;
        if now
            >= self
                .session
                .close
                .timestamp_millis()
                .min(self.session.open.timestamp_millis() + 95 * 60_000)
            || now > trigger + 60_000
        {
            self.outcome = Some(json!({"status":"window_ended"}));
        } else if !q.valid(now) || digits != self.digits || q.at() - self.previous > orb::MAX_AGE_MS
        {
            self.outcome = Some(json!({"status":"incomplete_evidence"}));
        } else if q.at() > self.previous {
            self.previous = q.at();
            if q.bid >= low && q.ask <= high && q.ask_ms.min(q.bid_ms) > trigger {
                self.inside.get_or_insert(q.at());
            } else if match side {
                Dir::Buy => q.ask < low,
                Dir::Sell => q.bid > high,
            } {
                self.outcome = Some(json!({"status":"opposite_break"}));
            } else if self.inside.is_some()
                && match side {
                    Dir::Buy => q.bid > high,
                    Dir::Sell => q.ask < low,
                }
            {
                let setup = orb::breakout_setup(side, low, high, q, digits, self.session);
                self.outcome = Some(
                    json!({"status":setup.as_ref().err().copied().unwrap_or("geometry_pass"),
                    "delay_ms":q.at()-trigger,"inside_ms":self.inside,"quote":snapshot(q),
                    "low_e5":low,"high_e5":high,"entry_e5":setup.ok().map(|s|s.entry)}),
                );
            }
        }
    }
}

pub(super) struct Markouts<'a> {
    account: i64,
    evidence: &'a mpsc::Sender<Evidence>,
    // Cash has one attempt per window, rolling signals rearm after 61 minutes.
    pending: HashMap<i64, Signal>,
}

fn snapshot(q: Quote) -> Value {
    json!({
        "at_ms":q.at(), "bid_e5":q.bid, "ask_e5":q.ask,
        "bid_age_ms":q.at()-q.bid_ms, "ask_age_ms":q.at()-q.ask_ms,
        "spread_e5":q.ask-q.bid,
        "spread_bps":20_000. * (q.ask-q.bid) as f64 / (q.ask as f64 + q.bid as f64)
    })
}

impl<'a> Markouts<'a> {
    pub(super) fn new(account: i64, evidence: &'a mpsc::Sender<Evidence>) -> Self {
        Self {
            account,
            evidence,
            pending: HashMap::new(),
        }
    }

    pub(super) fn start(
        &mut self,
        event: &FeedEvent,
        trigger: Quote,
        digits: i32,
        bounds: Option<(i64, i64)>,
    ) {
        let (Some(side), Some(at), Some(id)) =
            (event.side, event.trigger_at, event.signal_id(self.account))
        else {
            return;
        };
        // A detector veto (e.g. spread_over_quarter_r) still has a real crossing.
        Evidence {
            at,
            symbol: Some(event.name.clone()),
            kind: "opening_range_crossing",
            detail: json!({"signal_id":id,"symbol_id":event.id,"side":side,
                          "session_open":event.session.open,"trigger_at":at,
                          "has_setup":event.signal.is_ok(),"quote":snapshot(trigger)}),
        }
        .publish(self.evidence, self.account);
        let signal = Signal {
            id,
            name: event.name.clone(),
            side,
            trigger,
            next: 0,
            entry_proxy: None,
            recross: bounds
                .filter(|_| {
                    matches!(event.signal, Err("spread_over_quarter_r"))
                        && !matches!(event.name.as_str(), "BTCUSD" | "ETHUSD")
                })
                .map(|bounds| Recross {
                    session: event.session,
                    bounds,
                    digits,
                    previous: trigger.at(),
                    inside: None,
                    outcome: None,
                }),
        };
        if let Some(mut old) = self.pending.insert(event.id, signal) {
            old.take_due(at, None, Some("superseded"), self.evidence, self.account);
        }
    }

    pub(super) fn observe(
        &mut self,
        id: i64,
        name: &str,
        digits: i32,
        q: Quote,
        now: DateTime<Utc>,
    ) {
        let Some(pending) = self.pending.get_mut(&id) else {
            return;
        };
        let lost = (pending.name != name).then_some("symbol_changed");
        if let (None, Some(probe)) = (lost, &mut pending.recross) {
            probe.observe(
                pending.side,
                pending.trigger.at(),
                q,
                now.timestamp_millis(),
                digits,
            );
        }
        if lost.is_none() && pending.entry_proxy.is_none() && q.valid(now.timestamp_millis()) {
            let (sign, before, after, at) = match pending.side {
                Dir::Buy => (1., pending.trigger.ask, q.ask, q.ask_ms),
                Dir::Sell => (-1., pending.trigger.bid, q.bid, q.bid_ms),
            };
            let delay = at - pending.trigger.at();
            if (1000..=orb::MAX_AGE_MS).contains(&delay)
                && now.timestamp_millis() <= pending.trigger.at() + orb::MAX_AGE_MS
            {
                pending.entry_proxy = Some(json!({"delay_ms":delay,
                    "adverse_bps":sign*10000.*(after-before) as f64/before as f64,
                    "basis":"same_side_quote_only"}));
            }
        }
        if pending.take_due(now, Some(q), lost, self.evidence, self.account) {
            self.pending.remove(&id);
        }
    }

    // Called by the existing one-second timer and when broadcast lag invalidates the feed.
    pub(super) fn advance(&mut self, now: DateTime<Utc>, lost: Option<&str>) {
        self.pending
            .retain(|_, s| !s.take_due(now, None, lost, self.evidence, self.account));
    }
}

impl Signal {
    /// First fresh received two-sided book at or after each horizon. A late
    /// quote never substitutes for a missing earlier observation.
    fn take_due(
        &mut self,
        now: DateTime<Utc>,
        quote: Option<Quote>,
        lost: Option<&str>,
        tx: &mpsc::Sender<Evidence>,
        account: i64,
    ) -> bool {
        let ms = now.timestamp_millis();
        while let Some(&horizon_s) = HORIZONS_S.get(self.next) {
            let due = self.trigger.at() + horizon_s * 1000;
            let q = match lost {
                Some(_) => None,
                None if ms > due + orb::MAX_AGE_MS => None,
                None => match quote {
                    Some(q) if q.at() >= due && q.valid(ms) => Some(q),
                    _ => return false,
                },
            };
            let at = q
                .and_then(|p| DateTime::from_timestamp_millis(p.at()))
                .unwrap_or(now);
            let status = if q.is_some() {
                "observed"
            } else {
                lost.unwrap_or("no_fresh_quote")
            };
            let moves = q.map(|p| self.moves_bps(p));
            let recross = self.recross.as_ref().map(|probe| {
                probe.outcome.clone().unwrap_or_else(|| {
                    let status = if lost.is_some() || q.is_none() {
                        "incomplete_evidence"
                    } else if probe.inside.is_some() {
                        "returned_inside"
                    } else {
                        "no_return_observed"
                    };
                    json!({"status":status})
                })
            });
            Evidence {
                at,
                symbol: Some(self.name.clone()),
                kind: "opening_range_markout",
                detail: json!({"signal_id":self.id, "trigger_ms":self.trigger.at(),"side":self.side,
                    "horizon_s":horizon_s,"due_ms":due,"delay_ms":q.map(|p| p.at()-due),
                    "status":status,"quote":q.map(snapshot),"shadow_recross":recross,
                    "entry_latency_proxy":self.entry_proxy.take(),
                    "signed_mid_move_bps":moves.map(|m|m.0),
                    "executable_move_bps":moves.map(|m|m.1)}),
            }
            .publish(tx, account);
            self.next += 1;
        }
        true
    }

    // Positive favours the signal. Cross the spread once over a round trip.
    // These are quote comparisons, never receipts or fee-adjusted P&L.
    fn moves_bps(&self, q: Quote) -> (f64, f64) {
        let t = self.trigger;
        let (sign, entry, exit) = match self.side {
            Dir::Buy => (1., t.ask, q.bid),
            Dir::Sell => (-1., t.bid, q.ask),
        };
        let mid_delta = (q.bid - t.bid) as f64 + (q.ask - t.ask) as f64;
        (
            sign * 10_000. * mid_delta / (t.bid as f64 + t.ask as f64),
            sign * 10_000. * (exit - entry) as f64 / entry as f64,
        )
    }
}
