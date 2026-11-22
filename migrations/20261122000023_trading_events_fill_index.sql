-- Restrict outcome reads to fill evidence, excluding trailing-stop updates.
CREATE INDEX IF NOT EXISTS trading_events_fills_account_position
    ON trading_events (account_id, position_id, entry_key, deal_id, volume, id DESC)
    WHERE kind IN (
        'ORDER_FILLED',
        'ORDER_PARTIAL_FILL',
        'RECONCILED_FILL',
        'RECONCILED_PARTIAL_FILL'
    );
