-- psql -X -v ON_ERROR_STOP=1 -v day=2026-12-02 -f day_budget_audit.sql
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL statement_timeout='4s';
SET LOCAL TIME ZONE 'Asia/Singapore';
-- Current activation can change. Only the reservation proves guard use for a past entry.
SELECT p.account_id, p.enabled AS enabled_now, p.activated_at AS latest_activation,
       o.equity_usd AS day_opening_equity, o.source,
       trunc(o.equity_usd * CASE p.account_id WHEN 43002148 THEN .04 ELSE .02 END,2) AS limit_usd
FROM day_budget_policy p LEFT JOIN day_budget_opening o
  ON o.account_id=p.account_id AND o.sgt_day=:'day'::date
WHERE p.account_id IN (43002148,46130058) ORDER BY 1;
SELECT i.account_id,i.entry_key,i.created_at,i.risk AS entry_risk_usd,
       r.planned_usd AS reserved_usd, i.day_budget_proof->>'stop_loss' AS observed_stop_risk,
       i.day_budget_proof->>'equity' AS observed_equity
FROM trading_intents i LEFT JOIN day_budget_reservations r USING(entry_key)
WHERE i.account_id IN (43002148,46130058) AND i.kind='open'
  AND i.created_at>=:'day'::date AND i.created_at<:'day'::date+1 ORDER BY i.created_at,i.id;
ROLLBACK;
