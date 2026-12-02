"""Daily account-specific S3 direction reports persisted on the engineering private volume."""
import datetime as dt
from contextlib import closing
import json
import sqlite3
import uuid
from zoneinfo import ZoneInfo

from .direction_report import summarize_direction_evidence
from .session_evidence import nominal_windows
from .direction_source import ACCOUNTS, collect_direction_evidence

SGT = ZoneInfo("Asia/Singapore")
UTC = dt.timezone.utc
DAY = dt.timedelta(days=1)
HISTORICAL_LIMITS = ("evidence_row_limit", "evidence_output_limit")


TABLES = {'demo': 'demo_direction_reports', 'live': 'live_direction_reports'}


def read_saved_report(path, day=None, account='demo'):
    """Read the existing private queue without creating a database or journal."""
    table = TABLES[account]
    if not path.is_file():
        return None
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True, timeout=10)) as db:
        if not db.execute("""SELECT 1 FROM sqlite_master WHERE type='table'
                             AND name=?""", (table,)).fetchone():
            return None
        if day is None:
            row = db.execute(f"""SELECT document FROM {table}
                WHERE document IS NOT NULL ORDER BY day DESC LIMIT 1""").fetchone()
        else:
            row = db.execute(f"SELECT document FROM {table} WHERE day=?",
                             (day.isoformat(),)).fetchone()
    return json.loads(row[0]) if row and row[0] else None


def session_checkpoint(env, account, opened, end):
    account_id = ACCOUNTS[account]
    evidence = collect_direction_evidence(env, opened, end, account_id)
    report = summarize_direction_evidence(evidence, account_id)
    rows = report["cash_session_last_observation"]
    return {"account": account, "open": opened.isoformat(), "end_exclusive": end.isoformat(),
            "coverage": report["status"], "source_reason": evidence.get("reason"),
            "sessions": None if rows is None else [
                row for row in rows if dt.datetime.fromisoformat(row["open"]) == opened]}


class DirectionReports:
    def __init__(self, coordinator, account='demo'):
        self.account = account
        self.table = TABLES[account]
        self.store = coordinator.store
        self.env = coordinator.config.env
        self.shutdown = coordinator.shutdown
        with self.store.connect() as db:
            db.execute(f"""CREATE TABLE IF NOT EXISTS {self.table} (
                day TEXT PRIMARY KEY, document TEXT, attempts INTEGER NOT NULL DEFAULT 0,
                due_at REAL, claim TEXT)""")

            db.execute("""CREATE TABLE IF NOT EXISTS cash_session_checkpoints (
                account TEXT NOT NULL, opened TEXT NOT NULL, due_at REAL, document TEXT,
                PRIMARY KEY(account,opened))""")

    def session_tick(self, now=None):
        now = now or dt.datetime.now(UTC)
        # Allow a minute for receipts to arrive. Recover recent windows after restart.
        due = now - dt.timedelta(minutes=96)
        for opened, _ in sorted(nominal_windows(now - DAY, due + dt.timedelta(microseconds=1)), reverse=True):
            key = (self.account, opened.isoformat())
            lease = now.timestamp() + 300
            with self.store.connect() as db:
                claimed = db.execute("""INSERT INTO cash_session_checkpoints(account,opened,due_at)
                    VALUES(?,?,?) ON CONFLICT(account,opened) DO UPDATE SET due_at=excluded.due_at
                    WHERE due_at<=?""", (*key, lease, now.timestamp())).rowcount
            if not claimed:
                continue
            end = opened + dt.timedelta(minutes=96)
            document = session_checkpoint(self.env, self.account, opened, end)
            retry = (now.timestamp() + 900 if document["coverage"] != "available"
                     and document["source_reason"] not in HISTORICAL_LIMITS else None)
            with self.store.connect() as db:
                saved = db.execute("""UPDATE cash_session_checkpoints SET document=?,due_at=?
                    WHERE account=? AND opened=? AND due_at=?""",
                    (json.dumps(document,allow_nan=False),retry,*key,lease)).rowcount
            if saved:
                print(json.dumps({"event":"cash_orb_session_close", **document}), flush=True)
            break

    def latest(self, day=None):
        """Read an already saved aggregate. No data collection or external I/O."""
        return read_saved_report(self.store.db, day, self.account)

    def _claim(self, now):
        # At 00:05 SGT the previous calendar day is due. Start with the most
        # recent due day at installation. After downtime, publish the current
        # report first, then fill gaps since installation one day at a time.
        last_due = (now.astimezone(SGT) - dt.timedelta(minutes=5)).date() - DAY
        timestamp = now.timestamp()
        with self.store.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            day = last_due
            if db.execute(f"SELECT 1 FROM {self.table} WHERE day=?", (day.isoformat(),)).fetchone():
                gap = db.execute(f"""SELECT min(date(r.day,'+1 day')) FROM {self.table} r
                    LEFT JOIN {self.table} next ON next.day=date(r.day,'+1 day')
                    WHERE r.day<? AND next.day IS NULL""", (last_due.isoformat(),)).fetchone()[0]
                day = dt.date.fromisoformat(gap) if gap else None
            if day is not None:
                db.execute(f"INSERT INTO {self.table}(day,due_at) VALUES(?,?)",
                           (day.isoformat(), timestamp))
                prior_attempts = 0
            else:
                row = db.execute(f"""SELECT day,attempts FROM {self.table}
                    WHERE day<=? AND due_at<=? ORDER BY due_at,day LIMIT 1""",
                                 (last_due.isoformat(), timestamp)).fetchone()
                if row is None:
                    return None
                day = dt.date.fromisoformat(row["day"])
                prior_attempts = row["attempts"]
            token = uuid.uuid4().hex
            # A crashed reader can be reclaimed. A late result cannot replace a
            # newer attempt, and the slow private query holds no SQLite lock.
            db.execute(f"""UPDATE {self.table} SET attempts=attempts+1,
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
            evidence = collect_direction_evidence(self.env, start, end, ACCOUNTS[self.account])
        except Exception:
            # A raw source exception could contain credentials or broker IDs.
            evidence = {"status": "unavailable", "reason": "collection_failed"}
        status = "ok" if evidence.get("status") == "ok" else "unavailable"
        aggregate = summarize_direction_evidence(evidence, ACCOUNTS[self.account])
        # A bounded historical day that exceeded a hard source limit stays
        # explicitly unknown. Re-querying that same day cannot remove the cap.
        limit = evidence.get("reason") if evidence.get("reason") in HISTORICAL_LIMITS else None
        retry_at = None
        if status != "ok" and limit is None:
            # Keep the unavailable receipt visible until a retry succeeds.
            delay = min(86400, 900 * 2 ** min(prior_attempts, 7))
            retry_at = now + dt.timedelta(seconds=delay)
        document = json.dumps({
            "account": self.account, "date_sgt": day.isoformat(), "window_start": start.isoformat(),
            "window_end_exclusive": end.isoformat(), "generated_at": now.astimezone(UTC).isoformat(),
            "source_status": status, "source_limit": limit,
            "next_retry_at": retry_at.astimezone(UTC).isoformat() if retry_at else None,
            "report": aggregate,
        }, allow_nan=False)
        with self.store.connect() as db:
            saved = db.execute(f"""UPDATE {self.table} SET document=?, claim=NULL, due_at=?
                WHERE day=? AND claim=?""", (document, retry_at.timestamp() if retry_at else None,
                                             day.isoformat(), token)).rowcount
        if saved and retry_at is None:
            print(json.dumps({"event": f"{self.account}_s3_direction_report_saved", "date_sgt": day.isoformat(),
                              "source_status": status}), flush=True)

    def run(self, *other_accounts):
        while not self.shutdown.is_set():
            # Serialize the read-only daily snapshots to avoid competing database scans.
            for reports in (self, *other_accounts):
                if self.shutdown.is_set():
                    break
                try:
                    reports.tick()
                    if not self.shutdown.is_set():
                        reports.session_tick()
                except Exception as error:
                    self.store.event("direction_report_error", detail=type(error).__name__)
            self.shutdown.wait(60)
