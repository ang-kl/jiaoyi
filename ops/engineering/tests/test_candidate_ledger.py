import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from monitoring.candidate_ledger import candidate_ledger, reconcile_statement


class PrivateReview(unittest.TestCase):
    def test_keyed_and_unkeyed_evidence_stay_separate(self):
        account = 46130058
        key = 's3:orb1:example'
        evidence = dict(account_id=account, status='ok', window_start='start', window_end='end',
                        orders=[dict(entry_key=key, symbol='BTCUSD')], s1_receipts=[], s1_decisions=[],
                        decisions=[dict(kind='opening_range_decision', symbol='BTCUSD',
                                        detail={'entry_key': key})],
                        closes=[dict(entry_key=key, symbol='BTCUSD', deal_id=12, order_id=34),
                                dict(deal_id=13, order_id=35)])
        ledger = candidate_ledger(evidence, account)
        self.assertEqual(len(ledger['rows']), 2)
        self.assertEqual(len(ledger['rows'][0]['decisions']), 1)
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'Demo (46130058) statement.csv'
            path.write_text('Deals\nDeal ID,Order ID,Symbol,Opening direction,Opening time (UTC+8),'
                            'Closing time (UTC+8),Closing quantity,Net USD\n'
                            'DID12,34,BTCUSD,Buy,t1,t2,1,-3\nDID13,35,BTCUSD,Buy,t1,t2,1,-4\n\n')
            first, second = reconcile_statement(path, ledger, account)
            self.assertEqual(first['strategy'], 'opening_range')
            self.assertIsNone(second['strategy'])
            with self.assertRaises(ValueError):
                reconcile_statement(path, ledger, 43002148)
