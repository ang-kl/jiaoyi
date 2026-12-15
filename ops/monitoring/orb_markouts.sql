-- Read-only. Bind $1 account id, $2 inclusive and $3 exclusive trigger times (timestamptz).
-- A missing observation, decision or quote remains unknown. No trade is implied.
WITH receipts AS (
    SELECT DISTINCT symbol, kind, reason, detail, detail->>'signal_id' AS signal_id,
           COALESCE(detail->>'side', detail#>>'{setup,side}') AS side,
           COALESCE((detail->>'trigger_at')::timestamptz,
                    to_timestamp((detail->>'trigger_ms')::bigint / 1000.0)) AS trigger_at
    FROM trading_decisions
    WHERE account_id = $1 AND at >= $2::timestamptz
      AND at < $3::timestamptz + interval '2 minutes'
      AND kind IN ('opening_range_crossing', 'opening_range_decision', 'opening_range_markout')
      AND detail->>'signal_id' IS NOT NULL
), rows_in_scope AS MATERIALIZED (
    -- Suppress conflicting receipts instead of multiplying observations in the joins.
    SELECT *, count(*) OVER (
        PARTITION BY symbol, signal_id, kind, detail->>'horizon_s'
    ) AS variants
    FROM receipts
    WHERE trigger_at >= $2 AND trigger_at < $3
), signals AS (
    -- Include partial evidence on disconnect or diagnostic queue saturation.
    SELECT symbol, signal_id, min(trigger_at) AS trigger_at,
           CASE WHEN min(side) = max(side) THEN min(side) END AS side,
           bool_or(variants > 1) OR min(side) IS DISTINCT FROM max(side)
               OR min(trigger_at) <> max(trigger_at) AS conflicting_receipts
    FROM rows_in_scope
    GROUP BY symbol, signal_id
)
SELECT $1 AS account_id, s.symbol, s.signal_id, s.trigger_at, s.side, s.conflicting_receipts,
       c.detail->'quote' AS trigger_quote,
       d.reason AS decision, d.detail->>'entry_key' AS entry_key,
       d.detail#>>'{outcome,outcome}' AS broker_outcome,
       h.seconds AS horizon_s, m.detail->>'status' AS observation,
       (m.detail->>'delay_ms')::bigint AS delay_ms, m.detail->'quote' AS horizon_quote,
       (m.detail->>'signed_mid_move_bps')::float8 AS signed_mid_move_bps,
       (m.detail->>'executable_move_bps')::float8 AS executable_move_bps,
       d.detail->'slippage' AS slippage,
       -- Same signal across horizons. Require a matching pre-send detector rejection.
       CASE WHEN NOT s.conflicting_receipts AND d.reason='spread_over_quarter_r'
                 AND d.detail->>'stage'='detector' AND c.detail->>'has_setup'='false'
                 AND d.detail->>'entry_key' IS NULL AND d.detail->'outcome' IS NULL
            THEN m.detail->'shadow_recross' END AS shadow_recross
FROM signals s
CROSS JOIN (VALUES (5), (30), (60)) h(seconds)
LEFT JOIN rows_in_scope c ON (c.symbol,c.signal_id) = (s.symbol,s.signal_id)
    AND c.kind = 'opening_range_crossing' AND c.variants = 1
LEFT JOIN rows_in_scope d ON (d.symbol,d.signal_id) = (s.symbol,s.signal_id)
    AND d.kind = 'opening_range_decision' AND d.variants = 1
LEFT JOIN rows_in_scope m ON (m.symbol,m.signal_id) = (s.symbol,s.signal_id)
    AND m.kind = 'opening_range_markout' AND m.variants = 1 AND (m.detail->>'horizon_s')::int = h.seconds
ORDER BY s.trigger_at, s.symbol, s.signal_id, h.seconds;
