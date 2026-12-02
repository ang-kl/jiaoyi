import contextlib
import datetime as dt
import io
import json
import os
from pathlib import Path
import sqlite3
import tempfile
import threading
import unittest
from unittest.mock import patch

from test_worker import w as worker
from monitoring import direction_schedule as ds
from monitoring.direction_source import ACCOUNT_ID


class DirectionScheduleTests(unittest.TestCase):
    def setUp(self):
        private = tempfile.TemporaryDirectory()
        self.addCleanup(private.cleanup)
        self.config = worker.Config({"ENGINEERING_STATE_DIR": private.name})
        self.coordinator = worker.Coordinator(self.config)
        self.schedule = self.coordinator.reporter.direction_reports
        self.now = dt.datetime(2026, 11, 25, 0, 5, tzinfo=ds.SGT)
        self.source = patch.object(ds, "collect_direction_evidence", side_effect=self._available).start()
        self.addCleanup(patch.stopall)

    @staticmethod
    def _available(env, start, end, account):
        return {"status": "ok", "account_id": account, "decisions_complete": True,
                "orders_complete": True, "decisions": [], "orders": [], "private_raw": "broker-secret",
                "window_start": start.isoformat(), "window_end": end.isoformat()}

    def test_sgt_boundary_and_durable_catchup(self):
        self.schedule.tick(self.now - dt.timedelta(seconds=1))
        self.assertEqual(self.schedule.latest()["date_sgt"], "2026-11-23")
        self.schedule.tick(self.now)
        report = self.schedule.latest()
        self.assertEqual(report["date_sgt"], "2026-11-24")
        self.assertEqual(report["report"]["status"], "available")
        self.assertEqual(report["window_start"], "2026-11-23T16:00:00+00:00")
        self.assertEqual(report["window_end_exclusive"], "2026-11-24T16:00:00+00:00")
        _, start, end, account = self.source.call_args.args
        self.assertEqual(account, ACCOUNT_ID)
        self.assertEqual((start.isoformat(), end.isoformat()),
                         (report["window_start"], report["window_end_exclusive"]))
        self.assertNotIn("broker-secret", json.dumps(report))
        restarted = worker.Coordinator(self.config)
        after_downtime = self.now + dt.timedelta(days=2)
        restarted.reporter.direction_reports.tick(after_downtime)
        self.assertEqual(restarted.reporter.direction_reports.latest()["date_sgt"], "2026-11-26")
        for _ in range(3):
            restarted.reporter.direction_reports.tick(after_downtime)
        self.assertEqual(self.source.call_count, 4)
        self.assertEqual(restarted.reporter.direction_reports.latest()["date_sgt"], "2026-11-26")
        self.assertEqual(restarted.reporter.direction_reports.latest(dt.date(2026, 11, 25))["source_status"], "ok")

    def test_close_checkpoint_restarts_without_repeating_ny_window(self):
        closed = dt.datetime(2026, 12, 3, 0, 6, tzinfo=ds.SGT)
        with contextlib.redirect_stdout(io.StringIO()):
            self.schedule.session_tick(closed)
            worker.Coordinator(self.config).reporter.direction_reports.session_tick(closed)
        with self.schedule.store.connect() as db:
            rows = db.execute("SELECT opened,document FROM cash_session_checkpoints ORDER BY opened DESC").fetchall()
        self.assertEqual(len(rows), 2)
        report = json.loads(rows[0]["document"])
        self.assertEqual(report["open"], "2026-12-02T14:30:00+00:00")
        self.assertEqual({r["symbol"] for r in report["sessions"]},{"NAS100","XAGUSD","XAUUSD"})
        self.assertTrue(all(r["stage"] is None for r in report["sessions"]))

    def test_live_day_is_claimed_and_persisted_independently(self):
        self.schedule.tick(self.now)
        live = self.coordinator.reporter.live_direction_reports
        self.assertIsNone(live.latest())
        live.tick(self.now)
        self.assertEqual(self.source.call_args.args[-1], 43002148)
        self.assertEqual(live.latest()["account"], "live")
        self.assertEqual(self.schedule.latest()["account"], "demo")

    def test_unavailable_is_saved_and_retried_once_after_restart(self):
        self.source.side_effect = RuntimeError("broker-secret")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            self.schedule.tick(self.now)
        pending = self.schedule.latest()
        self.assertEqual(pending["source_status"], "unavailable")
        self.assertNotIn("broker-secret", json.dumps(pending))
        restarted = worker.Coordinator(self.config).reporter.direction_reports
        restarted.tick(self.now + dt.timedelta(minutes=14))
        self.assertEqual(self.source.call_count, 1)
        self.source.side_effect = self._available
        with contextlib.redirect_stdout(output):
            restarted.tick(self.now + dt.timedelta(minutes=15))
            restarted.tick(self.now + dt.timedelta(minutes=31))
        self.assertEqual(self.source.call_count, 2)
        self.assertEqual(self.schedule.latest()["source_status"], "ok")
        self.assertEqual(json.loads(output.getvalue()), {"event": "demo_s3_direction_report_saved",
                         "date_sgt": "2026-11-24", "source_status": "ok"})

    def test_day_exceeding_hard_cap_stays_unknown_without_repeated_queries(self):
        self.source.side_effect = lambda *_: {"status": "unavailable", "reason": "evidence_row_limit"}
        self.schedule.tick(self.now)
        self.schedule.tick(self.now + dt.timedelta(hours=23))
        self.assertEqual(self.source.call_count, 1)
        report = self.schedule.latest()
        self.assertEqual(report["source_limit"], "evidence_row_limit")
        self.assertEqual(report["report"]["status"], "unavailable")
        self.assertIsNone(report["next_retry_at"])

    def test_abandoned_claim_expires_and_slow_collector_cannot_overwrite(self):
        # Preserve the first worker's failed result until after another process
        # has reclaimed the date and saved its good result.
        restarted = worker.Coordinator(self.config).reporter.direction_reports
        def late_failure(*_):
            self.source.side_effect = self._available
            restarted.tick(self.now + dt.timedelta(minutes=4))
            self.assertEqual(self.source.call_count, 1)
            restarted.tick(self.now + dt.timedelta(minutes=5))
            return {"status": "unavailable", "reason": "collection_failed"}
        self.source.side_effect = late_failure
        self.schedule.tick(self.now)
        self.assertEqual(self.source.call_count, 2)
        self.assertEqual(self.schedule.latest()["source_status"], "ok")

    def test_reporter_starts_daily_schedule_without_model_or_telegram(self):
        saved = threading.Event()
        tick = self.schedule.tick
        def capture():
            tick(self.now)
            saved.set()
        def preflight():
            try:
                self.assertTrue(saved.wait(5), "daily reporting must run independently of model preflight")
            finally:
                self.coordinator.shutdown.set()
        self.config.env["ENGINEERING_PREFLIGHT_ON_START"] = "1"
        self.assertEqual(self.config.blocked(), "disabled")
        with contextlib.ExitStack() as mocks:
            mocks.enter_context(patch.object(worker, "ThreadingHTTPServer"))
            mocks.enter_context(patch.object(self.coordinator, "probe_boundary", side_effect=preflight))
            mocks.enter_context(patch.object(self.coordinator, "discover_models"))
            for sibling in ("activity_loop", "stop_loss_loop", "incident_loop"):
                mocks.enter_context(patch.object(self.coordinator, sibling))
            mocks.enter_context(patch.object(self.coordinator.reporter.live_direction_reports, "tick"))
            mocks.enter_context(patch.object(self.schedule, "tick", side_effect=capture))
            mocks.enter_context(patch.object(ds.DirectionReports, "session_tick"))
            self.coordinator.serve()
        self.assertEqual(self.schedule.latest()["source_status"], "ok")
        self.assertEqual(self.source.call_count, 1)
        self.assertEqual(self.coordinator.store.used(), 0)

    def test_private_cli_reads_saved_date_without_fetching(self):
        self.schedule.tick(self.now)
        output = io.StringIO()
        with patch.dict(os.environ, self.config.env, clear=True), patch.object(worker, "Coordinator") as coordinator, \
             patch("sys.argv", ["worker.py", "direction-report", "--date", "2026-11-24"]), \
             contextlib.redirect_stdout(output):
            worker.main()
        self.assertEqual(json.loads(output.getvalue()), self.schedule.latest())
        coordinator.assert_not_called()
        self.assertEqual(self.source.call_count, 1)
        self.assertNotIn("broker-secret", json.dumps(self.coordinator.status()))

    def test_cli_does_not_create_an_absent_state_directory_or_upgrade_a_legacy_db(self):
        state = Path(self.config.root) / "missing"
        path = state / worker.Store.database_path
        for legacy in (False, True):
            if legacy:
                path.parent.mkdir(parents=True)
                with sqlite3.connect(path) as db:
                    db.execute("CREATE TABLE legacy_queue(id INTEGER PRIMARY KEY)")
            errors = io.StringIO()
            with patch.dict(os.environ, {"ENGINEERING_STATE_DIR": str(state)}, clear=True), \
                 patch("sys.argv", ["worker.py", "direction-report"]), contextlib.redirect_stderr(errors), \
                 self.assertRaises(SystemExit) as missing:
                worker.main()
            self.assertEqual(missing.exception.code, 1)
            self.assertIn("No saved direction report", errors.getvalue())
            if legacy:
                with sqlite3.connect(path) as db:
                    self.assertEqual(db.execute("SELECT name FROM sqlite_master").fetchall(), [("legacy_queue",)])
            else:
                self.assertFalse(state.exists())


if __name__ == "__main__":
    unittest.main()
