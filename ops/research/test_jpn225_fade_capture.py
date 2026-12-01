"""Deterministic observations for the first frozen session. All prices and accounts in fixtures are synthetic."""

import json
import tempfile
import unittest
from copy import deepcopy
from datetime import date
from pathlib import Path
from unittest.mock import Mock

import jpn225_fade as ebb
import jpn225_fade_capture as cap
import jpn225_fade_study as study
from test_jpn225_fade import receipt as approved_fixture

DAY = date(2026, 12, 2)
OP = ebb.opening(DAY)
ACCT = 46130058
MIN = ebb.MIN
CONTRACT = {"digits": 1, "min_volume": 100, "lot_size": 1000, "step_volume": 100}
ID = {
    "account": ACCT,
    "environment": "demo",
    "venue": "Pepperstone",
    "symbol": "JPN225",
    "instrument": 42,
    "session_open_ms": OP,
}
LO, HI = OP - 25 * MIN, OP + 150 * MIN


def recorded():
    rows = []
    for i, (t, b, a) in enumerate(
        [
            (LO - 100, 100, 101),
            (LO + 120, 100, 101),
            (OP - 30, 110, 111),
            (OP + 250, 100, 102),
            (OP + 30 * MIN + 200, 88, 90),
            (HI, 89, 90),
        ]
    ):
        rows.append(
            [t, t - 10, "demo-session", i * 5, None if b is None else b * 100000, a * 100000]
        )
    return dict(
        ID,
        source="jiaoyi.ticks",
        from_ms=LO,
        to_ms=HI,
        rows=rows,
        contract=CONTRACT,
        recorder_session="demo-session",
        subscribed_before=True,
        recorder_after=True,
        interrupted=False,
    )


def observation(phase, account, op):
    if phase == "export":
        return recorded()
    if phase == "entry":
        return dict(
            ID,
            clock_ok=True,
            broker_buy_open=True,
            broker_sell_open=True,
            unpaused=True,
            access_rights=0,
            permissions_read_ms=OP,
            approved_open_risk_pct=3.0,
            unresolved_for_instrument=0,
            book={
                "at_ms": OP,
                "complete": True,
                "stable": True,
                "positions": 0,
                "orders": 0,
                "used_margin": 0,
            },
        )
    t = cap.plan(DAY)[phase]
    return dict(
        ID,
        contract=CONTRACT,
        clock_ok=True,
        broker_open_intervals_ms=[[OP, HI]],
        broker_short_intervals_ms=[[OP, HI]],
        bid=[100000, t],
        ask=[100010, t],
        spread_median_points_and_samples=[0.0001, 20],
        commission_rate=0,
    )


class Capture(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.folder = self.root / str(ACCT) / str(DAY)
        self.t = LO - 1000

    def run_clock(self, read=observation):
        def advance(sec):
            self.t += round(1000 * sec)

        def call(phase, account, op):
            v = read(phase, account, op)
            self.t += 40
            return v

        cap.phases(self.folder, ACCT, DAY, call, lambda: self.t, advance)

    def test_on_time_signal_in_costed_replay_then_immutable_restart(self):
        self.run_clock()
        data, r, _ = study.load_day(self.root, ACCT, DAY)
        self.assertEqual(ebb.signal(data, OP)["open_bid"], 100)
        self.assertEqual(ebb.signal(data, OP)["last_bid"], 110)
        self.assertTrue(r["preparation"]["quote_fresh"])
        self.assertEqual(r["preparation"]["observed_ready_ms"], OP - 10 * MIN - 4960)
        self.assertTrue(r["entry"]["no_open_position"])
        row = ebb.simulate(ACCT, DAY, data, r, "baseline")
        self.assertIsNone(row["net_points"])
        self.assertIn("projected_margin_pct_missing", row["reason"])
        # Independent point-in-time fees and admission are needed to score this arm.
        approved = approved_fixture()
        approved.update(ID)
        approved["entry"].update(asof_ms=OP + 50, valid_until_ms=OP + 2000)
        (self.folder / "receipts.json").write_text(json.dumps(approved))
        data, r, _ = study.load_day(self.root, ACCT, DAY)
        row = ebb.simulate(ACCT, DAY, data, r, "baseline")
        self.assertEqual(
            (row["side"], row["entry_quote_ms"], row["exit_ms"]),
            ("sell", OP + 250, OP + 30 * MIN + 200),
        )
        self.assertAlmostEqual(row["net_points"], 7.981)
        before = {p.name: p.read_bytes() for p in self.folder.iterdir()}
        self.run_clock(Mock(side_effect=AssertionError("duplicate read")))
        self.assertEqual(before, {p.name: p.read_bytes() for p in self.folder.iterdir()})

    def test_delayed_bid_cannot_rewrite_signal_or_cause_early_fill(self):
        doc = recorded()
        doc["rows"].insert(3, [OP + 15, OP - 1, "demo-session", 11, 15000000, 15100000])
        native = cap.recorded_tape(doc, ACCT, DAY, "fixture")
        self.assertEqual(ebb.signal(native, OP)["last_bid"], 110)
        self.assertEqual(next(q.at for q in native.quotes if q.at >= OP), OP + 15)
        # A side aged beyond 2s cannot create a current executable quote.
        doc["rows"][4][4] = None
        doc["rows"][4][0] = OP + 3000
        native = cap.recorded_tape(doc, ACCT, DAY, "fixture")
        self.assertFalse(any(q.at == OP + 3000 for q in native.quotes))

    def test_one_bad_broker_clock_invalidates_its_side_and_does_not_erase_the_session(self):
        doc = recorded()
        row = doc["rows"][3]
        doc["rows"].insert(4, [OP + 300, None, row[2], 16, None, 9900000])
        doc["rows"].insert(5, [OP + 400, OP + 100, row[2], 17, 5000000, None])
        data = cap.recorded_tape(doc, ACCT, DAY, "fixture")
        self.assertEqual(ebb.signal(data, OP)["last_bid"], 110)
        self.assertEqual(
            data.recorder_quality, {"clock_fault_updates": 1, "out_of_order_side_updates": 1}
        )
        self.assertFalse(any(q.at in (OP + 300, OP + 400) for q in data.quotes))
        self.assertTrue(any(q.at == OP + 30 * MIN + 200 for q in data.quotes))
        for r in doc["rows"]:
            r[1] = None
        with self.assertRaisesRegex(cap.IncompleteRecording, "broker_timestamp"):
            cap.recorded_tape(doc, ACCT, DAY, "fixture")

    def test_capture_gaps_are_specific_and_accounts_are_isolated(self):
        for key, value, reason in (
            ("interrupted", True, "interrupted"),
            ("recorder_after", False, "boundary"),
            ("subscribed_before", False, "boundary"),
            ("recorder_session", None, "interrupted"),
        ):
            doc = recorded()
            doc[key] = value
            with self.subTest(key=key), self.assertRaisesRegex(cap.IncompleteRecording, reason):
                cap.recorded_tape(doc, ACCT, DAY, "fixture")
        doc = recorded()
        doc["rows"][1][3] = 0
        with self.assertRaisesRegex(cap.IncompleteRecording, "sequence"):
            cap.recorded_tape(doc, ACCT, DAY, "fixture")
        with self.assertRaisesRegex(ValueError, "incompatible"):
            cap.recorded_tape(recorded(), 43002148, DAY, "fixture")
        self.run_clock()
        doc = recorded()
        doc["interrupted"] = True
        (self.folder / "recorded.json").write_text(json.dumps(doc))
        data, r, _ = study.load_day(self.root, ACCT, DAY)
        self.assertEqual(
            ebb.simulate(ACCT, DAY, data, r, "baseline")["reason"],
            "recorder_start_missing_or_interrupted",
        )

    def test_late_restart_does_not_backdate_readiness_or_risk(self):
        self.t = OP + 30000
        self.run_clock()
        data, r, _ = study.load_day(self.root, ACCT, DAY)
        self.assertEqual(r["phase_errors"]["ready"], "phase_deadline_missed")
        self.assertFalse(r["preparation"]["clock_ok"])
        self.assertNotIn("entry", r)
        self.assertIsNone(ebb.simulate(ACCT, DAY, data, r, "baseline")["net_points"])

    def test_pause_observed_after_earlier_approval_expires_it_at_the_actual_instant(self):
        self.run_clock()
        observed = cap.receipt(self.folder, ACCT, DAY)
        observed["entry"]["unpaused"] = False
        previous = approved_fixture()
        previous.update(ID)
        previous["entry"].update(asof_ms=OP, valid_until_ms=OP + 2000)
        evidence = cap.combine_receipts(observed, previous)
        early, later = evidence["entry_snapshots"]
        self.assertTrue(early["unpaused"])
        self.assertEqual(early["valid_until_ms"], OP + 39)
        self.assertFalse(later["unpaused"])
        self.assertEqual(later["asof_ms"], OP + 40)
        self.assertLessEqual(later["valid_until_ms"], OP + 2000)

    def test_closed_weekend_wrong_environment_and_stale_book(self):
        for bad in (date(2026, 12, 5), date(2026, 11, 30), date(2026, 12, 31)):
            with self.assertRaises(ValueError):
                cap.plan(bad)

        def stale(phase, account, op):
            v = observation(phase, account, op)
            if phase == "entry":
                v["book"]["at_ms"] -= 3000
                v["permissions_read_ms"] -= 3000
            return v

        self.run_clock(stale)
        _, r, _ = study.load_day(self.root, ACCT, DAY)
        self.assertIsNone(r["entry"]["no_pending_order"])
        self.assertIsNone(r["entry"]["permissions_ok"])
        p = self.folder / "capture-entry.json"
        wrong = json.loads(p.read_text())
        wrong["environment"] = "live"
        p.write_text(json.dumps(wrong))
        with self.assertRaisesRegex(ValueError, "identity"):
            study.load_day(self.root, ACCT, DAY)

    def test_independent_permission_cannot_clear_observed_refusal_or_short_holiday(self):
        self.run_clock()
        path = self.folder / "capture-entry.json"
        obs = json.loads(path.read_text())
        obs["unpaused"] = False
        path.write_text(json.dumps(obs))
        approval = approved_fixture()
        approval.update(ID)
        approval["entry"].update(asof_ms=OP + 50, valid_until_ms=OP + 2000)
        (self.folder / "receipts.json").write_text(json.dumps(approval))
        data, r, _ = study.load_day(self.root, ACCT, DAY)
        self.assertIn("unpaused", ebb.simulate(ACCT, DAY, data, r, "baseline")["reason"])
        approved = deepcopy(r)
        approved["entry_snapshots"][-1]["unpaused"] = True
        approved["preparation"]["broker_short_intervals_ms"] = []
        self.assertEqual(
            ebb.simulate(ACCT, DAY, data, approved, "baseline")["reason"],
            "broker_short_unavailable",
        )
