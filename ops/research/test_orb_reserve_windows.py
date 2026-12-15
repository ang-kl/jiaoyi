import datetime
import unittest
from orb_reserve_windows import compare


class ReserveWindows(unittest.TestCase):
    def test_sparse_weekends_late_receipts_and_duplicates(self):
        start = datetime.date(2026, 12, 16)
        cutoff = (start - datetime.date(1970, 1, 1)).days * 86400
        rows = [dict(account=1, symbol="BTCUSD", session="crypto_weekend",
                     entry_key=str(n), decision=cutoff-86400*n, sent=cutoff-86400*n+1,
                     known=cutoff-86400*n+2, bps=2, terminal_vwap=True)
                for n in range(1, 181) if (start - datetime.timedelta(days=n)).weekday() >= 5]
        rows += [rows[0], dict(rows[0], known=cutoff, bps=100)]
        short, long = compare(rows, cutoff)
        self.assertEqual((short["days"], short["measured_bps"]), (26, None))
        self.assertEqual((long["priced_fills"], long["measured_bps"]), (52, 2))
