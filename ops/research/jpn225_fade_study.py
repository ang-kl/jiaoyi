"""Run the frozen JPX calendar, replay each account separately, and summarize local receipts."""

import argparse
import csv
import hashlib
import json
import sqlite3
import statistics
from collections import Counter
from datetime import UTC, date, datetime
from itertools import groupby
from pathlib import Path
from zipfile import ZipFile

from jpn225_fade import (
    MIN,
    PROTOCOL,
    ROOT,
    RULE,
    TOKYO,
    instant,
    opening,
    rebuild,
    sessions,
    simulate,
    tape,
)
from jpn225_fade_capture import (
    IncompleteRecording,
    combine_receipts,
    recorded_tape,
)
from jpn225_fade_capture import (
    receipt as capture_receipt,
)

KNOWN_SKIPS = {
    "broker_short_unavailable",
    "flat_signal",
    "entry_window_expired",
    "spread_limit",
    "roundtrip_cost_limit",
    "planned_loss_above_approved_budget",
    "no_pending_order",
    "no_open_position",
    "no_uncertain_order",
    "unpaused",
    "permissions_ok",
    "broker_open",
    "margin_below_250_pct",
    "open_risk_budget_exceeded",
    "margin_ok",
    "cost_ok",
    "risk_ok",
}
ARCHIVE = ROOT / "docs/Jiaoyi_Fresh_Market_Data_2026-11-05.zip"
KNOWN_DAY = date(2026, 11, 5)


def digest(b):
    return hashlib.sha256(b).hexdigest()


def utc(ms):
    return datetime.fromtimestamp(ms / 1000, UTC).isoformat()


def dump(obj):
    return json.dumps(obj, allow_nan=False, sort_keys=True, indent=2) + "\n"


def load_day(inputs, account, day):
    folder = inputs / str(account) / str(day) if inputs else None
    raw = receipt = None
    if folder and (folder / "receipts.json").is_file():
        receipt = json.loads((folder / "receipts.json").read_text())
    capture = capture_receipt(folder, account, day) if folder else None
    if capture:
        receipt = combine_receipts(capture, receipt)
    sources = [
        n
        for n in ("recorded.json", "store.json", "market.json")
        if folder and (folder / n).exists()
    ]
    if len(sources) > 1:
        raise ValueError("ambiguous quote source")
    if sources == ["recorded.json"]:
        raw = (folder / sources[0]).read_bytes()
        try:
            data = recorded_tape(json.loads(raw), account, day, digest(raw))
        except IncompleteRecording as err:
            receipt = dict(receipt or {}, recording_gap=str(err))
            data = None
    elif folder and (folder / "store.json").is_file():
        raw = (folder / "store.json").read_bytes()
        if not raw.strip():
            raise ValueError("empty SQL export; verify date, account and instrument")
        doc = json.loads(raw)
        op = opening(day)
        if (
            doc.get("source") != "jiaoyi.ticks_history"
            or doc.get("symbol") != "JPN225"
            or doc.get("account") != account
            or doc.get("environment") != RULE["accounts"][str(account)]
            or type(doc.get("instrument")) is not int
            or doc["instrument"] <= 0
            or instant(doc["from"]) != op - 25 * MIN
            or instant(doc["to"]) != op + 150 * MIN
        ):
            raise ValueError("incompatible SQL export")
        data = None
        if doc.get("both_downloads_complete") is True:
            contract = (receipt or {}).get("preparation", {}).get("contract", {})
            data = rebuild(
                op - 25 * MIN, op + 150 * MIN, doc["instrument"], contract, doc, op, digest(raw)
            )
    else:
        if folder and (folder / "market.json").is_file():
            raw = (folder / "market.json").read_bytes()
        elif day == KNOWN_DAY and account == RULE["archived_account"]:
            with ZipFile(ARCHIVE) as archive:
                raw = archive.read("data/JPN225.json")
            if digest(raw) != RULE["archive_member_sha256"]:
                raise ValueError("archive member changed")
        data = tape(json.loads(raw), account, day) if raw else None
    if (
        day == KNOWN_DAY
        and account == RULE["archived_account"]
        and data
        and data.instrument != RULE["archived_symbol_id"]
    ):
        raise ValueError("archive instrument mismatch")
    return data, receipt, digest(raw) if raw else None


def quote_diagnostic(data, day):
    """Account/book-independent price arithmetic for the known incomplete archive."""
    op = opening(day)
    rows = []
    for name, opts in RULE["scenarios"].items():
        a = next(
            (
                q
                for q in data.quotes
                if op + opts["decision_ms"] + opts["dispatch_ms"] <= q.at < op + 5000
            ),
            None,
        )
        b = next(
            (
                q
                for q in data.quotes
                if op + 30 * MIN + opts["dispatch_ms"] <= q.at < op + 150 * MIN
            ),
            None,
        )
        if not a or not b:
            continue
        bid, ask = a.sides(opts["spread_factor"])
        end_bid, end_ask = b.sides(opts["spread_factor"])
        rows.append(
            {
                "scenario": name,
                "entry_ms": a.at,
                "exit_ms": b.at,
                "entry_bid": bid,
                "entry_ask": ask,
                "exit_bid": end_bid,
                "exit_ask": end_ask,
                "gross_long_points": round(end_bid - ask, 5),
                "gross_short_points": round(bid - end_ask, 5),
                "signed_fade_points": None,
            }
        )
    return rows


def metrics(rows, key="net_points"):
    results = [r[key] for r in rows if r.get(key) is not None]
    n = len(results)
    equity = peak = drawdown = 0
    for value in results:
        equity += value
        peak = max(peak, equity)
        drawdown = max(drawdown, peak - equity)
    return {
        "scheduled": len(rows),
        "entries": sum(r["status"] in ("closed", "unresolved") for r in rows),
        "priced": n,
        "skips": sum(r["status"] == "skipped" for r in rows),
        "unresolved": sum(r["status"] == "unresolved" for r in rows),
        "wins": sum(v > 0 for v in results),
        "losses": sum(v < 0 for v in results),
        "flats": sum(v == 0 for v in results),
        "mean": statistics.mean(results) if n else None,
        "median": statistics.median(results) if n else None,
        "worst": min(results, default=None),
        "closed_trade_max_drawdown": drawdown if n else None,
        "mean_without_best": (sum(results) - max(results)) / (n - 1) if n > 1 else None,
    }


def summarize(rows, prospective_complete=False):
    groups = {}
    for row in rows:
        key = (row["cohort"], row["account"], row["scenario"], row["variant"])
        groups.setdefault(key, []).append(row)
    result = []
    for (cohort, account, scenario, variant), group in groups.items():
        arms = {arm: [r for r in group if r["strategy"] == arm] for arm in ("fade", "buy", "sell")}
        fade = arms["fade"]
        common = set.intersection(
            *[{r["date"] for r in arm if r["status"] == "closed"} for arm in arms.values()]
        )
        paired = {
            label: metrics([r for r in arm if r["date"] in common]) for label, arm in arms.items()
        }
        paired["no_trade"] = {
            "comparable_dates": len(common),
            "net_points_per_session": 0 if common else None,
        }
        base = metrics(fade)
        result.append(
            dict(
                cohort=cohort,
                account=account,
                scenario=scenario,
                variant=variant,
                **base,
                monthly={m: metrics(list(g)) for m, g in groupby(fade, lambda r: r["date"][:7])},
                directions={
                    side: metrics([r for r in fade if r.get("side") == side])
                    for side in ("buy", "sell")
                },
                skip_reasons=dict(
                    Counter(
                        k for r in fade if r["status"] == "skipped" for k in r["reason"].split("|")
                    )
                ),
                complete_signal_minutes=metrics([r for r in fade if r.get("bid_minutes") == 25]),
                matched_dates=sorted(common),
                matched_comparators=paired,
                net_30_target_met=(
                    base["mean"] >= RULE["target_mean_net_points"]
                    if cohort == "prospective"
                    and prospective_complete
                    and base["mean"] is not None
                    and not base["unresolved"]
                    and all(
                        r["status"] == "closed" or set(r["reason"].split("|")) <= KNOWN_SKIPS
                        for r in fade
                    )
                    else None
                ),
                closed_trade_cash=metrics(fade, "net_cash") if variant == "protected" else None,
                approved_account_drawdown_compliance=None,
            )
        )
    return result


def run(out, asof, inputs=None):
    if asof < date.fromisoformat(RULE["frozen_on_sgt"]) or asof > date(2026, 12, 30):
        raise ValueError("as-of outside frozen study")
    now = datetime.now(TOKYO)
    if asof > now.date() or (asof == now.date() and now.hour * 60 + now.minute < 690):
        raise ValueError("as-of must end on a completed Tokyo cash morning")
    out.mkdir(parents=True, exist_ok=True)
    plan_sha = digest(PROTOCOL.read_bytes())
    engine_sha = digest(
        Path(__file__).with_name("jpn225_fade.py").read_bytes() + Path(__file__).read_bytes()
        + Path(__file__).with_name("jpn225_fade_capture.py").read_bytes()
    )
    rows, inventory, diagnostic = [], [], []
    # This database is exclusively local to one immutable research run. A crash rolls
    # back both intent and simulated outcome. No external order side effects exist.
    with sqlite3.connect(out / "research.sqlite") as db:
        db.execute("""CREATE TABLE IF NOT EXISTS sessions(
            cohort TEXT, account INTEGER, day TEXT, scenario TEXT, variant TEXT, strategy TEXT,
            input_hash TEXT NOT NULL, result TEXT,
            PRIMARY KEY(account,day,scenario,variant,strategy))""")
        for cohort, bounds in (
            ("historical", RULE["historical_inventory"]),
            ("prospective", RULE["prospective_evaluation"]),
        ):
            first, end = map(date.fromisoformat, bounds)
            if first > asof:
                continue
            for account in map(int, RULE["accounts"]):
                for day in sessions(first, min(asof, end)):
                    data, receipt, raw_sha = load_day(inputs, account, day)
                    inventory.append(
                        {
                            "date": str(day),
                            "account": account,
                            "cohort": cohort,
                            "raw_sha256": raw_sha,
                            "receipt_sha256": digest(dump(receipt).encode()) if receipt else None,
                            "broker_symbol_id": data.instrument if data else None,
                            "request_start_ms": data.first if data else None,
                            "request_end_ms": data.end if data else None,
                            "fresh_quotes": len(data.quotes) if data else None,
                            "signal_bid_minutes": sum(
                                any(p is not None for _, p in data.bids.get(m, []))
                                for m in range(-25, 0)
                            )
                            if data
                            else None,
                        }
                    )
                    if data and data.recorder_quality is not None:
                        inventory[-1].update(data.recorder_quality)
                    if data and (account, day) == (RULE["archived_account"], KNOWN_DAY):
                        diagnostic = quote_diagnostic(data, day)
                    ih = digest(dump([plan_sha, engine_sha, raw_sha, receipt]).encode())
                    for scenario in RULE["scenarios"]:
                        for variant in ("unit", "protected"):
                            for arm in ("fade", "buy", "sell"):
                                k = (account, str(day), scenario, variant, arm)
                                with db:
                                    db.execute("BEGIN IMMEDIATE")
                                    old = db.execute(
                                        """SELECT input_hash,result FROM sessions WHERE
                                        (account,day,scenario,variant,strategy)=(?,?,?,?,?)""",
                                        k,
                                    ).fetchone()
                                    if old:
                                        if old[0] != ih or old[1] is None:
                                            raise ValueError(
                                                "changed inputs or unresolved intent; use a new research run"
                                            )
                                        row = json.loads(old[1])
                                    else:
                                        db.execute(
                                            "INSERT INTO sessions VALUES(?,?,?,?,?,?,?,NULL)",
                                            (cohort, *k, ih),
                                        )
                                        unresolved = db.execute(
                                            """SELECT 1 FROM sessions WHERE account=? AND day<?
                                            AND scenario=? AND variant=? AND strategy=?
                                            AND json_extract(result,'$.status')='unresolved' LIMIT 1""",
                                            k,
                                        ).fetchone()
                                        row = simulate(
                                            account,
                                            day,
                                            data,
                                            receipt,
                                            scenario,
                                            variant,
                                            arm,
                                            bool(unresolved),
                                        )
                                        if data is None and raw_sha and not (receipt or {}).get("recording_gap"):
                                            row["reason"] = "broker_history_download_incomplete"
                                        row["cohort"] = cohort
                                        db.execute(
                                            """UPDATE sessions SET result=? WHERE
                                            (account,day,scenario,variant,strategy)=(?,?,?,?,?)""",
                                            (dump(row), *k),
                                        )
                                rows.append(row)
    for filename, items in (("ledger.csv", rows), ("coverage.csv", inventory)):
        keys = {key for row in items for key in row}
        if filename == "ledger.csv":
            keys.update(
                (
                    "open_bid_ms",
                    "open_bid",
                    "last_bid_ms",
                    "last_bid",
                    "bid_minutes",
                    "signal_direction",
                    "side",
                    "intent",
                    "size",
                    "size_unit",
                    "entry_fill",
                    "exit_fill",
                    "exit_gap_ms",
                    "gross_executable_points",
                    "commission_points",
                    "slippage_points",
                    "net_points",
                    "net_cash",
                )
            )
            keys.update(
                f"{leg}_quote_{field}"
                for leg in ("entry", "exit")
                for field in ("ms", "bid", "ask", "spread", "bid_age_ms", "ask_age_ms", "delay_ms")
            )
        first = [
            k
            for k in (
                "date",
                "cohort",
                "account",
                "variant",
                "scenario",
                "strategy",
                "status",
                "reason",
            )
            if k in keys
        ]
        fields = first + sorted(keys.difference(first))
        with (out / filename).open("w", newline="") as f:
            writer = csv.DictWriter(f, fields, lineterminator="\n")
            writer.writeheader()
            writer.writerows(items)
    future_start, future_end = map(date.fromisoformat, RULE["prospective_evaluation"])
    dates = list(sessions(future_start, future_end))
    with (out / "prospective-sessions.csv").open("w", newline="") as f:
        writer = csv.writer(f, lineterminator="\n")
        writer.writerow(("tokyo_date", "from_utc_inclusive", "to_utc_exclusive"))
        for d in dates:
            op = opening(d)
            writer.writerow((str(d), utc(op - 25 * MIN), utc(op + 150 * MIN)))
    summary = {
        "as_of_jst": str(asof),
        "prospective_scheduled_per_account": len(dates),
        "prospective_elapsed_per_account": sum(d <= asof for d in dates),
        "protocol_sha256": plan_sha,
        "engine_sha256": engine_sha,
        "accounts_scored_separately": True,
        "archive_execution_diagnostic": diagnostic,
        "scorecards": summarize(rows, asof >= future_end),
    }
    (out / "summary.json").write_text(dump(summary))
    return summary


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--out", type=Path, required=True)
    cli.add_argument("--as-of", type=date.fromisoformat, required=True)
    cli.add_argument(
        "--inputs",
        type=Path,
        help="Optional account/date directories containing dated exports",
    )
    args = cli.parse_args()
    run(args.out, args.as_of, args.inputs)
