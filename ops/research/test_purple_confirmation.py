import unittest

from purple_confirmation import compare


def fixture(bias=1):
    def row(t, close):
        return {"end": t, "low": 98, "high": 102, "close": close,
                "hour_end": t == 3600, "first_quote": {
                    "at": t + 1, "bid": close - (bias < 0), "ask": close + (bias > 0),
                    "intact": True, "fresh": True, "round_trip_cost": 1}}
    bars = [row(900, 100 + bias), row(1800, 100), row(2700, 100), row(3600, 100 + 2 * bias)]
    bars[0].update(targets=[100 + 15 * bias, 100 + 20 * bias], targets_known=900)
    return {"symbol": "PEPPERSTONE:EURUSD", "daily": bias, "h12": bias, "h4": bias,
            "known": 0, "range": [80, 120], "bars": bars, "as_of": 3650, "expiry": 4500}


class ConfirmationTest(unittest.TestCase):
    def test_earlier_close_stands_without_hour_and_later_risk_is_repriced(self):
        for side in (1, -1):
            data = fixture(side)
            both = compare(data)["arms"]
            self.assertEqual(both["B"], {"signal": 900, "decision": "qualifies"})
            self.assertEqual(both["A"], {"signal": 3600, "decision": "below_2R"})
            data["as_of"] = 901
            self.assertEqual(compare(data)["arms"], {"B": both["B"], "A": None})

    def test_missing_or_late_evidence_cannot_approve_or_chase(self):
        data = fixture()
        data["bars"][0]["first_quote"]["fresh"] = False
        data["bars"][1]["low"] = 96
        result = compare(data)
        self.assertEqual(result["arms"]["B"]["decision"], "unverified")
        self.assertEqual(result["status"], "prior_touch")
        self.assertIsNone(result["arms"]["A"])
        data["bars"][0]["targets_known"] = 1800
        self.assertIsNone(compare(data)["frozen"])

    def test_daily_diagnostic_does_not_relax_both_filters(self):
        data = fixture(-1)
        data["daily"] = 0
        self.assertEqual(set(compare(data)["arms"]), {"D"})
        data["daily"] = 1
        self.assertEqual(compare(data)["status"], "unaligned")
        data["symbol"] = "OTHER:EURUSD"
        self.assertEqual(compare(data)["status"], "unverified")
