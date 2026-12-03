import unittest
from paired_cash_orb import compare, stressed_quotes


class ReplayTests(unittest.TestCase):
    def test_refused_cross_can_have_profitable_retest(self):
        tape = [(t, 900, 1000, t) for t in range(0, 300000, 1000)]
        tape += [(300000, 1001, 1100, 300000)]
        for t in range(301000, 427000, 500):
            bid = 999 if t == 362000 else 1002 if t < 423000 else 1100
            tape.append((t, bid, bid + 1, t))
        result = compare(tape, 0, 8000000, 5, 0, 0, 250)
        self.assertEqual(result["first_cross"]["status"], "cost_refused")
        self.assertEqual(result["retest"]["status"], "closed")
        self.assertGreaterEqual(result["retest"]["entry_ms"], 420250)
        self.assertGreater(result["retest"]["net_r"], 0)

    def test_retest_uses_confirmation_quote_for_bound_and_expiry(self):
        tape = [(t, 900, 1000, t) for t in range(0, 300000, 1000)]
        for t in range(300000, 420000, 1000):
            bid = 999 if t == 365000 else 1010
            tape.append((t, bid, bid + 1, t))
        # Prior ask 1011 at 419000; the close is knowable at 420500 (ask 1006).
        tape.append((420500, 1005, 1006, 420500))
        for bid, status in [(1005, "closed"), (1007, "execution_refused")]:
            with self.subTest(bid=bid):
                path = tape + [(421250, bid, bid + 1, 421250), (421500, 1100, 1101, 421500)]
                result = compare(path, 0, 8000000, 5, 0, 0, 750)["retest"]
                self.assertEqual(result["status"], status)
                if status == "closed":
                    self.assertEqual(result["entry_ms"], 421250)

    def test_missing_and_incomplete_are_counted(self):
        for tape, status in [
            ([], "missing_feed"),
            ([(20000, 90, 100, 20000)], "incomplete_opening_range"),
        ]:
            results = compare(tape, 0, 8000000, 5, 0, 0, 0)
            self.assertEqual([r["status"] for r in results.values()], [status, status])

    def test_stress_respects_tick(self):
        rows = [
            dict(ts_ms=1, side=side, price_e5=value)
            for side, value in [("bid", 100), ("ask", 110)]
        ]
        self.assertEqual(list(stressed_quotes(rows, 1.5, 10)), [(1, 100, 120, 1)])
