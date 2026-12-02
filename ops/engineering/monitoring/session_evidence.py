"""Latest timestamped cash ORB evidence by nominal weekday clock window."""

from datetime import datetime, time, timedelta
from zoneinfo import ZoneInfo

from .projection import instant, obj
from .breakout_report import ORDER_STAGES

CLOCKS = (
    ("Australia/Sydney", 10, 0, ("AUS200",)),
    ("Asia/Tokyo", 9, 0, ("JPN225", "USDJPY")),
    ("Asia/Tokyo", 12, 30, ("JPN225", "USDJPY")),
    ("Asia/Singapore", 9, 0, ("XAUUSD",)),
    ("Europe/London", 8, 0, ("XAUUSD", "XAGUSD")),
    ("America/New_York", 9, 30, ("NAS100", "XAUUSD", "XAGUSD")),
)


def nominal_windows(start, end):
    for zone, hour, minute, symbols in CLOCKS:
        tz = ZoneInfo(zone)
        day = start.astimezone(tz).date()
        while day <= end.astimezone(tz).date():
            opened = instant(datetime.combine(day, time(hour, minute), tz))
            if day.weekday() < 5 and start <= opened < end:
                yield opened, symbols
            day += timedelta(days=1)


def session_evidence(start, end, samples, decisions, orders):
    records = {}
    for opened, symbols in nominal_windows(start, end):
        for symbol in symbols:
            records[symbol, opened] = {
                "symbol": symbol,
                "open": opened.isoformat(),
                "stage": None,
                "at": None,
                "reason": None,
                "quote_sample_at": None,
                "bid_age_ms": None,
                "ask_age_ms": None,
            }

    def record(symbol, opened, at, stage, reason=None):
        r = records.get((symbol, opened))
        if not r or not at or not opened <= at < end:
            return None
        if r["at"] is None or at >= instant(r["at"]):
            r.update(at=at.isoformat(), stage=stage, reason=reason)
        return r

    for sample in samples:
        at = instant(sample.get("sampled_at"))
        for symbol, values in obj(sample.get("symbols")).items():
            values = obj(values)
            opened = instant(values.get("session_open"))
            r = record(symbol, opened, at, "readiness", values.get("state"))
            if r and (
                r["quote_sample_at"] is None or at >= instant(r["quote_sample_at"])
            ):
                r.update(
                    quote_sample_at=at.isoformat(),
                    bid_age_ms=values.get("bid_age_ms"),
                    ask_age_ms=values.get("ask_age_ms"),
                )
    for symbol, rows in decisions.items():
        for row in rows:
            kind = row.get("kind")
            if kind not in ("opening_range_decision", "opening_range_crossing"):
                continue
            reason = (row.get("reason") or "").split(":", 1)[0]
            safe = (
                reason
                if reason and len(reason) <= 64 and reason.replace("_", "").isalnum()
                else None
            )
            record(
                symbol,
                instant(obj(row.get("detail")).get("session_open")),
                instant(row.get("at")),
                kind,
                safe,
            )
    for symbol, rows in orders.items():
        for row in rows:
            if (row.get("entry_key") or "").startswith("s3:orb1:"):
                for stage, field in ORDER_STAGES.items():
                    record(
                        symbol,
                        instant(row.get("session_open")),
                        instant(row.get(field)),
                        stage,
                    )
    return sorted(records.values(), key=lambda r: (r["open"], r["symbol"]))
