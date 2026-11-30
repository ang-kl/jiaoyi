-- Bound the newest two-sided sample on each tick partition before computing the median.
CREATE INDEX IF NOT EXISTS ticks_account_symbol_twosided_time
    ON ticks (account_id, broker_symbol_id, received_at DESC)
    INCLUDE (bid_e5, ask_e5)
    WHERE bid_e5 IS NOT NULL AND ask_e5 IS NOT NULL;
