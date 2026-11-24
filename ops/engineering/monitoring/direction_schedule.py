"""Daily Demo S3 direction reports persisted on the engineering private volume."""
import datetime as dt
from contextlib import closing
import json
import sqlite3
import uuid
from zoneinfo import ZoneInfo

from .direction_report import summarize_direction_evidence
from .direction_source import collect_demo_direction_evidence

SGT = ZoneInfo("Asia/Singapore")
UTC = dt.timezone.utc
DAY = dt.timedelta(days=1)
HISTORICAL_LIMITS = ("evidence_row_limit", "evidence_output_limit")


def read_saved_report(path, day=None):
    """Read the existing private queue without creating a database or journal."""
    if not path.is_file():
        return None
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True, timeout=10)) as db:
        if not db.execute("""SELECT 1 FROM sqlite_master WHERE type='table'
                             AND name='demo_direction_reports'""").fetchone():
            return None
        if day is None:
            row = db.execute("""SELECT document FROM demo_direction_reports
                WHERE document IS NOT NULL ORDER BY day DESC LIMIT 1""").fetchone()
        else:
            row = db.execute("SELECT document FROM demo_direction_reports WHERE day=?",
                             (day.isoformat(),)).fetchone()
    return json.loads(row[0]) if row and row[0] else None


class DirectionReports:
    def __init__(self, coordinator):
        self.store = coordinator.store
        self.env = coordinator.config.env
        self.shutdown = coordinator.shutdown
        with self.store.connect() as db:
            db.execute("""CREATE TABLE IF NOT EXISTS demo_direction_reports (
                day TEXT PRIMARY KEY, document TEXT, attempts INTEGER NOT NULL DEFAULT 0,
                due_at REAL, claim TEXT)""")

    def latest(self, day=None):
        """Read an already saved aggregate. No data collection or external I/O."""
        return read_saved_report(self.store.db, day)

    def _claim(self, now):
        # At 00:05 SGT the previous calendar day is due. Start with the most
        # recent due day at installation. After downtime, publish the current
        # report first, then fill gaps since installation one day at a time.
        last_due = (now.astimezone(SGT) - dt.timedelta(minutes=5)).date() - DAY
        timestamp = now.timestamp()
        with self.store.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            day = last_due
            if db.execute("SELECT 1 FROM demo_direction_reports WHERE day=?", (day.isoformat(),)).fetchone():
                gap = db.execute("""SELECT min(date(r.day,'+1 day')) FROM demo_direction_reports r
                    LEFT JOIN demo_direction_reports next ON next.day=date(r.day,'+1 day')
                    WHERE r.day<? AND next.day IS NULL""", (last_due.isoformat(),)).fetchone()[0]
                day = dt.date.fromisoformat(gap) if gap else None
            if day is not None:
                db.execute("INSERT INTO demo_direction_reports(day,due_at) VALUES(?,?)",
                           (day.isoformat(), timestamp))
                prior_attempts = 0
            else:
                row = db.execute("""SELECT day,attempts FROM demo_direction_reports
                    WHERE day<=? AND due_at<=? ORDER BY due_at,day LIMIT 1""",
                                 (last_due.isoformat(), timestamp)).fetchone()
                if row is None:
                    return None
                day = dt.date.fromisoformat(row["day"])
                prior_attempts = row["attempts"]
            token = uuid.uuid4().hex
            # A crashed reader can be reclaimed. A late result cannot replace a
            # newer attempt, and the slow private query holds no SQLite lock.
            db.execute("""UPDATE demo_direction_reports SET attempts=attempts+1,
                due_at=?, claim=? WHERE day=?""", (timestamp + 300, token, day.isoformat()))
        return day, token, prior_attempts

    def tick(self, now=None):
        now = now if now is not None else dt.datetime.now(UTC)
        if now.tzinfo is None or now.utcoffset() is None:
            raise ValueError("direction schedule requires a timezone")
        claimed = self._claim(now)
        if claimed is None:
            return
        day, token, prior_attempts = claimed
        start = dt.datetime.combine(day, dt.time(), SGT).astimezone(UTC)
        end = start + DAY
        try:
            evidence = collect_demo_direction_evidence(self.env, start, end)
        except Exception:
            # A raw source exception could contain credentials or broker IDs.
            evidence = {"status": "unavailable", "reason": "collection_failed"}
        status = "ok" if evidence.get("status") == "ok" else "unavailable"
        aggregate = summarize_direction_evidence(evidence)
        # A bounded historical day that exceeded a hard source limit stays
        # explicitly unknown. Re-querying that same day cannot remove the cap.
        limit = evidence.get("reason") if evidence.get("reason") in HISTORICAL_LIMITS else None
        retry_at = None
        if status != "ok" and limit is None:
            # Keep the unavailable receipt visible until a retry succeeds.
            delay = min(86400, 900 * 2 ** min(prior_attempts, 7))
            retry_at = now + dt.timedelta(seconds=delay)
        document = json.dumps({
            "date_sgt": day.isoformat(), "window_start": start.isoformat(),
            "window_end_exclusive": end.isoformat(), "generated_at": now.astimezone(UTC).isoformat(),
            "source_status": status, "source_limit": limit,
            "next_retry_at": retry_at.astimezone(UTC).isoformat() if retry_at else None,
            "report": aggregate,
        }, allow_nan=False)
        with self.store.connect() as db:
            saved = db.execute("""UPDATE demo_direction_reports SET document=?, claim=NULL, due_at=?
                WHERE day=? AND claim=?""", (document, retry_at.timestamp() if retry_at else None,
                                             day.isoformat(), token)).rowcount
        if saved and retry_at is None:
            print(json.dumps({"event": "demo_s3_direction_report_saved", "date_sgt": day.isoformat(),
                              "source_status": status}), flush=True)

    def run(self):
        while not self.shutdown.is_set():
            try:
                self.tick()
            except Exception as error:
                self.store.event("direction_report_error", detail=type(error).__name__)
            self.shutdown.wait(60)
