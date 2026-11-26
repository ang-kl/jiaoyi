//! Observe a submitted watchlist level against fresh broker prices.
//!
//! The caller selects and validates the price basis, including the freshness of
//! individual quote sides if applicable. Prices and levels use the same integer
//! units. This detector covers one setup during one continuous quote stream.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Above,
    Below,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observation {
    Waiting,
    Crossed,
    Missed,
    Expired,
    Ignored,
}

#[derive(Debug)]
pub struct Breakout {
    direction: Direction,
    level: i64,
    armed_at_ms: i64,
    expires_at_ms: i64,
    max_quote_age_ms: i64,
    last_quote_ms: Option<i64>,
    finished: bool,
}

impl Breakout {
    pub fn new(
        direction: Direction,
        level: i64,
        armed_at_ms: i64,
        expires_at_ms: i64,
        max_quote_age_ms: i64,
    ) -> Option<Self> {
        (armed_at_ms >= 0 && expires_at_ms > armed_at_ms && max_quote_age_ms > 0).then_some(Self {
            direction,
            level,
            armed_at_ms,
            expires_at_ms,
            max_quote_age_ms,
            last_quote_ms: None,
            finished: false,
        })
    }

    pub fn observe(&mut self, now_ms: i64, quote_ms: i64, price: i64) -> Observation {
        if self.finished {
            return Observation::Ignored;
        }
        if now_ms >= self.expires_at_ms {
            self.finished = true;
            return Observation::Expired;
        }
        if quote_ms < self.armed_at_ms
            || quote_ms > now_ms
            || now_ms - quote_ms > self.max_quote_age_ms
            || self.last_quote_ms.is_some_and(|last| quote_ms <= last)
        {
            return Observation::Ignored;
        }

        let past_level = match self.direction {
            Direction::Above => price > self.level,
            Direction::Below => price < self.level,
        };
        let previous_is_fresh = self
            .last_quote_ms
            .is_some_and(|last| quote_ms - last <= self.max_quote_age_ms);
        self.last_quote_ms = Some(quote_ms);

        if !past_level {
            return Observation::Waiting;
        }
        self.finished = true;
        if previous_is_fresh {
            Observation::Crossed
        } else {
            Observation::Missed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn breakout(direction: Direction) -> Breakout {
        Breakout::new(direction, 100, 10, 30, 5).unwrap()
    }

    #[test]
    fn crossing_requires_a_move_beyond_the_level_in_the_requested_direction() {
        for (direction, starting_price, crossed_price) in
            [(Direction::Above, 99, 101), (Direction::Below, 101, 99)]
        {
            let mut breakout = breakout(direction);
            assert_eq!(
                breakout.observe(10, 10, starting_price),
                Observation::Waiting
            );
            assert_eq!(breakout.observe(11, 11, 100), Observation::Waiting);
            assert_eq!(
                breakout.observe(12, 12, starting_price),
                Observation::Waiting
            );
            assert_eq!(
                breakout.observe(13, 13, crossed_price),
                Observation::Crossed
            );
            assert_eq!(
                breakout.observe(14, 14, crossed_price),
                Observation::Ignored
            );
        }
    }

    #[test]
    fn first_price_past_the_level_or_crossing_after_a_gap_is_missed() {
        let mut initial = breakout(Direction::Above);
        assert_eq!(initial.observe(10, 10, 101), Observation::Missed);
        let mut after_gap = breakout(Direction::Above);
        assert_eq!(after_gap.observe(10, 10, 99), Observation::Waiting);
        assert_eq!(after_gap.observe(16, 16, 101), Observation::Missed);
    }

    #[test]
    fn ignores_prearm_stale_future_and_out_of_order_prices_and_expires() {
        let mut breakout = breakout(Direction::Above);
        assert_eq!(breakout.observe(10, 9, 101), Observation::Ignored);
        assert_eq!(breakout.observe(20, 13, 101), Observation::Ignored);
        assert_eq!(breakout.observe(20, 21, 101), Observation::Ignored);
        assert_eq!(breakout.observe(20, 20, 99), Observation::Waiting);
        assert_eq!(breakout.observe(20, 20, 101), Observation::Ignored);
        assert_eq!(breakout.observe(21, 19, 101), Observation::Ignored);
        assert_eq!(breakout.observe(30, 29, 101), Observation::Expired);
        assert_eq!(breakout.observe(31, 31, 101), Observation::Ignored);
    }
}
