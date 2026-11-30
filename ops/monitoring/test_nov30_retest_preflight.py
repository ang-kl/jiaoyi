import unittest
from datetime import datetime, timedelta

from nov30_retest_preflight import EXPIRY, market_evidence, proposal as calculate


def proposal(snapshot, now):
    return calculate(snapshot, now, "100001", "99001234")


def fixture():
    # Artificial account values; generate the live snapshot independently.
    common = dict(min_units="1", step_units="1", max_units="1000", units_per_lot="1",
                  stop_slippage_price="0.01", round_trip_fees_usd_at_min="0.20",
                  open_positions=0, working_entries=0, trade_room_usd="20", session_attempt="none")
    return dict(broker="Pepperstone", login="100001", account_id="99001234", is_live=True,
                deposit_currency="USD", equity_usd="1000.99", aggregate_room_usd="10",
                as_of="2026-11-30T23:15:00+08:00", position_limit=2, occupied_and_reserved_slots=0,
                symbols=dict(USDJPY=dict(common, min_units="1000", step_units="1000",
                                         units_per_lot="100000"),
                             BTCUSD=dict(common, min_units="0.01", step_units="0.01",
                                         stop_slippage_price="1", round_trip_fees_usd_at_min="0.10")))


class Sizing(unittest.TestCase):
    def setUp(self):
        self.snap = fixture()
        self.now = datetime.fromisoformat(self.snap["as_of"])

    def test_sizes_round_caps_down_risk_up_and_use_worst_band_edge(self):
        result = proposal(self.snap, self.now)
        self.assertEqual(result["combined_cap_usd"], "5.00")
        fx, btc = (result["tickets"][s] for s in ("USDJPY", "BTCUSD"))
        self.assertEqual((fx["cap_usd"], fx["minimum_planned_loss_usd"]), ("2.50", "1.14"))
        self.assertEqual((btc["cap_usd"], btc["minimum_planned_loss_usd"]), ("2.50", "2.41"))
        self.assertEqual((fx["minimum_lots"], btc["minimum_lots"]), ("0.01", "0.01"))
        self.assertEqual(result["both_minimum_planned_loss_usd"], "3.55")
        self.assertTrue(result["both_fit"])

    def test_aggregate_tighter_than_individual_tickets(self):
        self.snap["aggregate_room_usd"] = "3.00"
        result = proposal(self.snap, self.now)
        self.assertEqual(result["combined_cap_usd"], "3.00")
        self.assertFalse(result["both_fit"])

    def test_smaller_risk_limit_and_duplicates_refuse_minimum(self):
        self.snap["symbols"]["USDJPY"]["trade_room_usd"] = "1.13"
        self.snap["symbols"]["BTCUSD"]["working_entries"] = 1
        result = proposal(self.snap, self.now)
        for ticket in result["tickets"].values():
            self.assertIsNone(ticket["proposed_units"])

    def test_prior_uncertain_order_and_existing_exposure(self):
        self.snap["symbols"]["USDJPY"]["session_attempt"] = "unconfirmed"
        self.snap["symbols"]["BTCUSD"]["open_positions"] = 1
        result = proposal(self.snap, self.now)
        self.assertFalse(result["both_fit"])
        self.assertTrue(all(t["proposed_units"] is None for t in result["tickets"].values()))

    def test_position_limit_and_reserved_slots(self):
        self.snap["position_limit"] = 10
        self.snap["occupied_and_reserved_slots"] = 1
        self.assertFalse(proposal(self.snap, self.now)["both_fit"])
        self.snap["position_limit"] = 1
        self.assertEqual(proposal(self.snap, self.now)["free_slots"], 0)

    def test_identity_missing_cost_or_stale_snapshot(self):
        for key, value in (("broker", "other"), ("is_live", False), ("login", "2"),
                           ("account_id", "2148"), ("deposit_currency", "JPY"),
                           ("equity_usd", "NaN"), ("occupied_and_reserved_slots", True)):
            with self.subTest(key=key), self.assertRaises(ValueError):
                proposal(dict(self.snap, **{key: value}), self.now)
        with self.assertRaises(ValueError):
            proposal(self.snap, self.now + timedelta(minutes=2))
        with self.assertRaises(ValueError):
            proposal(self.snap, EXPIRY)
        del self.snap["symbols"]["BTCUSD"]["round_trip_fees_usd_at_min"]
        with self.assertRaises(KeyError):
            proposal(self.snap, self.now)


class Conditions(unittest.TestCase):
    @staticmethod
    def bars(rows, start="2026-11-30T22:45:00+08:00", **quote):
        at = datetime.fromisoformat(start)
        output = []
        for lo, hi, close in rows:
            output.append(dict(open_at=at.isoformat(), low=lo, high=hi, close=close))
            at += timedelta(minutes=15)
        return dict(first_bar_open=start, bars=output, quote_at=at.isoformat(), **quote), at

    def test_distinct_post_release_bars_and_ask(self):
        bars = [("159.74", "159.78", "159.77")] * 2
        market, at = self.bars(bars, start="2026-11-30T22:30:00+08:00", ask="159.760")
        self.assertIn("awaiting retest", market_evidence("USDJPY", market, at))
        market, at = self.bars(bars, ask="159.760", bid="159.73")
        self.assertIn("matched", market_evidence("USDJPY", market, at))
        market["ask"] = "159.761"
        self.assertIn("skipped", market_evidence("USDJPY", market, at))

    def test_short_uses_bid_and_strict_close(self):
        market, at = self.bars([(59100, 59200, 59180), (59110, 59200, 59179)], bid=59170)
        self.assertIn("awaiting retest", market_evidence("BTCUSD", market, at))
        market["bars"][0]["close"] = 59179
        self.assertIn("matched", market_evidence("BTCUSD", market, at))
        market["bid"] = 59169
        self.assertIn("outside band", market_evidence("BTCUSD", market, at))

    def test_no_hindsight_or_invalid_feed(self):
        rows = [(59000, 59200, 59175)] * 3
        market, at = self.bars(rows, bid=59179)
        self.assertIn("already passed", market_evidence("BTCUSD", market, at))
        market["bars"].pop(1)
        with self.assertRaises(ValueError):
            market_evidence("BTCUSD", market, at)
        market, at = self.bars(rows[:2], bid=59179)
        self.assertIn("no fresh", market_evidence("BTCUSD", market, at + timedelta(seconds=3)))
        with self.assertRaises(ValueError):
            market_evidence("BTCUSD", market, at - timedelta(seconds=1))
        self.assertIn("pending", market_evidence("BTCUSD", None, at))


if __name__ == "__main__":
    unittest.main()
