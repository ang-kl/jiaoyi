"""Observe a frozen JPX morning from Jiaoyi's read-only store and preserve local receipts."""

import argparse
import fcntl
import json
import os
import subprocess
import tempfile
import time
from collections import defaultdict
from datetime import date, datetime
from pathlib import Path

from jpn225_fade import MIN, RULE, TOKYO, Quote, Tape, opening, sessions

# Start readiness early enough to finish by 08:50; keep actual start/end timestamps.
PHASES = {
    "start": -25 * MIN,
    "prepare": -20 * MIN,
    "ready": -10 * MIN - 5000,
    "entry": 0,
    "export": 150 * MIN + 15000,
}
IDENTITY = ("account", "environment", "venue", "symbol", "instrument", "session_open_ms")


def plan(day):
    left, right = map(date.fromisoformat, RULE["prospective_evaluation"])
    if not left <= day <= right or day not in sessions(day, day):
        raise ValueError("outside the frozen JPX capture sessions")
    return {stage: opening(day) + offset for stage, offset in PHASES.items()}


def publish(path, data):
    # Link a complete private sibling into place. A crash cannot leave a partial result at path.
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as tmp:
        name = tmp.name
        try:
            json.dump(data, tmp, separators=(",", ":"), allow_nan=False)
            tmp.flush()
            os.fsync(tmp.fileno())
            os.link(name, path)
        finally:
            os.unlink(name)


def failure_code(exc):
    # Whitelist only the reader's public diagnostic strings. Database URLs/errors stay private.
    message = getattr(exc, "stderr", b"") or b""
    for text, code in (
        (b"exact enabled account/instrument missing or ambiguous", "account_or_jpn225_unresolved"),
        (b"Pepperstone trader identity unverified", "broker_identity_unverified"),
        (b"contract instrument mismatch", "contract_id_mismatch"),
        (b"read-only session unverified", "connection_not_readonly"),
        (b"statement timeout", "database_statement_timeout"),
        (b"recorded tick row cap reached", "quote_row_cap"),
    ):
        if text in message:
            return code
    return "read_timeout" if isinstance(exc, subprocess.TimeoutExpired) else "read_failed"


def phases(folder, account, day, read, now, sleep):
    times = plan(day)
    op = opening(day)
    folder.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (folder / ".capture.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        for phase, due in times.items():
            path = folder / ("recorded.json" if phase == "export" else "capture-" + phase + ".json")
            if path.exists():
                continue
            while due > now():
                sleep(max(0, min(30, (due - now()) / 1000)))
            started = now()
            deadline = {
                "start": op - 24 * MIN,
                "prepare": op - 10 * MIN,
                "ready": op - 10 * MIN,
                "entry": op + 5000,
            }.get(phase)
            if deadline is not None and started >= deadline:
                evidence = {"error": "phase_deadline_missed"}
            else:
                try:
                    evidence = read(phase, account, op)
                except (subprocess.SubprocessError, ValueError, OSError) as exc:
                    # Do not copy connection strings or database diagnostics into the report.
                    if phase == "export":
                        raise RuntimeError(
                            "recorded quote export failed; it can be retried"
                        ) from exc
                    evidence = {"error": failure_code(exc)}
            completed = now()
            evidence.update(phase=phase, due_ms=due, started_ms=started, completed_ms=completed)
            if deadline is not None and completed > deadline and "error" not in evidence:
                evidence["error"] = "phase_completed_late"
            publish(path, evidence)


def receipt(folder, account, day):
    def read(phase):
        path = folder / ("capture-" + phase + ".json")
        return json.loads(path.read_bytes()) if path.exists() else {}

    snapshots = {p: read(p) for p in ("start", "prepare", "ready", "entry")}
    if not any(snapshots.values()):
        return None
    op = opening(day)
    first = next((v for v in snapshots.values() if "instrument" in v), {})
    identity = {k: first.get(k) for k in IDENTITY}
    for v in snapshots.values():
        if "instrument" in v and any(v.get(k) != identity[k] for k in IDENTITY):
            raise ValueError("capture identity changed between phases")
    if first and (
        identity["account"] != account
        or identity["environment"] != RULE["accounts"][str(account)]
        or identity["session_open_ms"] != op
        or identity["venue"] != "Pepperstone"
        or identity["symbol"] != "JPN225"
    ):
        raise ValueError("capture receipt identity mismatch")
    prep, ready, entry = [snapshots[k] for k in ("prepare", "ready", "entry")]
    prepared = (
        not prep.get("error")
        and op - 20 * MIN
        <= prep.get("started_ms", -1)
        <= prep.get("completed_ms", -1)
        <= op - 10 * MIN
    )
    on_time = (
        prepared
        and not ready.get("error")
        and prep["completed_ms"]
        <= ready.get("started_ms", -1)
        <= ready.get("completed_ms", -1)
        <= op - 10 * MIN
        and ready.get("started_ms", -1) >= op - 10 * MIN - 5000
    )
    contract = ready.get("contract", {})
    bid, ask = ready.get("bid"), ready.get("ask")
    fresh = bool(
        bid
        and ask
        and all(
            type(px) is int
            and px > 0
            and type(t) is int
            and 0 <= ready.get("completed_ms", -1) - t <= RULE["max_side_age_ms"]
            for px, t in (bid, ask)
        )
    )
    spread = (ask[0] - bid[0]) / 100000 if fresh else None
    prep_receipt = {
        "started_ms": prep.get("started_ms", -1),
        "completed_ms": prep.get("completed_ms", -1),
        "check_at_ms": op - 10 * MIN if on_time else -1,
        "observed_ready_ms": ready.get("completed_ms"),
        "contract": contract,
        "clock_ok": on_time and prep.get("clock_ok") is True and ready.get("clock_ok") is True,
        "broker_open_intervals_ms": ready.get("broker_open_intervals_ms", []),
        "broker_short_intervals_ms": ready.get("broker_short_intervals_ms", []),
        "broker_schedule_verified": on_time and "broker_open_intervals_ms" in ready,
        "contract_verified": on_time
        and contract == prep.get("contract")
        and type(contract.get("digits")) is int
        and all(
            type(contract.get(k)) is int and contract[k] > 0
            for k in ("lot_size", "min_volume", "step_volume")
        ),
        "quote_fresh": on_time and fresh,
        "observed_spread_points": spread,
        "spread_ok": False if spread is not None and spread < 0 else None,
        "fee_schedule_rate": ready.get("commission_rate"),
        "fees_verified": None,
        "spread_median_points_and_samples": prep.get("spread_median_points_and_samples"),
    }
    result = dict(
        identity,
        preparation=prep_receipt,
        phase_errors={
            p: v.get("error", "missing") for p, v in snapshots.items() if not v or "error" in v
        },
    )
    if (
        not entry
        or entry.get("error")
        or not op <= entry.get("started_ms", -1) <= entry.get("completed_ms", -1) < op + 5000
    ):
        return result
    at = entry["completed_ms"]
    book = entry.get("book") or {}
    limit = RULE["max_side_age_ms"]

    def current(t):
        return type(t) is int and 0 <= at - t <= limit

    book_ok = (
        book.get("complete") is True and book.get("stable") is True and current(book.get("at_ms"))
    )
    scope = [(entry["started_ms"] + limit)]
    if book_ok:
        scope.append(book["at_ms"] + limit)
    rights_ms = entry.get("permissions_read_ms")
    if current(rights_ms):
        scope.append(rights_ms + limit)
    result["entry"] = {
        "asof_ms": at,
        "valid_until_ms": min(scope),
        "unpaused": entry.get("unpaused"),
        "permissions_ok": (
            entry["access_rights"] == 0
            if current(rights_ms) and entry.get("access_rights") is not None
            else None
        ),
        "no_open_position": True if book_ok and book.get("positions") == 0 else None,
        "no_pending_order": True if book_ok and book.get("orders") == 0 else None,
        "no_uncertain_order": False if entry.get("unresolved_for_instrument", 0) > 0 else None,
        "approved_open_risk_pct": entry.get("approved_open_risk_pct"),
        "current_margin_pct": book.get("margin_pct") if book_ok else None,
        "used_margin_cash": book.get("used_margin") if book_ok else None,
        "broker_open": any(a <= at < b for a, b in prep_receipt["broker_open_intervals_ms"])
        if on_time
        else None,
    }
    result["entry"]["entry_clock_ok"] = entry.get("clock_ok")
    result["entry"]["broker_short_open"] = entry.get("broker_sell_open")
    if entry.get("broker_buy_open") is not True:
        result["entry"]["broker_open"] = entry.get("broker_buy_open")
    return result


def combine_receipts(capture, independent):
    """Apply dated observations without backdating a refusal or extending either source's TTL."""
    if not independent:
        return capture
    for key in IDENTITY:
        if key in independent and capture[key] is not None and independent[key] != capture[key]:
            raise ValueError("independent receipt disagrees with capture identity")
    prep = independent.get("preparation", {}).copy()
    for key, value in capture["preparation"].items():
        if value is not None:
            if key == "contract" and key in prep and prep[key] != value:
                raise ValueError("captured and independent contracts disagree")
            prep[key] = value
    result = dict(independent, preparation=prep)
    obs = capture.get("entry")
    if not obs:
        return result
    snapshots = []
    for book in independent.get("entry_snapshots", [independent.get("entry", {})]):
        start, expiry = book.get("asof_ms"), book.get("valid_until_ms")
        if type(start) is not int or type(expiry) is not int:
            continue
        expiry = min(expiry, start + RULE["max_side_age_ms"])
        if expiry < obs["asof_ms"] or start > obs["valid_until_ms"]:
            snapshots.append(book)
            continue
        if start < obs["asof_ms"]:
            snapshots.append(dict(book, valid_until_ms=obs["asof_ms"] - 1))
        merged = dict(
            book,
            asof_ms=max(start, obs["asof_ms"]),
            valid_until_ms=min(expiry, obs["valid_until_ms"]),
        )
        for key in (
            "broker_open",
            "broker_short_open",
            "entry_clock_ok",
            "permissions_ok",
            "unpaused",
            "no_uncertain_order",
        ):
            if obs.get(key) is False:
                merged[key] = False
        cap = obs.get("approved_open_risk_pct")
        if isinstance(cap, (int, float)) and isinstance(
            book.get("approved_open_risk_pct"), (int, float)
        ):
            merged["approved_open_risk_pct"] = min(book["approved_open_risk_pct"], cap)
        snapshots.append(merged)
    return dict(result, entry_snapshots=snapshots)


class IncompleteRecording(ValueError):
    pass


def recorded_tape(doc, account, day, digest):
    op = opening(day)
    lo, hi = op - 25 * MIN, op + 150 * MIN
    if (
        doc.get("source") != "jiaoyi.ticks"
        or doc.get("venue") != "Pepperstone"
        or doc.get("symbol") != "JPN225"
        or doc.get("environment") != RULE["accounts"][str(account)]
        or doc.get("account") != account
        or type(doc.get("instrument")) is not int
        or doc["instrument"] <= 0
        or doc.get("session_open_ms") != op
        or doc.get("from_ms") != lo
        or doc.get("to_ms") != hi
    ):
        raise ValueError("incompatible recorded quote export")
    rows = doc["rows"]
    session = doc.get("recorder_session")
    if not session or doc.get("interrupted") is not False:
        raise IncompleteRecording("recorder_start_missing_or_interrupted")
    if (
        not rows
        or doc.get("subscribed_before") is not True
        or doc.get("recorder_after") is not True
    ):
        raise IncompleteRecording("recorder_boundary_witness_missing")
    bids, quotes = defaultdict(list), []
    sides = [None, None]
    side_watermark = [-1, -1]
    prev_seq, prev_arrival = -1, -1
    quality = {"clock_fault_updates": 0, "out_of_order_side_updates": 0}
    usable_clock = False
    for arrival, source, sid, seq, bid, ask in rows:
        if type(arrival) is not int or not lo - 10000 <= arrival < hi + 10000:
            raise ValueError("recorded quote outside capture bounds")
        if sid != session or type(seq) is not int or seq <= prev_seq or arrival < prev_arrival:
            raise IncompleteRecording("recorder_identity_or_sequence_gap")
        prev_seq, prev_arrival = seq, arrival
        if type(source) is not int or source > arrival or source <= 0:
            quality["clock_fault_updates"] += 1
            for i, price in enumerate((bid, ask)):
                if price is not None:
                    sides[i] = None
                    side_watermark[i] = arrival
            if bid is not None and lo <= arrival < op:
                bids[(arrival - op) // MIN].append((arrival, None))
            continue
        usable_clock |= lo <= arrival < hi
        changed = False
        for i, price in enumerate((bid, ask)):
            if price is None:
                continue
            if source < side_watermark[i]:
                quality["out_of_order_side_updates"] += 1
                continue
            side_watermark[i] = source
            sides[i] = (source, price / 100000) if type(price) is int and price > 0 else None
            changed = True
        if bid is not None and lo <= source < op and arrival < op:
            # Historical minute membership uses the broker clock; the decision uses only received data.
            valid = type(bid) is int and bid > 0 and arrival - source <= RULE["max_side_age_ms"]
            crossed = (
                valid
                and sides[1]
                and sides[1][0] <= source
                and arrival - sides[1][0] <= RULE["max_side_age_ms"]
                and bid / 100000 > sides[1][1]
            )
            bids[(source - op) // MIN].append(
                (source, bid / 100000 if valid and not crossed else None)
            )
        if changed and lo <= arrival < hi and all(sides):
            (bt, bp), (at, ap) = sides
            if ap >= bp and arrival - min(bt, at) <= RULE["max_side_age_ms"]:
                quotes.append(Quote(arrival, bp, ap, bt, at))
    if not usable_clock:
        raise IncompleteRecording("broker_timestamp_unavailable")
    for observations in bids.values():
        observations.sort(key=lambda event: event[0])
    return Tape(lo, hi, doc["instrument"], doc.get("contract", {}), bids, quotes, digest, quality)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--date", type=date.fromisoformat, required=True)
    parser.add_argument("--account", type=int, choices=(43002148, 46130058), required=True)
    parser.add_argument("--inputs", type=Path)
    parser.add_argument("--reader", type=Path)
    parser.add_argument("--plan", action="store_true")
    args = parser.parse_args()
    schedule = plan(args.date)
    if args.plan:
        for phase, ms in schedule.items():
            print(phase, datetime.fromtimestamp(ms / 1000, TOKYO).isoformat())
        return
    if not args.inputs or not args.reader:
        parser.error("capture requires --inputs and the compiled --reader")

    def read(phase, account, op):
        proc = subprocess.run(
            [str(args.reader.resolve()), phase, str(account), str(op)],
            check=True,
            capture_output=True,
            timeout=45,
        )
        return json.loads(proc.stdout)

    os.umask(0o077)
    phases(
        args.inputs / str(args.account) / str(args.date),
        args.account,
        args.date,
        read,
        lambda: time.time_ns() // 1_000_000,
        time.sleep,
    )


if __name__ == "__main__":
    main()
