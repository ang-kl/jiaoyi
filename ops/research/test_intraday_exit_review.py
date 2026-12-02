from datetime import datetime, timezone
import unittest

from intraday_exit_review import orb_retest, s1_exit


def iso(ms):
    return datetime.fromtimestamp(ms/1000, timezone.utc).isoformat()


class Review(unittest.TestCase):
    def test_later_bar_and_delayed_first_executable_quote(self):
        case = dict(trigger_at=iso(1000), open=iso(0), digits=5,
                    setup=dict(side='buy', high=1000, low=800, session=dict(close=iso(7200000))))
        tape = [(t, 999 if t == 60000 else 1002, 1003, t) for t in range(2000,120001,1000)]
        tape.extend([(120250,1002,1003,120250),(121000,1100,1101,121000)])
        report = orb_retest(case,tape,0,0,250)
        self.assertEqual(report['entry_ms'],120250)
        self.assertEqual(report['status'],'closed')
        self.assertEqual(orb_retest(case,tape[:-3],0,0,250)['status'],'unknown_end_of_data')

    def test_s1_invalidation_requires_full_completed_bar(self):
        case = dict(trigger_at=iso(1000),setup=dict(side='buy',entry=101,edge=100,stop=90,
                    baseline_exit_at=iso(900000),baseline_net_e5=10,session=dict(close=iso(1200000))))
        tape = [(t,99,100,t) for t in range(2000,602000,1000)]
        result = s1_exit(case,tape,1,0,250)
        self.assertEqual((result['exit_ms'],result['net_e5']),(601000,-3))
        case['setup']['baseline_exit_at'] = iso(300000)
        self.assertEqual(s1_exit(case,tape,1,0,250)['status'],'baseline_exit')
