BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL statement_timeout = '4500ms';
SET LOCAL lock_timeout = '300ms';
SET LOCAL TIME ZONE 'UTC';

WITH bounds AS (
    SELECT :'since'::timestamptz AS since, :'until'::timestamptz AS until
), demo AS (
    SELECT account_id FROM accounts WHERE account_id = 46130058 AND environment = 'demo'
), core(symbol) AS (
    VALUES ('SpotCrude'), ('SpotBrent'), ('US500'), ('NAS100'),
           ('XAUUSD'), ('XAGUSD'), ('BTCUSD'), ('ETHUSD')
), decision_groups AS MATERIALIZED (
    -- Extensions/touches of the same proven arm only affect diagnostic receipt counts.
    -- Preserve the first row and its multiplicity. Unidentifiable legacy rows stay separate.
    SELECT min(d.id) AS id, count(*) AS occurrences
    FROM trading_decisions d JOIN demo USING(account_id) JOIN core USING(symbol), bounds b
    WHERE d.at >= b.since AND d.at < b.until
      AND d.kind IN ('s3_session','s3_preopen','s3_mark_decision','s3_pullback_assessment',
                     's3_pullback_state','s3_trigger_outcome','s3_skip','s3_refused','s3_paused','s3_inactive')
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
        'production_policy',detail->'production_policy','prereg_hash',detail->'prereg_hash',
        'session',detail->'session','open_at',detail->'open_at','session_date',detail->'session_date',
        'decision_mark',detail->'decision_mark','decided_at',detail->'decided_at','at',detail->'at',
        'open',detail->'open','macro_context',detail->'macro_context','band',detail->'band',
        'bid',detail->'bid','ask',detail->'ask','reason_code',detail->'reason_code',
        'skip_code',detail->'skip_code',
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
           o.decided_at,i.created_at,i.client_msg_id,
           o.detail#>>'{session,open}' AS session_open, o.detail#>>'{armed,armed_at}' AS armed_at
    FROM trading_intents i JOIN demo USING(account_id)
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
    SELECT o.entry_key,o.symbol,o.side,o.decided_at,o.session_open,o.armed_at,o.created_at AS intent_at,
           -- The oddly named validation receipt is persisted only AFTER a successful guarded socket write.
           -- Broker acknowledgement alone bounds a submission between intent and reply. If that interval
           -- crosses the report start we cannot assign the actual send to either day.
           LEAST(e.writer_at, CASE WHEN o.created_at >= b.since OR e.reply_at < b.since
                                     THEN e.reply_at END) AS first_sent_at,
           e.first_fill_at,e.fill_status,e.position_ids
    FROM opens o CROSS JOIN bounds b
    CROSS JOIN LATERAL (
        SELECT min(received_at) FILTER (WHERE linked AND kind='ENTRY_VALIDATED_BEFORE_SEND') AS writer_at,
               min(received_at) FILTER (WHERE linked AND kind IN ('ORDER_ACCEPTED','ORDER_FILLED',
                   'ORDER_PARTIAL_FILL','ORDER_REJECTED','ORDER_ERROR','ERROR_RES','ORDER_CANCELLED','ORDER_EXPIRED')) AS reply_at,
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
)
SELECT jsonb_build_object(
    'transaction_read_only',current_setting('transaction_read_only'),
    'demo_account_verified',EXISTS(SELECT 1 FROM demo),
    'decisions_complete',(SELECT count(*)<=4096 FROM decision_rows),
    'orders_complete',(SELECT count(*)<=512 FROM opens),
    'decisions',COALESCE((SELECT jsonb_agg(to_jsonb(d) ORDER BY at,id) FROM decisions d),'[]'::jsonb),
    'orders',COALESCE((SELECT jsonb_agg(to_jsonb(o) ORDER BY decided_at,entry_key) FROM order_rows o),'[]'::jsonb));
ROLLBACK;
