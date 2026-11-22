-- Frozen c90b588 outcomes query for row/column parity.
WITH owned AS MATERIALIZED (
 SELECT DISTINCT ON (e.position_id) e.position_id, i.entry_key, i.volume AS requested_volume, i.risk, i.side, i.symbol_id
 FROM trading_intents i JOIN trading_events e
   ON e.entry_key = i.entry_key AND e.account_id = i.account_id
 WHERE i.account_id = $1 AND i.kind = 'open' AND i.entry_key LIKE $2 || ':%'
   AND e.position_id IS NOT NULL AND e.kind = ANY($3)
 ORDER BY e.position_id, (e.volume > 0) DESC NULLS LAST, i.id
), opening_deal_events AS (
 SELECT position_id, SUM(volume)::bigint AS quantity FROM (
   SELECT DISTINCT ON (e.position_id, e.deal_id) e.position_id, e.volume
   FROM trading_events e JOIN owned o ON o.entry_key = e.entry_key AND o.position_id = e.position_id
   WHERE e.account_id = $1 AND e.kind = ANY($3) AND e.volume > 0 AND e.deal_id IS NOT NULL
   ORDER BY e.position_id, e.deal_id, e.id DESC
 ) d GROUP BY position_id
), opening_events AS (
 SELECT o.position_id, GREATEST(COALESCE(d.quantity,0),COALESCE((
  SELECT MAX(e.volume) FROM trading_events e WHERE e.account_id=$1
   AND e.entry_key=o.entry_key AND e.position_id=o.position_id
   AND e.kind=ANY($3) AND e.volume>0
 ),0))::bigint AS quantity
 FROM owned o LEFT JOIN opening_deal_events d ON d.position_id=o.position_id
), owned_orders AS MATERIALIZED (
 SELECT DISTINCT o.position_id, COALESCE(e.order_id,d.order_id) AS order_id
 FROM owned o JOIN trading_events e ON e.account_id=$1 AND e.entry_key=o.entry_key
  AND e.position_id=o.position_id AND e.kind=ANY($3) AND e.volume>0
 LEFT JOIN deals d ON d.account_id=$1 AND d.position_id=o.position_id
  AND d.deal_id=e.deal_id AND NOT d.is_closing AND d.filled_volume>0
), history AS (
 SELECT o.position_id,
   COALESCE(SUM(d.filled_volume) FILTER (WHERE NOT d.is_closing), 0)::bigint AS opened,
   COALESCE(SUM(d.filled_volume) FILTER (WHERE d.is_closing), 0)::bigint AS closed,
   BOOL_OR(d.is_closing AND (d.close_gross_profit IS NULL OR d.close_swap IS NULL
      OR d.close_commission IS NULL OR d.close_pnl_conversion_fee IS NULL OR COALESCE(d.close_money_digits,d.money_digits) IS NULL
      OR COALESCE(d.close_money_digits,d.money_digits) NOT BETWEEN 0 AND 18)) AS missing_costs,
   BOOL_OR(d.deal_status NOT IN ('FILLED','PARTIALLY_FILLED')) AS invalid_status,
   BOOL_OR(NOT d.is_closing AND NOT COALESCE((
     LOWER(d.trade_side)=o.side AND d.broker_symbol_id=o.symbol_id AND (
       EXISTS (SELECT 1 FROM trading_events e WHERE e.account_id=$1
        AND e.entry_key=o.entry_key AND e.position_id=o.position_id
        AND e.kind=ANY($3) AND e.volume>0 AND e.deal_id=d.deal_id)
       OR EXISTS (SELECT 1 FROM owned_orders x WHERE x.position_id=o.position_id
        AND x.order_id=d.order_id)
     )),false)) AS unowned_opening,
   MAX(d.executed_at) FILTER (WHERE d.is_closing) AS latest_history_close
 FROM owned o LEFT JOIN deals d ON d.account_id = $1 AND d.position_id = o.position_id AND d.filled_volume > 0
 GROUP BY o.position_id
), local_receipts AS (
 SELECT position_id, entry_key, SUM(volume)::bigint AS quantity, MAX(received_at) AS at FROM (
  SELECT DISTINCT ON (e.position_id,e.deal_id) e.position_id, i.entry_key, e.volume,e.received_at
  FROM trading_events e JOIN trading_intents i ON i.entry_key = e.entry_key AND i.account_id=e.account_id
  JOIN owned o ON o.position_id=e.position_id
  WHERE e.account_id=$1 AND i.kind='close' AND e.kind=ANY($3) AND e.volume>0 AND e.deal_id IS NOT NULL
  ORDER BY e.position_id,e.deal_id,e.id DESC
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
), closing_receipts AS (
 SELECT position_id,SUM(quantity)::bigint AS quantity,MAX(at) AS at FROM grouped_receipts GROUP BY position_id
)
SELECT o.position_id, o.entry_key, o.requested_volume, o.risk,
 COALESCE(e.quantity,0) AS receipt_opened, GREATEST(COALESCE(e.quantity,0),h.opened) AS opened,
 h.opened AS history_opened,h.closed,COALESCE(h.missing_costs,false) AS missing_costs,
 COALESCE(h.invalid_status,false) AS invalid_status,
 COALESCE(h.unowned_opening,false) AS unowned_opening, h.latest_history_close,
 COALESCE(c.quantity,0) AS observed_closed, c.at AS latest_exit,
 (EXISTS (
  SELECT 1 FROM trading_events x JOIN trading_intents i ON i.account_id=x.account_id AND i.entry_key=x.entry_key
  WHERE x.account_id=$1 AND x.position_id=o.position_id AND i.kind='close'
   AND x.kind=ANY($3) AND x.volume>0 AND x.deal_id IS NOT NULL
   AND NOT EXISTS (SELECT 1 FROM deals d WHERE d.account_id=$1 AND d.position_id=o.position_id AND d.deal_id=x.deal_id AND d.is_closing AND d.filled_volume>=x.volume)
 ) OR EXISTS (
  SELECT 1 FROM grouped_receipts g WHERE g.position_id=o.position_id AND g.entry_key LIKE $2||'-broker:%'
   AND NOT EXISTS (SELECT 1 FROM deals d WHERE d.account_id=$1 AND d.position_id=o.position_id AND d.is_closing
     AND d.filled_volume>=g.quantity AND g.entry_key=$2||'-broker:'||$1::text||':'||o.position_id::text||':'||d.deal_id::text)
 )) AS receipt_deal_missing,
 EXISTS (
  SELECT 1 FROM trading_events x WHERE x.account_id=$1 AND x.position_id=o.position_id
   AND x.entry_key=o.entry_key AND x.kind=ANY($3) AND x.volume>0 AND x.deal_id IS NOT NULL
   AND NOT EXISTS (SELECT 1 FROM deals d WHERE d.account_id=$1 AND d.position_id=o.position_id
    AND d.deal_id=x.deal_id AND NOT d.is_closing AND d.filled_volume>=x.volume)
 ) AS opening_receipt_deal_missing,
 EXISTS (
  SELECT 1 FROM trading_events x WHERE x.account_id=$1 AND x.position_id=o.position_id
   AND x.kind=ANY($3) AND x.volume>0 AND x.entry_key IS NULL
   AND NOT EXISTS (SELECT 1 FROM deals d WHERE d.account_id=$1 AND d.position_id=x.position_id
      AND d.deal_id=x.deal_id AND d.filled_volume>=x.volume)
   AND NOT EXISTS (SELECT 1 FROM grouped_receipts g WHERE g.position_id=x.position_id
      AND g.quantity>=x.volume AND g.entry_key=$2||'-broker:'||$1::text||':'||x.position_id::text||':'||x.deal_id::text)
 ) AS unmatched_owned_fill
FROM owned o JOIN history h ON h.position_id=o.position_id
LEFT JOIN opening_events e ON e.position_id=o.position_id
LEFT JOIN closing_receipts c ON c.position_id=o.position_id
