-- Synthetic stop-loss reviews for 15 January 2024 UTC, queried for accounts 701 and 702.
INSERT INTO accounts (account_id, environment, login, currency, role, enabled)
VALUES (701, 'demo', 701, 'USD', 'trader', true), (702, 'live', 702, 'USD', 'trader', true),
       (703, 'demo', 703, 'USD', 'trader', true);

INSERT INTO trading_intents (account_id, entry_key, client_msg_id, kind, symbol_id, side,
                             volume, relative_stop, risk, max_risk, created_at)
VALUES (701, 's1:yen', 'yen-open', 'open', 11, 'buy', 100, 25000, 1, 2, '2024-01-15 08:00Z'),
       (702, 's3:gold', 'gold-open', 'open', 33, 'sell', 100, 50000, 2, 3, '2024-01-15 10:00Z');

INSERT INTO strategy1_fills (account_id, entry_key, label, prereg_hash, kind, symbol, position_id,
                             side, outcome, sent_at, answered_at, detail)
VALUES
    (701, 's1:yen', 'jiaoyi-s1', 's1-hash', 'open', 'USDJPY', 1001, 'buy', 'filled',
     '2024-01-15 08:00Z', '2024-01-15 08:01Z', '{}'),
    -- Effective close comes from answered_at; S3 below uses the sent_at fallback.
    (701, 's1:yen-exit', 'jiaoyi-s1', 's1-hash', 'broker_exit', 'USDJPY', 1001, 'sell', 'filled',
     '2024-01-15 11:59Z', '2024-01-15 12:00Z', '{"deal_id":101,"reason":"stop_loss"}'),
    (701, 's1:yen-tp', 'jiaoyi-s1', 's1-hash', 'broker_exit', 'USDJPY', 1001, 'sell', 'filled',
     '2024-01-15 12:01Z', NULL, '{"deal_id":102,"reason":"take_profit"}');

INSERT INTO strategy3_orders (account_id, entry_key, label, prereg_hash, kind, symbol, symbol_id,
                              position_id, side, session_date, decided_at, detail)
SELECT 702, entry_key, 'jiaoyi-s3', '18392', kind, 'XAUUSD', 33, position_id, side,
       DATE '2024-01-15', decided_at::timestamptz, detail::jsonb
FROM (VALUES
    ('s3:gold-prior', 'open', 3002, 'sell', '2024-01-15 08:30Z', '{"session":{"open":"08:00"}}'),
    ('s3:gold', 'open', 3003, 'sell', '2024-01-15 10:00Z', '{"armed":{"level":26},"session":{"open":"08:00"}}'),
    ('s3:gold-exit', 'broker_exit', 3003, 'buy', '2024-01-15 15:00Z', '{}'),
    ('s3:gold-failed', 'broker_exit', 3003, 'buy', '2024-01-15 15:01Z', '{}')
) AS rows(entry_key, kind, position_id, side, decided_at, detail);

INSERT INTO strategy3_fills (account_id, entry_key, label, prereg_hash, kind, symbol, position_id,
                             side, outcome, sent_at, answered_at, detail)
VALUES
    (702, 's3:gold', 'jiaoyi-s3', '18392', 'open', 'XAUUSD', 3003, 'sell', 'filled',
     '2024-01-15 10:00Z', '2024-01-15 10:01Z', '{}'),
    (702, 's3:gold-exit', 'jiaoyi-s3', '18392', 'broker_exit', 'XAUUSD', 3003, 'buy', 'partly_filled',
     '2024-01-15 15:00Z', NULL, '{"reason":"stop_loss","deal_id":303}'),
    (702, 's3:gold-failed', 'jiaoyi-s3', '18392', 'broker_exit', 'XAUUSD', 3003, 'buy', 'rejected',
     '2024-01-15 15:01Z', NULL, '{"reason":"stop_loss","deal_id":304}');

INSERT INTO trading_events (account_id, entry_key, position_id, symbol_id, kind, payload_type, received_at, raw)
VALUES
    (701, 's1:yen', 1001, 11, 'ENTRY_VALIDATED_BEFORE_SEND', 1, '2024-01-15 08:00Z', '\x01'),
    (701, 's1:yen', 1001, 11, 'ORDER_FILLED', 1, '2024-01-15 08:01Z', '\x02'),
    (702, 's3:gold', 3003, 33, 'ENTRY_VALIDATED_BEFORE_SEND', 1, '2024-01-15 10:00Z', '\x03'),
    (702, 's3:gold', 3003, 33, 'ORDER_FILLED', 1, '2024-01-15 10:01Z', '\x04');

INSERT INTO trading_decisions (account_id, symbol, at, kind, reason, detail)
VALUES
    (701, 'USDJPY', '2024-01-15 08:00Z', 'sent', 'open', '{"entry_key":"s1:yen","marker":"s1-entry"}'),
    (702, 'XAUUSD', '2024-01-15 08:20Z', 's3_skip', 'cost',
     '{"label":"jiaoyi-s3","prereg_hash":"18392","session_date":"2024-01-15","session":{"open":"08:00"},"skip_code":"cost_ge_r"}'),
    (702, 'XAUUSD', '2024-01-15 09:00Z', 's3_pullback_state', 'armed_pullback',
     '{"prereg_hash":"18392","state":{"level":26}}'),
    -- Later receipts with the wrong state or account must not displace the genuine arm above.
    (702, 'XAUUSD', '2024-01-15 09:01Z', 's3_pullback_state', 'armed_pullback',
     '{"prereg_hash":"18392","state":{"level":27}}'),
    (703, 'XAUUSD', '2024-01-15 09:02Z', 's3_pullback_state', 'armed_pullback',
     '{"prereg_hash":"18392","state":{"level":26},"wrong_account":true}');

-- Earlier synthetic sessions supply many ordinary fills and occasional stop-loss exits.
-- Keep the same accounts in that history so account-only indexes are less selective.
INSERT INTO strategy1_fills (account_id, entry_key, label, prereg_hash, kind, symbol, position_id,
                             outcome, sent_at, detail)
SELECT 701, 's1:hist-' || n, 'jiaoyi-s1', 's1-hash', 'broker_exit', 'USDJPY', 10000 + n,
       'filled', TIMESTAMPTZ '2024-01-02 08:00Z' + n * INTERVAL '1 second',
       jsonb_build_object('reason', CASE WHEN n % 32 = 0 THEN 'stop_loss' ELSE 'take_profit' END,
                          'deal_id', 10000 + n)
FROM generate_series(1, 4096) n;

INSERT INTO strategy3_orders (account_id, entry_key, label, prereg_hash, kind, symbol, symbol_id,
                              session_date, decided_at)
SELECT 702, 's3:hist-' || n, 'jiaoyi-s3', '18392',
       CASE WHEN n % 8 = 0 THEN 'open' ELSE 'broker_exit' END, 'XAUUSD', 33, DATE '2024-01-02',
       TIMESTAMPTZ '2024-01-02 08:00Z' + n * INTERVAL '1 second'
FROM generate_series(1, 4096) n;

INSERT INTO strategy3_fills (account_id, entry_key, label, prereg_hash, kind, symbol, position_id,
                             outcome, sent_at, detail)
SELECT account_id, entry_key, label, prereg_hash, kind, symbol, 20000 + id, 'filled', decided_at,
       jsonb_build_object('reason', CASE WHEN id % 32 = 0 THEN 'stop_loss' ELSE 'take_profit' END,
                          'deal_id', 20000 + id)
FROM strategy3_orders WHERE session_date = DATE '2024-01-02';

INSERT INTO trading_decisions (account_id, symbol, at, kind, reason, detail)
SELECT 702, 'XAUUSD', TIMESTAMPTZ '2024-01-02 08:00Z' + n * INTERVAL '1 second',
       CASE n % 8 WHEN 0 THEN 's3_skip' WHEN 1 THEN 's3_pullback_state' ELSE 'sent' END,
       CASE n % 8 WHEN 0 THEN 'cost' WHEN 1 THEN 'armed_pullback' ELSE 'open' END,
       '{"label":"jiaoyi-s3","prereg_hash":"v6","session_date":"2024-01-02"}'::jsonb
FROM generate_series(1, 4096) n;

ANALYZE accounts;
ANALYZE trading_intents;
ANALYZE trading_events;
ANALYZE trading_decisions;
ANALYZE strategy1_fills;
ANALYZE strategy3_fills;
ANALYZE strategy3_orders;
