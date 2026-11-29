import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from monitoring.direction_report import summarize_direction_evidence
from monitoring.direction_source import ACCOUNT_ID


class BreakoutReport(unittest.TestCase):
    def test_breakout_funnel_deduplicates_sessions_and_separates_macro_orders(self):
        start, end = '2026-11-27T00:00Z', '2026-11-28T00:00Z'
        def decision(i, reason, detail):
            return dict(id=i, symbol='XAUUSD', kind='opening_range_decision', at=start, reason=reason,
                        detail={'session_open': start, **detail})
        def order(key, side, timing=None):
            return dict(entry_key=key, symbol='XAUUSD', side=side, first_sent_at=start, first_ack_at=start, first_fill_at=end, timing=timing)
        timing = dict(origin='quote_receipt', prepared=True, offsets_ms={'frame_written': 900,
                      'order_accepted': 930, 'first_positive_fill': 970}, adverse_slippage_bps=-2.5)
        evidence = dict(account_id=ACCOUNT_ID, status='ok', window_start=start, window_end=end,
                        decisions_complete=True, orders_complete=True, decisions=[
                            decision(1,'incomplete_opening_range',{}), decision(2,'sent',dict(side='sell',has_setup=True)),
                            {**decision(6,'observed',dict(side='sell',has_setup=True)), 'kind':'opening_range_crossing'},
                            {**decision(7,'observed',dict(side='buy',has_setup=True,session_open='2026-11-26T22:00Z')), 'kind':'opening_range_crossing'},
                            decision(8,'duplicate_intent',dict(side='sell',has_setup=True,session_open='2026-11-26T23:00Z',
                                                               trigger_at='2026-11-26T23:59Z')),
                            decision(3,'sent',dict(side='sell',has_setup=True)),
                            decision(4,'spread_over_quarter_r',{}), decision(5,'cost_ge_r',dict(has_setup=True,side='buy'))],
                        orders=[order('s3:orb1:x','sell',timing), order('s3:legacy','buy')],
                        closes=[dict(entry_key='s3:orb1:prior',symbol='XAUUSD',side='buy',money_digits=2,
                                     close_gross_profit=1000,close_swap=-10,close_commission=-30,
                                     close_pnl_conversion_fee=1,deal_status='FILLED'), {}], history_complete=False)
        result = summarize_direction_evidence(evidence)
        orb = result['opening_range']['XAUUSD']
        self.assertEqual(orb['sell'], dict(crossed=1, setup=1, refused=1, submitted=1, acknowledged=1, broker_rejected=0, filled=0))
        self.assertEqual(orb['unknown']['refused'], 1)
        self.assertEqual(orb['buy']['refused'], 1)
        self.assertEqual(orb['buy']['crossed'], 2)
        self.assertEqual(orb['before_cross'], {'incomplete_opening_range': 1})
        self.assertEqual(result['symbols']['XAUUSD']['buy']['submitted'], 1)
        self.assertEqual(result['symbols']['XAUUSD']['sell']['submitted'], 0)
        self.assertEqual(orb['timing']['prepared_quote_to_send_ms']['p95'], 900)
        self.assertEqual(orb['timing']['send_to_fill_ms']['median'], 70)
        self.assertEqual(orb['timing']['adverse_slippage_bps']['max'], -2.5)
        self.assertEqual(result['realized']['groups'][0]['observed_net'], 9.59)
        self.assertEqual(result['realized']['unattributed_closing_deals'], 1)
        self.assertFalse(result['realized']['history_covers_day'])
        self.assertIsNone(summarize_direction_evidence(evidence, 43002148)['realized'])

    def test_session_comparison_pairs_by_market_time_and_preserves_missing_accounts(self):
        from reporting import render_session_comparison
        def day(observations, date='2026-11-27'):
            sessions = [dict(open='2026-11-27T08:00Z', side='buy', observations=observations,
                             estimated_round_trip_cost_bps=2.5)] if observations else []
            return dict(date_sgt=date,source_status='ok',report={'opening_range': {'XAUUSD': {'sessions': sessions}}})
        comparison = render_session_comparison(day(['cost_ge_r']), day(['submitted', 'filled']))
        self.assertIn('cost_ge_r', comparison)
        self.assertIn('submitted, filled', comparison)
        self.assertIn('2.50 bp', comparison)
        self.assertIn('No matching record', render_session_comparison(day([]), day(['sent'])))
        self.assertEqual(render_session_comparison(day(['sent']), day(['sent'], '2026-11-26')), '')

    def test_missing_timing_never_becomes_zero_and_partial_costs_stay_unknown(self):
        from monitoring.breakout_report import _timing, realized_report
        metrics = _timing([{'timing': {'origin': 'detection', 'prepared': False,
                                       'offsets_ms': {'frame_written': 12, 'first_positive_fill': 11}}}, {}])
        self.assertEqual(metrics['submissions'], 2)
        self.assertEqual(metrics['preparation'], {'cold': 1, 'unknown': 1})
        self.assertEqual(metrics['quote_to_send_ms'], {'n': 0, 'median': None, 'p95': None, 'max': None})
        self.assertEqual(metrics['send_to_fill_ms']['n'], 0)
        cash = realized_report([dict(entry_key='s3:old',side='sell',symbol='XAGUSD')], True)
        self.assertIsNone(cash['groups'][0]['observed_net'])
        self.assertEqual(cash['groups'][0]['strategy'], 'other_s3')
