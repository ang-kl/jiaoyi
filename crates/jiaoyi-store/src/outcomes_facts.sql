-- Keep the literal predicate aligned with FILL_KINDS and the partial index.
-- The literal lets PostgreSQL prove index eligibility in a generic plan.
WITH account_fill_events AS MATERIALIZED (
 SELECT e.id, e.position_id, e.entry_key, e.order_id, e.deal_id, e.volume, e.received_at
 FROM trading_events e
 WHERE e.account_id = $1 AND e.position_id IS NOT NULL
   AND e.kind IN ('ORDER_FILLED','ORDER_PARTIAL_FILL','RECONCILED_FILL','RECONCILED_PARTIAL_FILL')
), owned AS MATERIALIZED (
 -- Rank matching intents first and drop unmatched winners after DISTINCT ON.
 -- This lets a generic plan estimate the sort and deduplication from the fill
 -- population even when it estimates very few matches for the strategy prefix.
 SELECT position_id, entry_key, requested_volume, risk, side, symbol_id FROM (
   SELECT DISTINCT ON (e.position_id)
     e.position_id, i.entry_key, i.volume AS requested_volume, i.risk, i.side, i.symbol_id
   FROM account_fill_events e
   LEFT JOIN trading_intents i ON i.account_id = $1 AND i.kind = 'open'
      AND i.entry_key = e.entry_key AND i.entry_key LIKE $2 || ':%'
   ORDER BY e.position_id, (i.id IS NULL), (e.volume > 0) DESC NULLS LAST, i.id
 ) winners WHERE entry_key IS NOT NULL
), owned_fill_events AS MATERIALIZED (
 SELECT e.* FROM account_fill_events e JOIN owned o ON o.position_id = e.position_id
), opening_fills AS MATERIALIZED (
 SELECT e.*
 FROM owned_fill_events e JOIN owned o ON o.position_id = e.position_id AND o.entry_key = e.entry_key
 WHERE e.volume > 0
), owned_deals AS MATERIALIZED (
 SELECT d.position_id, d.deal_id, d.order_id, d.broker_symbol_id, d.filled_volume, d.trade_side,
   d.deal_status, d.is_closing, d.executed_at, d.close_gross_profit, d.close_swap, d.close_commission,
   d.close_pnl_conversion_fee, d.close_money_digits, d.money_digits
 FROM owned o JOIN deals d ON d.account_id = $1 AND d.position_id = o.position_id AND d.filled_volume > 0
), opening_receipts AS MATERIALIZED (
 -- The newest receipt for each deal contributes to the sum. All receipt
 -- volumes, even without a deal ID, contribute to the snapshot maximum.
 SELECT DISTINCT ON (position_id, deal_id) position_id, deal_id, volume,
   MAX(volume) OVER (PARTITION BY position_id, deal_id) AS max_volume
 FROM opening_fills
 ORDER BY position_id, deal_id, id DESC
), opening_events AS MATERIALIZED (
 SELECT position_id,
   GREATEST(COALESCE(SUM(volume) FILTER (WHERE deal_id IS NOT NULL), 0), MAX(max_volume))::bigint AS quantity
 FROM opening_receipts GROUP BY position_id
), owned_orders AS MATERIALIZED (
 SELECT DISTINCT e.position_id, COALESCE(e.order_id,d.order_id) AS order_id
 FROM opening_fills e LEFT JOIN owned_deals d ON d.position_id = e.position_id
   AND d.deal_id = e.deal_id AND NOT d.is_closing
), history AS MATERIALIZED (
 SELECT o.position_id,
   COALESCE(SUM(d.filled_volume) FILTER (WHERE NOT d.is_closing), 0)::bigint AS opened,
   COALESCE(SUM(d.filled_volume) FILTER (WHERE d.is_closing), 0)::bigint AS closed,
   BOOL_OR(d.is_closing AND (d.close_gross_profit IS NULL OR d.close_swap IS NULL
      OR d.close_commission IS NULL OR d.close_pnl_conversion_fee IS NULL OR COALESCE(d.close_money_digits,d.money_digits) IS NULL
      OR COALESCE(d.close_money_digits,d.money_digits) NOT BETWEEN 0 AND 18)) AS missing_costs,
   BOOL_OR(d.deal_status NOT IN ('FILLED','PARTIALLY_FILLED')) AS invalid_status,
   BOOL_OR(NOT d.is_closing AND NOT COALESCE((
     LOWER(d.trade_side) = o.side AND d.broker_symbol_id = o.symbol_id
     AND (r.deal_id IS NOT NULL OR x.order_id IS NOT NULL)
   ),false)) AS unowned_opening,
   MAX(d.executed_at) FILTER (WHERE d.is_closing) AS latest_history_close
 FROM owned o
 LEFT JOIN owned_deals d ON d.position_id = o.position_id
 LEFT JOIN opening_receipts r ON r.position_id = d.position_id AND r.deal_id = d.deal_id
 LEFT JOIN owned_orders x ON x.position_id = d.position_id AND x.order_id = d.order_id
 GROUP BY o.position_id
), local_close_fills AS MATERIALIZED (
 SELECT e.*
 FROM owned_fill_events e JOIN trading_intents i ON i.account_id = $1 AND i.entry_key = e.entry_key
 WHERE i.kind = 'close' AND e.volume > 0 AND e.deal_id IS NOT NULL
), local_receipts AS (
 SELECT position_id, entry_key, SUM(volume)::bigint AS quantity, MAX(received_at) AS at FROM (
   SELECT DISTINCT ON (position_id,deal_id) position_id, entry_key, volume, received_at
   FROM local_close_fills
   ORDER BY position_id,deal_id,id DESC
 ) d GROUP BY position_id,entry_key
), fills AS (
 SELECT DISTINCT ON (f.entry_key) f.position_id,f.entry_key,f.volume AS quantity,
   COALESCE(f.answered_at,f.sent_at) AS at
 FROM strategy3_fills f JOIN owned o ON o.position_id=f.position_id
 WHERE $2='s3' AND f.account_id=$1 AND f.kind IN ('broker_exit','tp1','session_end')
   AND f.outcome IN ('filled','partly_filled') AND f.volume>0
 ORDER BY f.entry_key,f.id DESC
), s1_fills AS (
 SELECT DISTINCT ON (f.entry_key) f.position_id,f.entry_key,f.volume AS quantity,
   COALESCE(f.answered_at,f.sent_at) AS at
 FROM strategy1_fills f JOIN owned o ON o.position_id=f.position_id
 WHERE $2='s1' AND f.account_id=$1 AND f.kind='broker_exit'
   AND f.outcome IN ('filled','partly_filled') AND f.volume>0
 ORDER BY f.entry_key,f.id DESC
), grouped_receipts AS MATERIALIZED (
 SELECT position_id,entry_key,MAX(quantity) AS quantity, MAX(at) AS at
 FROM (SELECT * FROM local_receipts UNION ALL SELECT * FROM fills UNION ALL SELECT * FROM s1_fills) r
 GROUP BY position_id,entry_key
), closing_receipts AS MATERIALIZED (
 SELECT position_id,SUM(quantity)::bigint AS quantity,MAX(at) AS at FROM grouped_receipts GROUP BY position_id
), missing_close_deals AS (
 SELECT e.position_id
 FROM local_close_fills e LEFT JOIN owned_deals d ON d.position_id = e.position_id
   AND d.deal_id = e.deal_id AND d.is_closing AND d.filled_volume >= e.volume
 WHERE d.deal_id IS NULL
 UNION
 SELECT g.position_id
 FROM grouped_receipts g LEFT JOIN owned_deals d ON d.position_id = g.position_id
   AND d.is_closing AND d.filled_volume >= g.quantity
   AND g.entry_key = $2||'-broker:'||$1::text||':'||d.position_id::text||':'||d.deal_id::text
 WHERE g.entry_key LIKE $2||'-broker:%' AND d.deal_id IS NULL
), missing_open_deals AS (
 SELECT DISTINCT r.position_id
 FROM opening_receipts r LEFT JOIN owned_deals d ON d.position_id = r.position_id
   AND d.deal_id = r.deal_id AND NOT d.is_closing AND d.filled_volume >= r.max_volume
 WHERE r.deal_id IS NOT NULL AND d.deal_id IS NULL
), unmatched_fills AS (
 SELECT DISTINCT e.position_id
 FROM owned_fill_events e
 LEFT JOIN owned_deals d ON d.position_id = e.position_id AND d.deal_id = e.deal_id
   AND d.filled_volume >= e.volume
 LEFT JOIN grouped_receipts g ON g.position_id = e.position_id AND g.quantity >= e.volume
   AND g.entry_key = $2||'-broker:'||$1::text||':'||e.position_id::text||':'||e.deal_id::text
 WHERE e.volume > 0 AND e.entry_key IS NULL AND d.deal_id IS NULL AND g.entry_key IS NULL
)
SELECT o.position_id, o.entry_key, o.requested_volume, o.risk,
 COALESCE(e.quantity,0) AS receipt_opened, GREATEST(COALESCE(e.quantity,0),h.opened) AS opened,
 h.opened AS history_opened,h.closed,COALESCE(h.missing_costs,false) AS missing_costs,
 COALESCE(h.invalid_status,false) AS invalid_status,
 COALESCE(h.unowned_opening,false) AS unowned_opening, h.latest_history_close,
 COALESCE(c.quantity,0) AS observed_closed, c.at AS latest_exit,
 m.position_id IS NOT NULL AS receipt_deal_missing,
 p.position_id IS NOT NULL AS opening_receipt_deal_missing,
 u.position_id IS NOT NULL AS unmatched_owned_fill
FROM owned o JOIN history h ON h.position_id=o.position_id
LEFT JOIN opening_events e ON e.position_id=o.position_id
LEFT JOIN closing_receipts c ON c.position_id=o.position_id
LEFT JOIN missing_close_deals m ON m.position_id=o.position_id
LEFT JOIN missing_open_deals p ON p.position_id=o.position_id
LEFT JOIN unmatched_fills u ON u.position_id=o.position_id
