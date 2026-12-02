BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL statement_timeout = '4500ms';
SET LOCAL lock_timeout = '300ms';
SET LOCAL TIME ZONE 'UTC';

\if :{?ledger}
\else
\set ledger false
\endif

WITH bounds AS (
    SELECT :'since'::timestamptz AS since, :'until'::timestamptz AS until
), scope AS (
    SELECT account_id FROM accounts WHERE account_id = :'account'::bigint
      AND (account_id,environment) IN ((46130058,'demo'),(43002148,'live'))
), core(symbol) AS (
    VALUES ('SpotCrude'), ('SpotBrent'), ('US500'), ('NAS100'),
           ('XAUUSD'), ('XAGUSD'), ('BTCUSD'), ('ETHUSD'), ('JPN225'), ('USDJPY'), ('AUS200')
), decision_groups AS MATERIALIZED (
    -- Extensions/touches of the same proven arm only affect diagnostic receipt counts.
    -- Preserve the first row and its multiplicity. Unidentifiable legacy rows stay separate.
    SELECT min(d.id) AS id, count(*) AS occurrences
    FROM trading_decisions d JOIN scope USING(account_id) JOIN core USING(symbol), bounds b
    WHERE d.at >= b.since AND d.at < b.until
      AND d.kind IN ('s3_session','s3_preopen','s3_mark_decision','s3_pullback_assessment',
                     's3_pullback_state','s3_trigger_outcome','s3_skip','s3_refused','s3_paused','s3_inactive','opening_range_decision','opening_range_crossing')
    GROUP BY d.symbol, CASE WHEN d.kind='s3_pullback_state'
        AND d.reason IN ('running_impulse_extended','pullback_zone_touched')
        AND d.detail#>>'{state,armed_at}' IS NOT NULL AND d.detail#>>'{session,open}' IS NOT NULL
        THEN jsonb_build_array(d.reason,d.detail->'prereg_hash',d.detail#>'{session,open}',
                               d.detail#>'{state,armed_at}',d.detail#>'{state,long}')
        ELSE to_jsonb(d.id) END
    LIMIT 4097
), decision_rows AS (
    SELECT d.id,d.at,d.symbol,d.kind,left(d.reason,512) AS reason,d.detail,g.occurrences
    FROM decision_groups g JOIN trading_decisions d USING(id)
), decisions AS (
    SELECT id, at, symbol, kind, reason, occurrences, jsonb_strip_nulls(jsonb_build_object(
        'entry_key',detail->'entry_key','production_policy',detail->'production_policy','prereg_hash',detail->'prereg_hash',
        'session',detail->'session','open_at',detail->'open_at','session_date',detail->'session_date',
        'decision_mark',detail->'decision_mark','decided_at',detail->'decided_at','at',detail->'at',
        'open',detail->'open','macro_context',detail->'macro_context','band',detail->'band',
        'bid',detail->'bid','ask',detail->'ask','reason_code',detail->'reason_code',
        'skip_code',detail->'skip_code',
        'side',coalesce(detail->'side',detail#>'{setup,side}'),
        'session_open',coalesce(detail->'session_open',detail#>'{setup,session,open}'),
        'has_setup',CASE WHEN kind='opening_range_crossing' THEN detail->'has_setup'
                         WHEN kind='opening_range_decision' THEN to_jsonb(detail ? 'setup') END,
        'trigger_at',detail->'trigger_at',
        'had_arm',jsonb_typeof(detail->'armed')='object' OR jsonb_typeof(detail->'entry')='object',
        'state',CASE WHEN jsonb_typeof(detail->'state')='object' THEN jsonb_build_object(
            'armed_at',detail#>'{state,armed_at}','long',detail#>'{state,long}',
            'session',detail#>'{state,session}','macro_context',detail#>'{state,macro_context}') END,
        'detail',jsonb_build_object(
            'armed',CASE WHEN jsonb_typeof(detail#>'{detail,armed}')='object' THEN jsonb_build_object('armed_at',detail#>'{detail,armed,armed_at}',
                'long',detail#>'{detail,armed,long}','session',detail#>'{detail,armed,session}') END,
            'band',detail#>'{detail,band}','impulse_quote',detail#>'{detail,impulse_quote}',
            'macro_context',detail#>'{detail,macro_context}','peer_move',detail#>'{detail,peer_move}'),
        'consumed_decision_id',detail->'consumed_decision_id',
        'outcome',jsonb_build_object('status',detail#>'{outcome,status}',
            'reason',detail#>'{outcome,reason}','execution_resolution',detail#>'{outcome,execution_resolution}',
            'entry_key',detail#>'{outcome,entry_key}'))) AS detail
    FROM decision_rows
), opens AS MATERIALIZED (
    SELECT o.account_id,o.entry_key,o.symbol,
           CASE WHEN o.side=i.side AND o.symbol_id=i.symbol_id THEN o.side END AS side,
           o.detail->>'production_policy' AS policy,o.decided_at,i.created_at,i.client_msg_id,
           COALESCE(o.detail#>>'{setup,session,open}',o.detail#>>'{session,open}') AS session_open,
           o.detail#>'{cost,total}' AS estimated_cost, o.detail#>'{setup,entry}' AS trigger_price_e5, o.detail#>>'{armed,armed_at}' AS armed_at
    FROM trading_intents i JOIN scope USING(account_id)
    JOIN strategy3_orders o ON o.account_id=i.account_id AND o.entry_key=i.entry_key
    JOIN core ON core.symbol=o.symbol
    CROSS JOIN bounds b
    WHERE o.kind='open' AND i.kind='open' AND o.label='jiaoyi-s3' AND i.entry_key LIKE 's3:%'
      AND o.decided_at < b.until AND i.created_at < b.until
      AND (o.decided_at >= b.since OR EXISTS (
          SELECT 1 FROM trading_events e WHERE e.account_id=i.account_id AND e.entry_key=i.entry_key
          AND e.received_at >= b.since AND e.received_at < b.until))
    ORDER BY o.decided_at,o.entry_key LIMIT 513
), order_rows AS (
    SELECT o.entry_key,o.symbol,o.side,o.policy,o.decided_at,o.session_open,o.armed_at,o.estimated_cost,o.trigger_price_e5,o.created_at AS intent_at,
           -- The oddly named validation receipt is persisted only AFTER a successful guarded socket write.
           -- Broker acknowledgement alone bounds a submission between intent and reply. If that interval
           -- crosses the report start we cannot assign the actual send to either day.
           LEAST(e.writer_at, CASE WHEN o.created_at >= b.since OR e.reply_at < b.since
                                     THEN e.reply_at END) AS first_sent_at,
           e.first_fill_at,e.first_ack_at,e.first_rejection_at,e.fill_status,e.position_ids,
           (SELECT f.detail->'execution_timing' FROM strategy3_fills f
            WHERE f.account_id=o.account_id AND f.entry_key=o.entry_key AND f.kind='open'
              AND f.detail ? 'execution_timing' ORDER BY f.id LIMIT 1) AS timing
    FROM opens o CROSS JOIN bounds b
    CROSS JOIN LATERAL (
        SELECT min(received_at) FILTER (WHERE linked AND kind='ENTRY_VALIDATED_BEFORE_SEND') AS writer_at,
               min(received_at) FILTER (WHERE linked AND kind IN ('ORDER_ACCEPTED','ORDER_FILLED',
                   'ORDER_PARTIAL_FILL','ORDER_REJECTED','ORDER_ERROR','ERROR_RES','ORDER_CANCELLED','ORDER_EXPIRED')) AS reply_at,
               min(received_at) FILTER (WHERE linked AND kind='ORDER_ACCEPTED') AS first_ack_at,
               min(received_at) FILTER (WHERE linked AND kind IN ('ORDER_REJECTED','ORDER_ERROR','ERROR_RES')) AS first_rejection_at,
               min(received_at) FILTER (WHERE filled) AS first_fill_at,
               CASE WHEN bool_or(filled AND kind IN ('ORDER_FILLED','RECONCILED_FILL')) THEN 'filled'
                    WHEN bool_or(filled) THEN 'partly_filled'
                    WHEN bool_or(linked AND kind IN ('ORDER_REJECTED','ORDER_ERROR','ERROR_RES')) THEN 'broker_rejected'
                    WHEN bool_or(linked AND kind='REFUSED_BEFORE_SEND') THEN 'refused_before_send'
                    ELSE 'unresolved' END AS fill_status,
               COALESCE(array_agg(DISTINCT position_id ORDER BY position_id) FILTER (WHERE filled),
                        ARRAY[]::bigint[]) AS position_ids
        FROM (
            SELECT e.received_at,e.kind,e.position_id,e.client_msg_id=o.client_msg_id AS linked,
                   (e.volume>0 AND e.position_id>0 AND (e.kind IN ('RECONCILED_FILL','RECONCILED_PARTIAL_FILL')
                    OR (e.client_msg_id=o.client_msg_id AND e.kind IN ('ORDER_FILLED','ORDER_PARTIAL_FILL')))) AS filled
            FROM trading_events e WHERE e.account_id=o.account_id AND e.entry_key=o.entry_key
                AND e.received_at >= o.created_at AND e.received_at < b.until
        ) receipts
    ) e
), s1_receipts AS MATERIALIZED (
    SELECT f.entry_key,f.symbol,f.side,f.position_id,f.outcome,f.sent_at,f.answered_at
    FROM strategy1_fills f JOIN scope USING(account_id), bounds b
    WHERE :'ledger'::boolean AND f.label='jiaoyi-s1' AND f.kind='open'
      AND coalesce(f.answered_at,f.sent_at)>=b.since AND coalesce(f.answered_at,f.sent_at)<b.until
    ORDER BY f.id LIMIT 513
), s1_decisions AS MATERIALIZED (
    SELECT d.id,d.at,d.symbol,d.kind,d.reason,d.detail->>'entry_key' AS entry_key
    FROM trading_decisions d JOIN scope USING(account_id), bounds b
    WHERE :'ledger'::boolean AND d.kind IN ('signal_held','sent','refused','skip')
      AND d.at>=b.since AND d.at<b.until AND d.symbol IS NOT NULL
    ORDER BY d.at,d.id LIMIT 4097
), closes AS MATERIALIZED (
    SELECT d.account_id,d.position_id,d.order_id,d.deal_id,d.executed_at,d.deal_status,d.money_digits,d.close_money_digits,
           d.close_gross_profit,d.close_swap,d.close_commission,d.close_pnl_conversion_fee
    FROM deals d JOIN scope USING(account_id),bounds b
    WHERE d.is_closing AND d.filled_volume>0 AND d.executed_at>=b.since AND d.executed_at<b.until
    LIMIT 2049
), positions AS MATERIALIZED (
    SELECT DISTINCT account_id,position_id FROM closes
), attribution AS (
    -- Match every opening increment on the broker position to the same owned order.
    -- A manual increment, missing history or multiple owners leaves the cash unassigned.
    SELECT p.account_id,p.position_id,min(o.entry_key) AS entry_key,min(o.symbol) AS symbol,min(o.side) AS side,min(o.policy) AS policy
    FROM positions p JOIN deals d USING(account_id,position_id)
    LEFT JOIN LATERAL (
        SELECT DISTINCT i.entry_key,s.symbol,s.side,s.detail->>'production_policy' AS policy FROM trading_events e
        JOIN trading_intents i USING(account_id,entry_key) JOIN strategy3_orders s USING(account_id,entry_key)
        WHERE e.account_id=d.account_id AND e.position_id=d.position_id
            AND e.kind IN ('ORDER_FILLED','ORDER_PARTIAL_FILL','RECONCILED_FILL','RECONCILED_PARTIAL_FILL')
            AND e.volume>0 AND (e.deal_id=d.deal_id OR e.order_id=d.order_id)
            AND (e.client_msg_id=i.client_msg_id OR e.kind IN ('RECONCILED_FILL','RECONCILED_PARTIAL_FILL'))
            AND i.kind='open' AND s.kind='open' AND s.label='jiaoyi-s3' AND i.entry_key LIKE 's3:%'
            AND s.symbol_id=d.broker_symbol_id AND i.symbol_id=s.symbol_id
            AND i.side=s.side AND s.side=lower(d.trade_side)
        UNION ALL
        SELECT DISTINCT i.entry_key,f.symbol,f.side,'s1' FROM trading_events e
        JOIN trading_intents i USING(account_id,entry_key) JOIN strategy1_fills f USING(account_id,entry_key)
        WHERE :'ledger'::boolean AND e.account_id=d.account_id AND e.position_id=d.position_id
          AND e.volume>0 AND (e.order_id=d.order_id OR e.deal_id=d.deal_id)
          AND e.kind IN ('ORDER_FILLED','ORDER_PARTIAL_FILL','RECONCILED_FILL','RECONCILED_PARTIAL_FILL')
          AND (e.client_msg_id=i.client_msg_id OR e.kind IN ('RECONCILED_FILL','RECONCILED_PARTIAL_FILL'))
          AND i.kind='open' AND i.entry_key LIKE 's1:%' AND i.symbol_id=d.broker_symbol_id
          AND f.kind='open' AND f.label='jiaoyi-s1' AND f.position_id=d.position_id
          AND f.side=i.side AND f.side=lower(d.trade_side)
    ) o ON true
    WHERE NOT d.is_closing AND d.filled_volume>0 AND d.executed_at<(SELECT until FROM bounds)
    GROUP BY p.account_id,p.position_id
    HAVING bool_and(o.entry_key IS NOT NULL AND d.deal_status IN ('FILLED','PARTIALLY_FILLED'))
       AND count(DISTINCT o.entry_key)=1
       AND sum(d.filled_volume)>=(SELECT sum(c.filled_volume) FROM deals c
           WHERE c.account_id=p.account_id AND c.position_id=p.position_id AND c.is_closing
             AND c.executed_at<(SELECT until FROM bounds))
), cash AS (
    SELECT c.deal_id,c.order_id,c.position_id,c.executed_at,
           coalesce(s3.detail->>'reason',s1.detail->>'reason') AS exit_reason,
           s1.symbol AS s1_exit_symbol,
           a.entry_key,a.symbol,a.side,a.policy,c.deal_status,c.money_digits,c.close_money_digits,
           c.close_gross_profit,c.close_swap,c.close_commission,c.close_pnl_conversion_fee
    FROM closes c LEFT JOIN attribution a USING(account_id,position_id)
    LEFT JOIN LATERAL (SELECT f.detail FROM strategy3_fills f
        WHERE f.account_id=c.account_id AND f.kind='broker_exit'
        AND f.entry_key='s3-broker:'||c.account_id||':'||c.position_id||':'||c.deal_id
        ORDER BY f.id DESC LIMIT 1) s3 ON true
    LEFT JOIN strategy1_fills s1 ON s1.account_id=c.account_id AND s1.kind='broker_exit'
        AND s1.entry_key='s1-broker:'||c.account_id||':'||c.position_id||':'||c.deal_id
)
SELECT jsonb_build_object(
    'transaction_read_only',current_setting('transaction_read_only'),
    'readiness',(SELECT d.detail FROM trading_decisions d JOIN scope USING(account_id),bounds b
        WHERE d.kind='opening_range_readiness' AND d.at>=b.since AND d.at<b.until ORDER BY d.at DESC,d.id DESC LIMIT 1),
    'session_samples',(SELECT jsonb_agg(x.detail) FROM (
        SELECT DISTINCT ON (j.key,j.value->>'session_open') jsonb_build_object(
            'sampled_at',d.detail->'sampled_at','symbols',jsonb_build_object(j.key,j.value)) AS detail
        FROM trading_decisions d JOIN scope USING(account_id)
        CROSS JOIN LATERAL jsonb_each(d.detail->'symbols') j,bounds b
        WHERE d.kind='opening_range_readiness' AND d.at>=b.since AND d.at<b.until
          AND j.value->>'session_open' IS NOT NULL
        ORDER BY j.key,j.value->>'session_open',d.at DESC,d.id DESC) x),
    'verified_account',(SELECT account_id FROM scope),
    's1_receipts',(SELECT jsonb_agg(to_jsonb(f)) FROM s1_receipts f),
    's1_decisions',(SELECT jsonb_agg(to_jsonb(d)) FROM s1_decisions d),
    's1_complete',(SELECT count(*)<=512 FROM s1_receipts) AND (SELECT count(*)<=4096 FROM s1_decisions),
    'closes_complete',(SELECT count(*)<=2048 FROM closes),
    'history_complete',COALESCE((SELECT range_agg(tstzrange(f.window_from,f.window_to,'[)'))
        @> tstzrange(b.since,b.until,'[)') FROM deal_fetches f JOIN scope USING(account_id),bounds b
        WHERE f.status='ok' AND f.complete AND f.error IS NULL AND f.window_from<f.window_to
          AND f.window_to<=f.fetched_at AND f.window_from<b.until AND f.window_to>b.since
        GROUP BY b.since,b.until),false),
    'closes',COALESCE((SELECT jsonb_agg(to_jsonb(c)) FROM cash c),'[]'::jsonb),
    'decisions_complete',(SELECT count(*)<=4096 FROM decision_rows),
    'orders_complete',(SELECT count(*)<=512 FROM opens),
    'decisions',COALESCE((SELECT jsonb_agg(to_jsonb(d) ORDER BY at,id) FROM decisions d),'[]'::jsonb),
    'orders',COALESCE((SELECT jsonb_agg(to_jsonb(o) ORDER BY decided_at,entry_key) FROM order_rows o),'[]'::jsonb));
ROLLBACK;
