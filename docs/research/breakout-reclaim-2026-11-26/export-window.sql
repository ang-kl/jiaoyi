-- Run once per account from a host with an existing read-only database connection.
-- With libpq connection settings already supplied (for example via PGSERVICE):
-- psql -X --quiet --set=account_id="$research_account_id" --file=export-window.sql > "ticks-$research_account_id.csv"
-- The output is raw spot updates. A null side means the broker omitted that side.
-- Prices are fixed-point integers in units of 0.00001. Reconstruct quotes separately
-- for each symbol ID and recorder session. Multiple IDs for one name need review.

\set ON_ERROR_STOP on
BEGIN TRANSACTION READ ONLY;
SET LOCAL TIME ZONE 'UTC';
SET LOCAL datestyle = 'ISO, YMD';

COPY (
    SELECT t.account_id,
           upper(s.name) AS symbol,
           t.broker_symbol_id,
           t.received_at,
           t.session_id,
           t.seq,
           t.bid_e5,
           t.ask_e5
      FROM ticks AS t
      JOIN symbols AS s USING (account_id, broker_symbol_id)
     WHERE t.account_id = :'account_id'::bigint
       AND upper(s.name) IN ('XAUUSD', 'BTCUSD', 'JPN225', 'USDJPY')
       AND t.received_at >= TIMESTAMPTZ '2026-11-25 14:44:00+00'
       AND t.received_at <  TIMESTAMPTZ '2026-11-25 17:06:00+00'
     ORDER BY t.broker_symbol_id, t.received_at, t.session_id, t.seq
) TO STDOUT WITH (FORMAT csv, HEADER true);

COMMIT;
