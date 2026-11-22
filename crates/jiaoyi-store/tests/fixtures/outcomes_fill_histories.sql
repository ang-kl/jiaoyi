-- Synthetic S3 positions 1–200, S1 position 201, and a different account reusing position 1.
INSERT INTO trading_intents (account_id, entry_key, client_msg_id, kind, position_id, symbol_id, side, volume, risk, max_risk)
SELECT 777, key, key, 'open', p, 1, 'buy', CASE p WHEN 4 THEN 110 WHEN 13 THEN 200 ELSE 100 END, 1, 1
FROM generate_series(1, 201) AS p
CROSS JOIN LATERAL (SELECT CASE WHEN p = 201 THEN 's1:' ELSE 's3:' END || p AS key) AS k;

INSERT INTO trading_events (account_id, entry_key, payload_type, kind, position_id, order_id, deal_id, volume, raw, received_at)
SELECT account_id, entry_key, 2126, CASE WHEN position_id = 1 THEN 'ORDER_PARTIAL_FILL' ELSE 'RECONCILED_FILL' END,
       position_id, CASE WHEN position_id <> 4 THEN position_id END, CASE WHEN position_id <> 5 THEN position_id * 100 END,
       CASE WHEN position_id = 1 THEN 32 WHEN position_id IN (15,16) THEN 0 ELSE 100 END, '', '2024-01-15 00:00Z'
FROM trading_intents;

-- 20,000 irrelevant stop amendments on owned positions, all with nonzero volume and the opening key.
INSERT INTO trading_events (account_id, entry_key, payload_type, kind, position_id, order_id, volume, raw, received_at)
SELECT account_id, entry_key, 2126, 'ORDER_REPLACED', position_id, position_id, 9999, '',
       '2024-01-15 00:00Z'::timestamptz + n * interval '1 second'
FROM trading_intents CROSS JOIN generate_series(1, 100) AS n WHERE position_id <= 200;

-- Duplicate partial-fill receipt revised upward, second partial, and a cumulative deal-less receipt.
-- A zero-volume receipt must not displace the last positive receipt for that deal.
INSERT INTO trading_events (account_id, entry_key, payload_type, kind, position_id, order_id, deal_id, volume, raw, received_at) VALUES
(777,'s3:1',2126,'RECONCILED_PARTIAL_FILL',1,1,100,40,'','2024-01-15 00:01Z'),
(777,'s3:1',2126,'ORDER_FILLED',1,1,102,60,'','2024-01-15 00:02Z'),
(777,'s3:1',2126,'RECONCILED_FILL',1,1,NULL,100,'','2024-01-15 00:03Z'),
(777,'s3:1',2126,'RECONCILED_PARTIAL_FILL',1,1,100,0,'','2024-01-15 00:04Z'),
-- Position 8's latest receipt shrank. The earlier, larger snapshot still counts.
(777,'s3:8',2126,'RECONCILED_PARTIAL_FILL',8,8,800,60,'','2024-01-15 00:04Z'),
(778,'s3:1',2126,'ORDER_FILLED',1,1,999,500,'','2024-01-15 00:00Z'),
(777,NULL,2126,'ORDER_FILLED',7,NULL,NULL,10,'','2024-01-15 00:05Z'),
(777,NULL,2126,'ORDER_FILLED',11,NULL,1199,100,'','2024-01-15 00:05Z');

INSERT INTO deals (account_id, deal_id, order_id, position_id, broker_symbol_id, volume, filled_volume,
                   trade_side, deal_status, created_at, executed_at, money_digits, is_closing, raw, fetched_at)
SELECT 777, p * 100, p, p, 1, v, v, 'BUY', 'FILLED', '2024-01-15 00:00Z', '2024-01-15 00:00Z', 2, false, '', now()
FROM generate_series(1,201) AS p
CROSS JOIN LATERAL (SELECT CASE WHEN p = 1 THEN 40 ELSE 100 END AS v) AS amount
WHERE p <> 6;

-- Position 2 has an unowned opening. Position 4's second deal belongs to the opening order
-- whose ID was available only from the first history deal. Neither extra has an event of its own.
INSERT INTO deals (account_id, deal_id, order_id, position_id, broker_symbol_id, volume, filled_volume,
                   trade_side, deal_status, created_at, executed_at, money_digits, is_closing, raw, fetched_at)
SELECT 777, d, o, p, 1, v, v, 'BUY', 'FILLED', '2024-01-15 00:02Z', '2024-01-15 00:02Z', 2, false, '', now()
FROM (VALUES (102,1,1,60), (202,999,2,10), (402,4,4,10)) AS extra(d,o,p,v);

INSERT INTO deals (account_id, deal_id, order_id, position_id, broker_symbol_id, volume, filled_volume,
                   trade_side, deal_status, created_at, executed_at, money_digits, is_closing,
                   close_gross_profit, close_swap, close_commission, close_pnl_conversion_fee, close_money_digits, raw, fetched_at)
SELECT 777, p * 100 + 1, p * 100 + 1, p, 1, v, v, 'SELL', CASE WHEN p = 12 THEN 'UNKNOWN' ELSE 'FILLED' END,
       '2024-01-15 00:10Z', '2024-01-15 00:10Z', 2, true, 100, 0, CASE WHEN p <> 3 THEN 0 END, 0, 2, '', now()
FROM generate_series(1,201) AS p CROSS JOIN LATERAL (SELECT CASE WHEN p = 4 THEN 110 ELSE 100 END AS v) AS amount;

INSERT INTO strategy3_orders (account_id, entry_key, label, prereg_hash, kind, symbol, symbol_id, position_id, side, decided_at, volume)
SELECT 777, 's3-broker:777:' || p || ':' || (p * 100 + CASE WHEN p IN (9,11) THEN 99 ELSE 1 END), 's3', 'test',
       'broker_exit', 'test', 1, p, 'sell', '2024-01-15 00:10Z', CASE WHEN p = 4 THEN 110 ELSE 100 END
FROM generate_series(1,200) AS p;
INSERT INTO strategy3_fills (account_id, entry_key, label, prereg_hash, kind, symbol, position_id, side, outcome, sent_at, volume)
SELECT account_id, entry_key, label, prereg_hash, kind, symbol, position_id, side, 'filled', decided_at, volume FROM strategy3_orders;

-- Position 10 has a local close intent and a strategy close row for the same key and deal.
INSERT INTO trading_intents (account_id, entry_key, client_msg_id, kind, position_id, symbol_id, side, volume, max_risk)
VALUES (777,'s3-broker:777:10:1001','close-10','close',10,1,'sell',100,1);
INSERT INTO trading_events (account_id, entry_key, payload_type, kind, position_id, deal_id, volume, raw, received_at) VALUES
(777,'s3-broker:777:10:1001',2126,'ORDER_PARTIAL_FILL',10,1001,80,'','2024-01-15 00:09Z'),
(777,'s3-broker:777:10:1001',2126,'RECONCILED_FILL',10,1001,100,'','2024-01-15 00:10Z');
INSERT INTO strategy1_fills (account_id, entry_key, label, prereg_hash, kind, symbol, position_id, side, outcome, sent_at, volume)
VALUES (777,'s1-broker:777:201:20101','s1','test','broker_exit','test',201,'sell','filled','2024-01-15 00:10Z',100);


-- Two matching opens: 14's original positive fill wins on the older intent ID;
-- 15's later intent wins on its positive volume. For 16 a valid zero-volume
-- receipt retains ownership despite a positive event without a matching intent.
INSERT INTO trading_intents (account_id, entry_key, client_msg_id, kind, position_id, symbol_id, side, volume, risk, max_risk) VALUES
(777,'s3:14-alternate','alternate-14','open',14,1,'sell',500,2,2),
(777,'s3:15-positive','positive-15','open',15,1,'buy',100,1,1);
INSERT INTO trading_events (account_id, entry_key, payload_type, kind, position_id, order_id, deal_id, volume, raw, received_at) VALUES
(777,'s3:14-alternate',2126,'ORDER_FILLED',14,14,1400,100,'','2024-01-15 00:05Z'),
(777,'s3:15-positive',2126,'ORDER_FILLED',15,15,1500,100,'','2024-01-15 00:05Z'),
(777,'broker-manual',2126,'ORDER_FILLED',16,16,1600,100,'','2024-01-15 00:05Z'),
-- Position 202 has no matching intent of either strategy.
(777,'s3:202-unmatched',2126,'ORDER_FILLED',202,202,20200,100,'','2024-01-15 00:05Z');
