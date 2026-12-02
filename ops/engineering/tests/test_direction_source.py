"""Daily cohort boundaries, positive broker proof, and private SQL configuration."""
import datetime as dt
import json
import os
import re
import subprocess
import sys
from pathlib import Path
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from monitoring import direction_source as source


START = dt.datetime(2026, 11, 24, 16, tzinfo=dt.timezone.utc)
END = START + dt.timedelta(days=1)
CONFIG = {'LIVE_MONITOR_DATABASE_URL': 'postgresql://reader:secret@localhost/test'}


class SourceTests(unittest.TestCase):
    def test_invalid_window_and_configuration_require_no_query(self):
        with patch.object(source.subprocess, 'run') as run:
            self.assertEqual(source.collect_direction_evidence({}, START, END)['reason'],
                             'live_monitor_database_url_missing')
            for a, b in ((END, START), (START.replace(tzinfo=None), END), (START, END + dt.timedelta(seconds=1))):
                self.assertEqual(source.collect_direction_evidence(CONFIG, a, b)['reason'],
                                 'invalid_direction_window')
            run.assert_not_called()

    def test_reader_rejects_unverified_data_or_overflow_and_redacts_errors(self):
        with patch.object(source.subprocess, 'run') as run:
            data = {'transaction_read_only': 'on', 'verified_account': source.ACCOUNT_ID,
                    'decisions_complete': True, 'orders_complete': True, 'decisions': [], 'orders': []}
            for change, status in [({}, 'ok'), ({'verified_account': 43002148}, 'unavailable'),
                                   ({'decisions_complete': False}, 'unavailable'),
                                   ({'orders_complete': False}, 'unavailable'),
                                   ({'transaction_read_only': 'off'}, 'unavailable')]:
                run.return_value = subprocess.CompletedProcess([], 0, json.dumps(data | change), '')
                result = source.collect_direction_evidence(CONFIG, START, END)
                self.assertEqual(result['status'], status)
            self.assertNotIn('secret', repr(run.call_args.args))
            self.assertIn('default_transaction_read_only=on', run.call_args.kwargs['env']['PGOPTIONS'])
            run.return_value = subprocess.CompletedProcess([], 1, '', 'password=secret')
            self.assertNotIn('secret', repr(source.collect_direction_evidence(CONFIG, START, END)))

    def test_local_sql_keeps_directions_and_first_receipts_in_their_own_window(self):
        container = os.environ.get('DIRECTION_REPORT_TEST_POSTGRES')
        if not container:
            self.skipTest('set DIRECTION_REPORT_TEST_POSTGRES to a local development fixture container')
        self.assertTrue(container in ('jiaoyi-direction-test-postgres', 'jiaoyi-dev-postgres')
                        or re.fullmatch(r'[0-9a-f]{12,64}', container), 'expected a test container name or ID')
        sql = """
CREATE TEMP TABLE strategy1_fills(id bigint,account_id bigint,entry_key text,kind text,detail jsonb,symbol text,side text,position_id bigint,outcome text,sent_at timestamptz,answered_at timestamptz,label text);
CREATE TEMP TABLE strategy3_fills(id bigint,account_id bigint,entry_key text,kind text,detail jsonb);
CREATE TEMP TABLE deal_fetches(account_id bigint,window_from timestamptz,window_to timestamptz,fetched_at timestamptz,status text,complete boolean,error text);
CREATE TEMP TABLE deals(account_id bigint,position_id bigint,deal_id bigint,order_id bigint,broker_symbol_id bigint,
 trade_side text,filled_volume bigint,deal_status text,is_closing boolean,executed_at timestamptz,
 money_digits integer,close_money_digits integer,close_gross_profit bigint,close_swap bigint,
 close_commission bigint,close_pnl_conversion_fee bigint);
CREATE TEMP TABLE accounts(account_id bigint,environment text);
CREATE TEMP TABLE trading_decisions(id bigint,account_id bigint,at timestamptz,symbol text,
  kind text,reason text,detail jsonb);
CREATE TEMP TABLE strategy3_orders(account_id bigint,entry_key text,kind text,label text,
  symbol text,symbol_id bigint,side text,decided_at timestamptz,detail jsonb);
CREATE TEMP TABLE trading_intents(account_id bigint,entry_key text,kind text,symbol_id bigint,
  side text,client_msg_id text,created_at timestamptz);
CREATE TEMP TABLE trading_events(account_id bigint,entry_key text,client_msg_id text,kind text,
  volume bigint,position_id bigint,received_at timestamptz,deal_id bigint,order_id bigint);
INSERT INTO accounts VALUES (46130058,'demo'),(43002148,'live');
INSERT INTO trading_decisions VALUES
 (1,46130058,:'since','BTCUSD','s3_pullback_assessment','peer_coherence [window]',
  '{"detail":{"band":{"upper":100,"lower":95},"impulse_quote":{"bid":101,"ask":102}}}'),
 (2,43002148,:'since','BTCUSD','s3_pullback_state','armed_pullback','{}'),
 (3,46130058,:'until','BTCUSD','s3_pullback_state','armed_pullback','{}'),
 (4,46130058,:'since','BTCUSD','sent','s1','{}');
INSERT INTO strategy3_orders
SELECT 46130058,'s3:'||key,'open','jiaoyi-s3','BTCUSD',1,side,:'since'::timestamptz+delta,'{}'::jsonb
FROM (VALUES ('late','buy',interval '-2 minutes'),('previous','sell',interval '-2 minutes'),
  ('refused','buy',interval '3 minutes'),('unresolved','sell',interval '4 minutes'),
  ('unknown_day','sell',interval '-2 minutes')) cases(key,side,delta);
INSERT INTO trading_intents SELECT account_id,entry_key,kind,symbol_id,side,entry_key,decided_at FROM strategy3_orders;
INSERT INTO trading_events
SELECT 46130058,'s3:'||key,'s3:'||key,kind,qty,pid,:'since'::timestamptz+delta
FROM (VALUES
 ('late','ENTRY_VALIDATED_BEFORE_SEND',NULL,NULL,interval '-1 minute'),
 ('late','ORDER_PARTIAL_FILL',10,20,interval '2 minutes'),
 ('late','ORDER_FILLED',15,20,interval '3 minutes'),
 ('previous','ORDER_PARTIAL_FILL',5,21,interval '-1 minute'),
 ('previous','ORDER_FILLED',5,21,interval '5 minutes'),
 ('refused','REFUSED_BEFORE_SEND',NULL,NULL,interval '4 minutes'),
 ('unresolved','ORDER_FILLED',1,22,interval '1 day'),
 ('unknown_day','ORDER_ACCEPTED',NULL,NULL,interval '30 seconds')) cases(key,kind,qty,pid,delta);
"""
        def query(fixture, account=source.ACCOUNT_ID, ledger=False):
            result = subprocess.run(
                ['docker','exec','-i',container,'sh','-c',
                 'exec psql -X -q -A -t -U "${POSTGRES_USER:-postgres}" -d "${POSTGRES_DB:-postgres}" "$@"','sh',
                 '--set=ON_ERROR_STOP=1','--set',f'ledger={str(ledger).lower()}','--set',f'account={account}','--set',f'since={START.isoformat()}','--set',f'until={END.isoformat()}'],
                input=fixture + source.SQL_PATH.read_text(), text=True, capture_output=True, timeout=20)
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)
        data = query(sql)
        self.assertEqual(data['transaction_read_only'], 'on')
        self.assertEqual(data['verified_account'], source.ACCOUNT_ID)
        live = query(sql, 43002148)
        self.assertEqual([d['id'] for d in live['decisions']], [2])
        self.assertEqual(live['orders'], [])
        self.assertEqual([d['id'] for d in data['decisions']], [1])
        self.assertEqual(data['decisions'][0]['detail']['detail']['impulse_quote']['ask'], 102)
        orders = {r['entry_key']: r for r in data['orders']}
        late = orders['s3:late']
        self.assertEqual(dt.datetime.fromisoformat(late['first_sent_at']), START - dt.timedelta(minutes=1))
        self.assertEqual(dt.datetime.fromisoformat(late['first_fill_at']), START + dt.timedelta(minutes=2))
        self.assertEqual(late['position_ids'], [20])
        self.assertEqual(late['fill_status'], 'filled')
        self.assertLess(dt.datetime.fromisoformat(orders['s3:previous']['first_fill_at']), START)
        self.assertEqual(orders['s3:refused']['fill_status'], 'refused_before_send')
        self.assertIsNone(orders['s3:refused']['first_sent_at'])
        self.assertIsNone(orders['s3:unknown_day']['first_sent_at'])
        self.assertIsNone(orders['s3:unresolved']['first_fill_at'])
        with_closes = sql + """
INSERT INTO deal_fetches VALUES (46130058,:'since',:'until',:'until','ok',true,NULL);
UPDATE trading_events SET deal_id=700,order_id=222 WHERE position_id=20 AND kind='ORDER_PARTIAL_FILL';
INSERT INTO deals VALUES
 (46130058,20,700,222,1,'BUY',10,'FILLED',false,:'since',2,NULL,NULL,NULL,NULL,NULL),
 (46130058,20,701,223,1,'SELL',5,'FILLED',true,:'since',2,2,1010,-10,-40,-10),
 (43002148,20,801,224,1,'SELL',5,'FILLED',true,:'since',2,2,800,0,0,0);
"""
        cash = query(with_closes)
        self.assertTrue(cash['history_complete'])
        self.assertEqual([r['entry_key'] for r in cash['closes']], ['s3:late'])
        self.assertEqual(cash['closes'][0]['close_gross_profit'], 1010)
        private = query(with_closes + """
INSERT INTO strategy3_fills VALUES
 (1,46130058,'s3-broker:46130058:20:701','broker_exit','{"reason":"stop_loss"}'),
 (2,46130058,'s3-broker:46130058:20:701','broker_exit','{"reason":"stop_loss"}');
""", ledger=True)
        self.assertEqual([(c['deal_id'],c['exit_reason']) for c in private['closes']], [(701,'stop_loss')])
        self.assertEqual([d['id'] for d in private['s1_decisions']], [4])
        mixed = query(with_closes + """
INSERT INTO deals VALUES (46130058,20,705,899,1,'BUY',5,'FILLED',false,:'since',2,NULL,NULL,NULL,NULL,NULL);
""")
        self.assertIsNone(mixed['closes'][0]['entry_key'])
        repeated = query(sql + """
INSERT INTO trading_decisions SELECT n+10,46130058,:'since','BTCUSD','s3_pullback_state',
 'running_impulse_extended','{"session":{"open":"window"},"state":{"armed_at":"arm","long":true}}'::jsonb
FROM generate_series(1,4096) n;
""")
        self.assertTrue(repeated['decisions_complete'])
        self.assertEqual([d['occurrences'] for d in repeated['decisions']], [1, 4096])
        overflow = query(sql + """
INSERT INTO trading_decisions SELECT n+10,46130058,:'since','BTCUSD','s3_skip','test','{}'::jsonb
FROM generate_series(1,4096) n;
""")
        self.assertFalse(overflow['decisions_complete'])
