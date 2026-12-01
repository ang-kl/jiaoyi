-- Run with psql -XqAt -v account=... -v instrument=... -v day=YYYY-MM-DD.
-- Output is one store.json document. No keys, fills, account values or orders.
\set ON_ERROR_STOP on
BEGIN READ ONLY;
SET LOCAL TIME ZONE 'UTC';
SET LOCAL statement_timeout = '15s';
WITH bounds AS (
  SELECT :'account'::bigint AS acct, :'instrument'::bigint AS instrument,
         (:'day'::date + time '08:35') AT TIME ZONE 'Asia/Tokyo' AS lo,
         (:'day'::date + time '11:30') AT TIME ZONE 'Asia/Tokyo' AS hi
  WHERE :'day'::date BETWEEN DATE '2026-10-26' AND DATE '2026-12-30'
    AND :'account'::bigint IN (43002148, 46130058, 49236051)
), instrument AS (
  SELECT b.*, a.environment
  FROM bounds b JOIN accounts a ON a.account_id=b.acct
  JOIN symbols s ON s.account_id=b.acct AND s.broker_symbol_id=b.instrument
  WHERE s.name='JPN225' AND b.hi <= now()
), coverage AS (
  SELECT h.side, range_agg(tstzrange(h.window_from, h.window_to + interval '1 ms', '[)'))
                   @> tstzrange(i.lo, i.hi, '[)') AS complete
  FROM instrument i JOIN history_fetches h ON (h.account_id,h.broker_symbol_id)=(i.acct,i.instrument)
  WHERE h.kind='download' AND h.status='ok' AND h.complete
    AND h.window_from < i.hi AND h.window_to >= i.lo
  GROUP BY h.side,i.lo,i.hi
), sides AS (
  SELECT t.side, json_agg(json_build_object('ts_ms',(extract(epoch from t.ts)*1000)::bigint,
                                           'price_e5',t.price_e5) ORDER BY t.ts,t.price_e5,t.dup) AS ticks
  FROM instrument i JOIN ticks_history t ON (t.account_id,t.broker_symbol_id)=(i.acct,i.instrument)
  WHERE t.ts>=i.lo AND t.ts<i.hi AND t.source='broker_history'
    AND (SELECT count(*) FROM coverage WHERE complete)=2
  GROUP BY t.side
)
SELECT json_build_object('source','jiaoyi.ticks_history','symbol','JPN225','account',acct,
    'environment',environment,'instrument',instrument,'from',lo,'to',hi,
    'both_downloads_complete',(SELECT count(*) FROM coverage WHERE complete)=2,
    'bids',coalesce((SELECT ticks FROM sides WHERE side='bid'),'[]'::json),
    'asks',coalesce((SELECT ticks FROM sides WHERE side='ask'),'[]'::json))
FROM instrument;
ROLLBACK;
