"""Offline fixtures, using a fictional date's prices and dated sandbox receipts."""

import json
import os
import sqlite3
import subprocess
import tempfile
import unittest
from datetime import date
from pathlib import Path
from unittest.mock import patch

import jpn225_fade as fade
import jpn225_fade_study as study
from market_collection import source_digest

DAY = date(2026, 11, 6)
ACCOUNT = 46130058
OP = fade.opening(DAY)
MIN = fade.MIN


def job(events=None):
    if events is None:
        events = [
            (-25 * MIN, 100, 101),
            (-25 * MIN + 100, 98, 99),
            (-200, 110, 111),
            (0, 99, 100),
            (249, 83, 84),
            (250, 100, 102),
            (30 * MIN + 199, 78, 80),
            (30 * MIN + 200, 88, 90),
        ]
    ticks = {
        "bars": [],
        "bids": [],
        "asks": [],
        "contract": {"digits": 1, "lot_size": 1000, "min_volume": 100, "step_volume": 100},
    }
    for dt, bid, ask in events:
        for name, value in (("bids", bid), ("asks", ask)):
            if value is not None:
                ticks[name].append({"ts_ms": OP + dt, "price_e5": round(value * 100_000)})
    return {
        "kind": "recent_market_data",
        "request": {
            "symbol": "JPN225",
            "account": ACCOUNT,
            "from": "2026-11-05T23:35:00Z",
            "to": "2026-11-06T02:30:00Z",
        },
        "status": "complete",
        "result": {
            "environment": "demo",
            "source": "cTrader Open API separate BID/ASK tick history",
            "qualification": "RECENT_COLLECTION_ONLY_NOT_FINANCIAL_PASS",
            "study": None,
            "symbol_id": 42,
            "input": ticks,
            "input_sha256": source_digest(ticks),
        },
    }


def receipt():
    return {
        "venue": "Pepperstone",
        "symbol": "JPN225",
        "account": ACCOUNT,
        "instrument": 42,
        "session_open_ms": OP,
        "preparation": {
            "started_ms": OP - 20 * MIN,
            "completed_ms": OP - 12 * MIN,
            "check_at_ms": OP - 10 * MIN,
            "clock_ok": True,
            "broker_open_intervals_ms": [[OP, OP + 150 * MIN]],
            "broker_schedule_verified": True,
            "contract_verified": True,
            "contract": {"digits": 1, "lot_size": 1000, "min_volume": 100, "step_volume": 100},
            "fees_verified": True,
            "quote_fresh": True,
            "spread_ok": True,
        },
        "entry": {
            "asof_ms": OP,
            "valid_until_ms": OP + 2000,
            "broker_open": True,
            "permissions_ok": True,
            "unpaused": True,
            "risk_ok": True,
            "margin_ok": True,
            "no_open_position": True,
            "no_pending_order": True,
            "no_uncertain_order": True,
            "cost_ok": True,
            "commission_rt_points": 2,
            "slippage_bps_side": 1,
            "max_spread_points": 6,
            "used_margin_cash": 0,
            "current_margin_pct": None,
            "projected_margin_pct": 500,
            "stressed_margin_pct": 400,
            "projected_open_risk_pct": 1,
            "approved_open_risk_pct": 3,
            "max_roundtrip_cost_points": 12,
        },
    }


def replay(j=None, r=None, **kw):
    data = fade.tape(job() if j is None else j, ACCOUNT, DAY)
    return fade.simulate(
        ACCOUNT,
        DAY,
        data,
        receipt() if r is None else r,
        kw.pop("scenario", "baseline"),
        **kw,
    )


class OpeningFade(unittest.TestCase):
    def test_calendar_and_boundaries(self):
        self.assertEqual(fade.instant("2026-11-06T08:00:00+08:00"), OP)
        self.assertEqual(
            list(fade.sessions(date(2026, 11, 2), date(2026, 11, 4))),
            [date(2026, 11, 2), date(2026, 11, 4)],
        )
        self.assertEqual(len(list(fade.sessions(date(2026, 1, 1), date(2026, 9, 30)))), 180)
        self.assertEqual(len(list(fade.sessions(date(2026, 12, 2), date(2026, 12, 30)))), 21)

    def test_reference_and_side_aware_time_exit(self):
        row = replay()
        self.assertEqual((row["open_bid"], row["last_bid"], row["bid_minutes"]), (100, 110, 2))
        self.assertEqual(
            (row["side"], row["entry_quote_ms"], row["exit_ms"]),
            ("sell", OP + 250, OP + 30 * MIN + 200),
        )
        self.assertEqual(row["gross_executable_points"], 10)
        self.assertAlmostEqual(row["net_points"], 10 - 2 - 0.01 - 0.009)
        row = replay(strategy="buy")
        self.assertEqual(row["gross_executable_points"], 88 - 102)

    def test_flat_and_missing_and_no_min_move_filter(self):
        partial = [(-25 * MIN, 100, 101), (-10, 100, 102), (250, 100, 101)]
        self.assertEqual(replay(job(partial))["reason"], "flat_signal")
        partial[1] = (-10, 99.999, 100)
        self.assertEqual(replay(job(partial))["side"], "buy")
        self.assertIn("missing_0835_bid", replay(job(partial[1:]))["reason"])
        self.assertIn("missing_0859_bid", replay(job([partial[0], (0, 999, 1001)]))["reason"])

    def test_expiry_stale_quotes_and_conflict(self):
        pre = [(-25 * MIN, 105, 107), (-3000, 100, 102)]
        row = replay(job(pre + [(250, 101, None), (5000, 99, 101)]))
        self.assertEqual(row["reason"], "entry_window_expired")
        row = replay(
            job(
                pre
                + [
                    (250, 101, 103),
                    (250, 102, None),
                    (400, None, 104),
                    (450, 101, None),
                ]
            )
        )
        self.assertEqual(row["entry_quote_ms"], OP + 450)
        row = replay(job(pre + [(250, 103, 99), (350, 98, None)]))
        self.assertEqual(row["entry_quote_ms"], OP + 350)

    def test_partial_window_and_unknown_exit(self):
        j = job()
        j["request"]["from"] = "2026-11-05T23:35:00.100Z"
        self.assertIn("missing_0835_bid", replay(j)["reason"])
        row = replay(job([(-25 * MIN, 101, 102), (-1, 100, 102), (250, 100, 101)]))
        self.assertEqual((row["status"], row["net_points"]), ("unresolved", None))
        self.assertIn("prior_unresolved_exposure", replay(prior_exposure=True)["reason"])

    def test_fail_closed_preparation_and_admission(self):
        for prop in (
            "broker_open",
            "permissions_ok",
            "unpaused",
            "risk_ok",
            "margin_ok",
            "no_open_position",
            "no_pending_order",
            "no_uncertain_order",
        ):
            with self.subTest(prop=prop):
                r = receipt()
                r["entry"][prop] = False
                self.assertIn(prop, replay(r=r)["reason"])
        r = receipt()
        r["preparation"]["completed_ms"] = OP - 10 * MIN + 1
        self.assertIn("preparation_missing_or_late", replay(r=r)["reason"])
        r = receipt()
        r["entry"]["asof_ms"] = OP + 999
        self.assertIn("entry_snapshot_missing_or_stale", replay(r=r)["reason"])
        r = receipt()
        r["entry"]["max_spread_points"] = 1
        self.assertEqual(replay(r=r)["reason"], "spread_limit")
        r = receipt()
        del r["entry"]["commission_rt_points"]
        self.assertIn("invalid_commission_rt_points", replay(r=r)["reason"])

    def test_crossed_boundary_and_contract_identity(self):
        events = [(-25 * MIN, 100, 101), (-2, 103, 104), (-1, 108, 106), (250, 102, 103)]
        self.assertIn("missing_0859_bid", replay(job(events))["reason"])
        r = receipt()
        r["preparation"]["contract"]["lot_size"] = 999
        self.assertIn("contract_size_missing_or_mismatched", replay(r=r)["reason"])

    def test_account_limits_override_flag(self):
        r = receipt()
        r["entry"]["projected_open_risk_pct"] = 3.1
        self.assertIn("open_risk_budget_exceeded", replay(r=r)["reason"])
        r = receipt()
        r["entry"]["stressed_margin_pct"] = 249.9
        self.assertIn("margin_below_250_pct", replay(r=r)["reason"])
        r = receipt()
        r["account"] = 43002148
        data = fade.tape(job(), ACCOUNT, DAY)
        r["entry"]["occupied_s3_slots"] = 2
        row = fade.simulate(43002148, DAY, data, r, "baseline")
        self.assertIn("live_slots_full_or_unknown", row["reason"])

    def test_wrong_identity_or_digest(self):
        for key, value in (("symbol", "NKY"), ("account", 43002148)):
            j = job()
            j["request"][key] = value
            with self.assertRaises(ValueError):
                replay(j)
        j = job()
        j["result"]["input"]["bids"][0]["price_e5"] += 1
        with self.assertRaises(ValueError):
            replay(j)
        r = receipt()
        r["instrument"] = 41
        self.assertEqual(replay(r=r)["reason"], "receipt_identity_mismatch")

    def test_spread_stress_latency_and_round_trip_fee(self):
        base, wide = replay(), replay(scenario="wide")
        self.assertAlmostEqual(wide["gross_executable_points"], base["gross_executable_points"] - 2)
        self.assertAlmostEqual(wide["commission_points"], 2)
        self.assertEqual(replay(scenario="slow")["reason"], "entry_window_expired")

    def test_registered_size_protection_and_gap(self):
        self.assertEqual(replay(variant="protected")["reason"], "compatible_protection_missing")
        r = receipt()
        p = {
            "registered_for": fade.RULE["revision"],
            "policy_ref": "fixture",
            "asof_ms": OP,
            "bracket_supported": True,
            "exit_model": "fixed_stop_target_time",
            "sizing": {"volume": 100, "mode": "risk_pct", "risk": 5, "max_risk": 15},
            "stop_points": 5,
            "target_points": 8,
            "account_cash_per_point": 1,
            "approved_loss_cash": 10,
        }
        r["protection_by_side"] = {"sell": p}
        base = [(-25 * MIN, 95, 96), (-10, 100, 101), (250, 100, 101)]
        for x, why in [((300, 107, 108), "stop"), ((300, 89, 90), "target")]:
            self.assertEqual(replay(job(base + [x]), r, variant="protected")["reason"], why)
        self.assertEqual(
            replay(job(base + [(11000, 90, 91)]), r, variant="protected")["status"],
            "unresolved",
        )
        p["approved_loss_cash"] = 1
        self.assertEqual(
            replay(job(base), r, variant="protected")["reason"],
            "planned_loss_above_approved_budget",
        )

    def test_closed_halted_and_stressed_cost(self):
        r = receipt()
        r["preparation"]["broker_open_intervals_ms"] = [[OP + 1000, OP + 150 * MIN]]
        self.assertIn("broker_session_closed_or_unknown", replay(r=r)["reason"])
        r = receipt()
        r["entry"]["max_roundtrip_cost_points"] = 5
        self.assertEqual(replay(r=r)["status"], "closed")
        self.assertEqual(replay(r=r, scenario="wide")["reason"], "roundtrip_cost_limit")
        r = receipt()
        r["entry_snapshots"] = [
            dict(r["entry"], asof_ms=OP - 1000),
            dict(r["entry"], asof_ms=OP + 100),
            dict(r["entry"], asof_ms=OP + 999, unpaused=False),
        ]
        self.assertEqual(replay(r=r)["status"], "closed")

    def test_restart_reconciles_a_filled_intent(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            folder = root / "inputs" / str(ACCOUNT) / str(DAY)
            folder.mkdir(parents=True)
            (folder / "market.json").write_text(json.dumps(job()))
            (folder / "receipts.json").write_text(json.dumps(receipt()))
            with patch.dict(
                fade.RULE,
                accounts={str(ACCOUNT): "demo"},
                historical_inventory=[str(DAY)] * 2,
            ):
                a = study.run(root / "out", date(2026, 12, 1), root / "inputs")
                b = study.run(root / "out", date(2026, 12, 1), root / "inputs")
                self.assertEqual(a, b)
                with sqlite3.connect(root / "out/research.sqlite") as db:
                    results = db.execute(
                        "select result from sessions where strategy='fade' and variant='unit' and scenario='baseline'"
                    ).fetchall()
                self.assertEqual(len(results), 1)
                self.assertEqual(json.loads(results[0][0])["status"], "closed")

    def test_scorecards(self):
        rows = [
            {"date": f"2026-11-0{i}", "status": "closed", "net_points": p}
            for i, p in enumerate([-2, 5, -8], 1)
        ]
        m = study.metrics(rows)
        self.assertEqual(
            (
                m["wins"],
                m["losses"],
                m["closed_trade_max_drawdown"],
                m["mean_without_best"],
            ),
            (1, 2, 8, -5),
        )
        self.assertIsNone(study.metrics([])["mean"])

    @unittest.skipUnless(
        os.getenv("JPN225_FADE_TEST_PG"), "requires disposable PostgreSQL 16 container"
    )
    def test_read_only_sql_to_replay(self):
        # All fixtures shadow the production table names inside this connection only.
        setup = """
        CREATE TEMP TABLE accounts (account_id bigint,environment text);
        CREATE TEMP TABLE symbols (account_id bigint,broker_symbol_id bigint,name text);
        CREATE TEMP TABLE history_fetches (account_id bigint,broker_symbol_id bigint,side text,
          window_from timestamptz,window_to timestamptz,kind text,status text,complete boolean);
        CREATE TEMP TABLE ticks_history (account_id bigint,broker_symbol_id bigint,side text,
          ts timestamptz,price_e5 bigint,dup integer,source text);
        INSERT INTO accounts VALUES(46130058,'demo');
        INSERT INTO symbols VALUES(46130058,42,'JPN225');
        INSERT INTO history_fetches SELECT 46130058,42,s,'2026-11-05 23:35Z','2026-11-06 02:30Z',
          'download','ok',true FROM unnest(array['bid','ask']) s;
        """
        j = job()
        for side in ("bid", "ask"):
            for t in j["result"]["input"][side + "s"]:
                setup += f"INSERT INTO ticks_history VALUES(46130058,42,'{side}',to_timestamp({t['ts_ms']}/1000.0),{t['price_e5']},0,'broker_history');\n"
        sql = (fade.PROTOCOL.parent / "export.sql").read_text()
        cmd = [
            "docker",
            "exec",
            "-i",
            os.environ["JPN225_FADE_TEST_PG"],
            "psql",
            "-XqAt",
            "-U",
            "postgres",
            "-v",
            "account=46130058",
            "-v",
            "instrument=42",
            "-v",
            "day=2026-11-06",
        ]
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            folder = root / str(ACCOUNT) / str(DAY)
            folder.mkdir(parents=True)
            for extra, ok in [("", True), ("DELETE FROM history_fetches WHERE side='ask';", False)]:
                output = subprocess.run(
                    cmd,
                    input=setup + extra + "\n" + sql,
                    text=True,
                    capture_output=True,
                    check=True,
                )
                self.assertEqual(json.loads(output.stdout)["both_downloads_complete"], ok)
                (folder / "store.json").write_text(output.stdout)
                data, _, _ = study.load_day(root, ACCOUNT, DAY)
                if ok:
                    self.assertEqual(
                        fade.simulate(ACCOUNT, DAY, data, receipt(), "baseline")["net_points"],
                        replay()["net_points"],
                    )
                else:
                    self.assertIsNone(data)

    def test_archived_session_replay_and_restart(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp) / "out"
            # Limit this persistence test to the one known real account session.
            with patch.dict(
                fade.RULE,
                accounts={"49236051": "demo"},
                historical_inventory=["2026-11-05"] * 2,
            ):
                a = study.run(out, date(2026, 12, 1))
                with sqlite3.connect(out / "research.sqlite") as db:
                    n = db.execute("select count(*) from sessions").fetchone()[0]
                self.assertEqual(n, 24)
                self.assertEqual(a, study.run(out, date(2026, 12, 1)))
                self.assertEqual(a["archive_execution_diagnostic"][0]["gross_short_points"], -10.5)
                self.assertEqual(a["scorecards"][0]["priced"], 0)
                root = Path(temp) / "inputs" / "49236051" / "2026-11-05"
                root.mkdir(parents=True)
                (root / "receipts.json").write_text(json.dumps({"invalid": "input changed"}))
                with self.assertRaisesRegex(ValueError, "changed inputs"):
                    study.run(out, date(2026, 12, 1), Path(temp) / "inputs")
