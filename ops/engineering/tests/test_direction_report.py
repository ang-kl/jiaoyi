import json
import unittest
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from datetime import datetime, timedelta, timezone

from monitoring.direction_report import CORE_SYMBOLS, summarize_direction_evidence
from monitoring.direction_source import ACCOUNT_ID


START = datetime(2026, 11, 23, 16, tzinfo=timezone.utc)
POLICY = "s3_macro_pullback_owner_18409_v1"


def at(minutes=0):
    return (START + timedelta(minutes=minutes)).isoformat()


def data(decisions=(), orders=(), **overrides):
    return dict({"status": "ok", "account_id": ACCOUNT_ID, "decisions_complete": True, "orders_complete": True,
                 "window_start": at(), "window_end": at(1440), "decisions": list(decisions), "orders": list(orders)},
                **overrides)


def decision(rid, kind, reason, detail=None, minute=20):
    return {"id": rid, "kind": kind, "reason": reason, "symbol": "ETHUSD", "at": at(minute), "detail": {"prereg_hash": "test-registration", **(detail or {})}}


def assessment(rid, reason, minute, bid, ask):
    return decision(rid, "s3_pullback_assessment", reason + " [" + at() + "]", {
        "session": {"open": at()}, "detail": {"band": {"lower": 99, "upper": 101},
        "impulse_quote": {"bid": bid, "ask": ask, "received_at": at(minute)}}})


def consumed(rid, armed_minute, long, policy=POLICY):
    return decision(rid, "s3_pullback_state", "pullback_trigger_consumed", {
        "production_policy": policy, "session": {"open": at(-240)},
        "detail": {"armed": {"long": long, "armed_at": at(armed_minute), "session": {"open": at(-240)}}}})


def opening(side, submitted, filled, key="private-key", symbol="ETHUSD"):
    return {"symbol": symbol, "entry_key": key, "side": side,
            "first_sent_at": submitted, "first_fill_at": filled}


class DirectionReportTests(unittest.TestCase):
    def test_marks_dedup_by_side_and_nominal_slot_preserving_failed_gates(self):
        rows = [
            assessment(1, "impulse_below_48bps", 10, 101.5, 102),
            assessment(2, "vetoed_by_5d_20d_macro_trend", 14, 101.5, 102),
            assessment(3, "vetoed_by_5d_20d_macro_trend", 15, 101.5, 102),
            assessment(4, "peer_coherence", 16, 98, 98.5),
            assessment(5, "cost_ge_r", 38, 98, 98.5),
        ]
        rows += [decision(6, "s3_mark_decision", "qualified impulse consumed mark",
                          {"session": {"open": at()}, "decision_mark": at()}),
                 decision(7, "s3_pullback_state", "armed_pullback", {
                     "state": {"long": False, "armed_at": at(18), "session": {"open": at()}}}),
                 decision(8, "s3_skip", "cost_ge_r", {"band": {"upper": 101}}),
                 decision(9, "s3_pullback_state", "running_impulse_extended", {"state": {"long": False}})]
        result = summarize_direction_evidence(data(rows + rows[::-1]))["symbols"]["ETHUSD"]
        self.assertEqual((result["buy"]["band_break"], result["buy"]["trend_pass"]), (1, 0))
        self.assertEqual((result["sell"]["band_break"], result["sell"]["trend_pass"]), (2, 1))
        self.assertEqual(result["unknown"]["band_break"], 0)
        self.assertEqual(result["evaluated_rejections"]["buy"]["vetoed_by_5d_20d_macro_trend"], 1)
        self.assertEqual(result["sell"]["pullback_confirmation"], 0)

    def test_unknown_mark_side_cannot_be_borrowed_from_another_fill_or_rejected_quote(self):
        rows = [assessment(1, "vetoed_by_5d_20d_macro_trend", 12, 98.0, 98.5),
                # Spread wider than the band, so a high midpoint cannot establish a valid buy.
                assessment(2, "peer_coherence", 35, 100, 105),
                decision(3, "s3_mark_decision", "qualified impulse consumed mark",
                         {"session": {"open": at()}, "decision_mark": at()})]
        result = summarize_direction_evidence(data(rows, [opening("buy", at(8), at(9))]))["symbols"]["ETHUSD"]
        self.assertEqual(result["unknown"]["band_break"], 2)
        self.assertEqual(result["buy"]["filled"], 1)
        self.assertEqual(result["buy"]["band_break"], 0)
        self.assertEqual(result["unknown"]["trend_pass"], 2)
        self.assertEqual(result["sell"]["trend_pass"], 0)

    def test_confirmed_turns_use_original_arm_even_if_armed_before_day(self):
        rows = [consumed(3, -15, True), consumed(4, -15, True), consumed(5, 5, False),
                consumed(7, 6, True, "s3_macro_pullback_owner_18392_v1"),
                decision(8, "s3_trigger_outcome", "private broker detail", {
                    "consumed_decision_id": 3, "outcome": {"status": "refused", "reason": "private broker detail"}})]
        result = summarize_direction_evidence(data(rows))["symbols"]["ETHUSD"]
        self.assertEqual(result["buy"]["pullback_confirmation"], 1)
        self.assertEqual(result["sell"]["pullback_confirmation"], 1)
        self.assertEqual(result["buy"]["band_break"], 0)
        self.assertEqual(result["evidence_notes"]["unverified_confirmation_policy"], 1)
        self.assertEqual(result["admission_results"], {"refused": 1, "unresolved": 2})

    def test_lifecycle_counts_opening_keys_by_independent_first_receipt_times(self):
        rows = [opening("buy", at(-2), at()), opening("buy", at(-2), at()),
                opening("sell", at(40), None, "failed-local"), opening("sell", at(60), at(1440), "boundary"),
                opening("buy", at(1440), None, "outside"), opening(None, None, at(44), "orphan")]
        result = summarize_direction_evidence(data(orders=rows))["symbols"]["ETHUSD"]
        self.assertEqual(result["observation"], "execution_only")
        self.assertEqual((result["buy"]["submitted"], result["buy"]["filled"]), (0, 1))
        self.assertEqual((result["sell"]["submitted"], result["sell"]["filled"]), (2, 0))
        self.assertEqual(result["unknown"]["filled"], 1)
        self.assertEqual(result["unknown"]["pullback_confirmation"], 0)

    def test_blocks_preparation_silence_and_unavailable_collections(self):
        rows = [decision(1, "s3_skip", "pair_risk_reservation_active"),
                decision(2, "s3_skip", "pair_risk_reservation_active", {"had_arm": True}),
                decision(3, "s3_skip", "private broker detail 12345"),
                decision(4, "s3_session", "session prepared", {"macro_context": {"Ok": {}}}),
                decision(5, "s3_skip", "pair_risk_reservation_active", minute=1440)]
        result = summarize_direction_evidence(data(rows))
        self.assertEqual(tuple(result["symbols"]), CORE_SYMBOLS)
        self.assertEqual(result["symbols"]["ETHUSD"]["observation"], "pre_signal_blocked")
        self.assertEqual(result["symbols"]["ETHUSD"]["pre_signal_blocks"], {"pair_risk_reservation_active": 1})
        self.assertEqual(result["symbols"]["BTCUSD"]["observation"], "no_receipts")
        self.assertNotIn("private broker", json.dumps(result))
        partial = summarize_direction_evidence(data(rows, decisions_complete=False))
        self.assertEqual(partial["status"], "partial")
        self.assertIsNone(partial["symbols"]["ETHUSD"]["sell"]["trend_pass"])
        self.assertEqual(partial["symbols"]["ETHUSD"]["sell"]["filled"], 0)
        for source in ({"status": "unavailable"}, data(rows, account_id=43002148)):
            report = summarize_direction_evidence(source)
            self.assertEqual(report["status"], "unavailable")
            self.assertTrue(all(v is None for v in report["symbols"]["ETHUSD"]["buy"].values()))

    def test_cross_registration_marks_and_trigger_results_do_not_merge(self):
        def outcome(rid, trigger_id, status, reason, registration="test-registration"):
            return decision(rid, "s3_trigger_outcome", reason, {
                "prereg_hash": registration, "consumed_decision_id": trigger_id,
                "outcome": {"status": status, "reason": reason}})

        rows = [decision(1, "s3_mark_decision", "qualified impulse consumed mark", {
                    "prereg_hash": "previous", "decision_mark": at(), "session": {"open": at()}}),
                decision(2, "s3_pullback_state", "armed_pullback", {"state": {
                    "long": False, "session": {"open": at()}, "armed_at": at(10)}}),
                consumed(3, 10, True), consumed(4, 11, False), consumed(5, 12, True),
                outcome(6, 3, "refused", "ENTRY_PEER_CONFLICT: private broker 1234"),
                outcome(7, 3, "refused", "ENTRY_PEER_CONFLICT: private broker 5678"),
                outcome(8, 4, "filled", "execution details"), outcome(9, 4, "refused", "owner_pause_active"),
                outcome(10, 99, "unconfirmed", "previous day or missing"),
                outcome(11, 5, "refused", "private info number 998"),
                outcome(12, 3, "filled", "different registration", registration="previous")]
        result = summarize_direction_evidence(data(rows))["symbols"]["ETHUSD"]
        self.assertEqual(result["unknown"]["trend_pass"], 1)
        self.assertEqual(result["sell"]["trend_pass"], 1)
        self.assertEqual(result["admission_results"], {"refused": 2, "conflicting_outcomes": 1})
        self.assertEqual(result["post_confirmation_reasons"]["buy"], {"ENTRY_PEER_CONFLICT": 1, "other_refusal": 1})
        self.assertEqual(result["post_confirmation_reasons"]["sell"], {"conflicting_outcomes": 1})
        self.assertEqual(result["admission_results_unpaired"], {"unconfirmed": 1, "filled": 1})
        self.assertNotIn("private", json.dumps(result))

    def test_compacted_touch_rows_keep_observed_multiplicity_separate_from_confirmation(self):
        row = decision(1, "s3_pullback_state", "pullback_zone_touched", {"state": {"long": True}})
        note = decision(2, "s3_preopen", "raw-preparation-note")
        result = summarize_direction_evidence(data([{**row, "occurrences": 42}, note]))["symbols"]["ETHUSD"]
        self.assertEqual(result["evidence_notes"]["pullback_zone_touched"], 42)
        self.assertEqual(result["buy"]["pullback_confirmation"], 0)
        self.assertEqual(result["buy"]["band_break"], 0)
        prepared = summarize_direction_evidence(data([note]))["symbols"]["ETHUSD"]
        self.assertEqual(prepared["observation"], "preparation_only")
