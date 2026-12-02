import unittest
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from monitoring.session_evidence import instant, session_evidence


class Sessions(unittest.TestCase):
    def test_no_cross_and_missing_session_remain_distinct(self):
        opened = "2026-12-02T14:30:00Z"
        sample = {
            "sampled_at": "2026-12-02T14:35:00Z",
            "symbols": {
                "NAS100": {
                    "session_open": opened,
                    "state": "watching_cross",
                    "bid_age_ms": 17,
                    "ask_age_ms": 35,
                }
            },
        }
        decision = {
            "symbol": "NAS100",
            "kind": "opening_range_decision",
            "at": "2026-12-02T15:59:00Z",
            "reason": "window_expired_without_cross",
            "detail": {"session_open": opened},
        }
        rows = session_evidence(
            instant(opened),
            instant("2026-12-02T16:30:00Z"),
            [sample],
            {"NAS100": [decision]},
            {},
        )
        by_symbol = {row["symbol"]: row for row in rows}
        self.assertEqual(by_symbol["NAS100"]["reason"], "window_expired_without_cross")
        self.assertEqual(by_symbol["NAS100"]["bid_age_ms"], 17)
        self.assertIsNone(by_symbol["XAUUSD"]["at"])
