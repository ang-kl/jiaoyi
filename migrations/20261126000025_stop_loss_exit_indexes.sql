-- Stop-loss review selects the newest exits by their effective close time.
CREATE INDEX IF NOT EXISTS strategy1_fills_stop_loss_exits
    ON strategy1_fills (account_id, (COALESCE(answered_at, sent_at)) DESC, id DESC)
    WHERE kind = 'broker_exit' AND outcome IN ('filled', 'partly_filled')
      AND detail->>'reason' = 'stop_loss';

CREATE INDEX IF NOT EXISTS strategy3_fills_stop_loss_exits
    ON strategy3_fills (account_id, (COALESCE(answered_at, sent_at)) DESC, id DESC)
    WHERE kind = 'broker_exit' AND outcome IN ('filled', 'partly_filled')
      AND detail->>'reason' = 'stop_loss';

-- Recover the session's prior skips, matching arm, and earlier openings.
CREATE INDEX IF NOT EXISTS trading_decisions_s3_skip_session
    ON trading_decisions (account_id, symbol, (detail->>'session_date'), at)
    WHERE kind = 's3_skip';

CREATE INDEX IF NOT EXISTS trading_decisions_s3_armed_pullback
    ON trading_decisions (account_id, symbol, (detail->>'prereg_hash'), id DESC)
    WHERE kind = 's3_pullback_state' AND reason = 'armed_pullback';

CREATE INDEX IF NOT EXISTS strategy3_orders_open_session_symbol
    ON strategy3_orders (account_id, symbol_id, session_date, decided_at)
    WHERE kind = 'open';
