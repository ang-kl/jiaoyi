"""Offline Pepperstone JPN225 replay. Prices in index points, clocks in epoch ms."""

import json
import math
from collections import defaultdict
from dataclasses import dataclass
from datetime import datetime, time, timedelta
from pathlib import Path
from zoneinfo import ZoneInfo

from market_collection import validate

ROOT = Path(__file__).resolve().parents[2]
PROTOCOL = ROOT / "docs/research/jpn225-fade/protocol.json"
RULE = json.loads(PROTOCOL.read_text())
TOKYO = ZoneInfo("Asia/Tokyo")
MIN = 60_000


def instant(value):
    t = datetime.fromisoformat(value)
    if t.tzinfo is None:
        raise ValueError("timestamp requires an offset")
    return int(t.timestamp() * 1000)


def opening(day):
    return int(datetime.combine(day, time(9), TOKYO).timestamp() * 1000)


def sessions(first, last):
    if first > last or first.year != RULE["calendar_year"] or last.year != first.year:
        raise ValueError("unsupported JPX calendar")
    while first <= last:
        if first.weekday() < 5 and first.strftime("%m-%d") not in RULE["jpx_closures"]:
            yield first
        first += timedelta(days=1)


@dataclass(frozen=True)
class Quote:
    at: int
    bid: float
    ask: float
    bid_ms: int
    ask_ms: int

    def sides(self, factor):
        extra = (self.ask - self.bid) * (factor - 1) / 2
        return self.bid - extra, self.ask + extra


@dataclass
class Tape:
    first: int
    end: int
    instrument: int
    contract: dict
    bids: dict
    quotes: list
    digest: str
    recorder_quality: dict | None = None


def tape(job, account, day):
    """Consume the repository's digest-checked market_collection format.
    Keep the last timestamp of each actual side, including conflicting updates.
    """
    req = job["request"]
    result = job["result"]
    if (
        req["account"] != account
        or req["symbol"] != RULE["symbol"]
        or result["environment"] != RULE["accounts"][str(account)]
        or result["source"] != "cTrader Open API separate BID/ASK tick history"
        or job["status"] != "complete"
        or not isinstance(result["symbol_id"], int)
    ):
        raise ValueError("incompatible quote source, account or symbol")
    first, end = instant(req["from"]), instant(req["to"])
    op = opening(day)
    if not op - 60 * MIN <= first < end <= op + 24 * 60 * MIN:
        raise ValueError("quote request does not match Tokyo session")
    validate(job, req)
    ticks = result["input"]
    return rebuild(
        first,
        end,
        result["symbol_id"],
        ticks["contract"],
        ticks,
        op,
        result["input_sha256"],
    )


def rebuild(first, end, instrument, contract, ticks, op, source_hash):
    events = defaultdict(lambda: [set(), set()])
    for side, key in enumerate(("bids", "asks")):
        for tick in ticks[key]:
            ts, px = tick["ts_ms"], tick["price_e5"]
            if type(ts) is not int or type(px) is not int:
                raise ValueError("invalid tick encoding")
            if first <= ts < end:
                events[ts][side].add(px)
    minutes = defaultdict(list)
    quotes = []
    last = [None, None]
    for ts, updates in sorted(events.items()):
        for i, values in enumerate(updates):
            if values:
                px = next(iter(values)) / 100_000 if len(values) == 1 and min(values) > 0 else None
                last[i] = (ts, px) if px is not None else None
        if updates[0]:
            bid_value = last[0][1] if last[0] else None
            if (
                bid_value is not None
                and last[1] is not None
                and ts - last[1][0] <= RULE["max_side_age_ms"]
                and last[1][1] < bid_value
            ):
                bid_value = None
            minutes[(ts - op) // MIN].append((ts, bid_value))
        if not all(last):
            continue
        (bt, bid), (at, ask) = last
        if ask >= bid and ts - min(bt, at) <= RULE["max_side_age_ms"]:
            quotes.append(Quote(ts, bid, ask, bt, at))
    return Tape(first, end, instrument, contract, minutes, quotes, source_hash)


def signal(data, op):
    start = data.bids.get(-25, [])
    last = data.bids.get(-1, [])
    a = start[0] if start and data.first <= op - 25 * MIN else (None, None)
    b = last[-1] if last and data.end >= op else (None, None)
    return {
        "open_bid_ms": a[0],
        "open_bid": a[1],
        "last_bid_ms": b[0],
        "last_bid": b[1],
        "bid_minutes": sum(
            any(p is not None for _, p in data.bids.get(n, [])) for n in range(-25, 0)
        ),
    }


def finite(value, low=0):
    return type(value) in (int, float) and math.isfinite(value) and value >= low


def checks(snapshot, names):
    return [
        name if snapshot.get(name) is False else name + "_missing"
        for name in names
        if snapshot.get(name) is not True
    ]


def broker_hours(prep):
    intervals = prep.get("broker_open_intervals_ms")
    if not isinstance(intervals, list) or not intervals:
        return []
    for interval in intervals:
        if (
            not isinstance(interval, (list, tuple))
            or len(interval) != 2
            or not all(type(t) is int for t in interval)
            or interval[0] >= interval[1]
        ):
            return []
    return intervals


def inside(at, hours):
    return any(start <= at < end for start, end in hours)


def admissions(receipt, account, data, op, send):
    """Consume point-in-time research copies of preparation and fresh book decisions."""
    if not receipt:
        return ["preparation_receipt_missing", "entry_account_snapshot_missing"]
    if (
        receipt.get("venue") != "Pepperstone"
        or receipt.get("symbol") != "JPN225"
        or receipt.get("account") != account
        or receipt.get("instrument") != data.instrument
        or receipt.get("session_open_ms") != op
    ):
        return ["receipt_identity_mismatch"]
    prep, book = receipt.get("preparation", {}), receipt.get("entry", {})
    gaps = []
    if not (
        prep.get("check_at_ms") == op - 10 * MIN
        and op - 20 * MIN
        <= prep.get("started_ms", -1)
        <= prep.get("completed_ms", -1)
        <= op - 10 * MIN
    ):
        gaps.append("preparation_missing_or_late")
    gaps += checks(
        prep,
        (
            "clock_ok",
            "broker_schedule_verified",
            "contract_verified",
            "fees_verified",
            "quote_fresh",
            "spread_ok",
        ),
    )
    if "entry_clock_ok" in book and book["entry_clock_ok"] is not True:
        gaps.append("entry_clock_unverified")
    contract = prep.get("contract", {})
    if (
        not isinstance(contract, dict)
        or type(contract.get("digits")) is not int
        or not 0 <= contract["digits"] <= 5
        or not all(
            type(contract.get(k)) is int and contract[k] > 0
            for k in ("lot_size", "min_volume", "step_volume")
        )
        or any(
            k in data.contract and data.contract[k] != contract.get(k)
            for k in ("lot_size", "min_volume", "step_volume", "digits")
        )
    ):
        gaps.append("contract_size_missing_or_mismatched")
    if not (
        op <= book.get("asof_ms", -1) <= send <= book.get("valid_until_ms", -1)
        and send - book["asof_ms"] <= RULE["max_side_age_ms"]
    ):
        gaps.append("entry_snapshot_missing_or_stale")
    gaps += checks(
        book,
        (
            "broker_open",
            "permissions_ok",
            "unpaused",
            "risk_ok",
            "margin_ok",
            "no_open_position",
            "no_pending_order",
            "no_uncertain_order",
            "cost_ok",
        ),
    )
    for field in ("current_margin_pct", "projected_margin_pct", "stressed_margin_pct"):
        if (
            field == "current_margin_pct"
            and book.get("used_margin_cash") == 0
            and book.get(field) is None
        ):
            continue
        if not finite(book.get(field)):
            gaps.append(field + "_missing")
        elif book[field] < 250:
            gaps.append("margin_below_250_pct")
    after, cap = book.get("projected_open_risk_pct"), book.get("approved_open_risk_pct")
    if not finite(after) or not finite(cap) or cap == 0:
        gaps.append("open_risk_budget_missing")
    elif after > min(cap, 5 if account == 43002148 else 3):
        gaps.append("open_risk_budget_exceeded")
    if account == 43002148 and (
        type(book.get("occupied_s3_slots")) is not int or not 0 <= book["occupied_s3_slots"] < 2
    ):
        gaps.append("live_slots_full_or_unknown")
    if not inside(op, broker_hours(prep)):
        gaps.append("broker_session_closed_or_unknown")
    for key in (
        "commission_rt_points",
        "slippage_bps_side",
        "max_spread_points",
        "max_roundtrip_cost_points",
    ):
        if not finite(book.get(key)) or (key == "max_spread_points" and book[key] == 0):
            gaps.append("invalid_" + key)
    return gaps


def protection(receipt, data, side, send):
    """Accept only a causal existing sizing/attached-bracket decision for this fade."""
    p = receipt.get("protection_by_side", {}).get(side, {})
    if not p or p.get("registered_for") != RULE["revision"]:
        return None, "compatible_protection_missing"
    if (
        not p.get("policy_ref")
        or p.get("bracket_supported") is not True
        or p.get("exit_model") != "fixed_stop_target_time"
        or not 0 <= send - p.get("asof_ms", -1) <= RULE["max_side_age_ms"]
    ):
        return None, "protection_policy_unsupported_or_stale"
    sized = p.get("sizing", {})
    size = sized.get("volume")
    mode = (
        {"live_broker_minimum"}
        if receipt["account"] == 43002148
        else {"risk_pct", "demo_broker_minimum_capped"}
    )
    if (
        sized.get("mode") not in mode
        or not finite(sized.get("risk"))
        or not finite(sized.get("max_risk"))
        or not 0 < sized["risk"] <= sized["max_risk"]
    ):
        return None, "missing_or_inconsistent_jiaoyi_sizing"

    if (
        type(size) is not int
        or not finite(data.contract.get("min_volume"), 1)
        or not finite(data.contract.get("step_volume"), 1)
        or size < data.contract["min_volume"]
        or (receipt["account"] == 43002148 and size != data.contract["min_volume"])
        or (
            data.contract.get("max_volume") is not None
            and (not finite(data.contract["max_volume"], 1) or size > data.contract["max_volume"])
        )
        or (size - data.contract["min_volume"]) % data.contract["step_volume"]
        or not all(
            finite(p.get(k)) and p[k] > 0
            for k in (
                "stop_points",
                "target_points",
                "account_cash_per_point",
                "approved_loss_cash",
            )
        )
    ):
        return None, "invalid_registered_size_or_protection"
    return p, None


def quote_fields(q, at, factor, prefix):
    bid, ask = q.sides(factor)
    return {
        prefix + "_ms": q.at,
        prefix + "_bid": bid,
        prefix + "_ask": ask,
        prefix + "_spread": round(ask - bid, 8),
        prefix + "_bid_age_ms": q.at - q.bid_ms,
        prefix + "_ask_age_ms": q.at - q.ask_ms,
        prefix + "_delay_ms": q.at - at,
    }


def simulate(
    account,
    day,
    data,
    receipt,
    scenario,
    variant="unit",
    strategy="fade",
    prior_exposure=False,
):
    op = opening(day)
    opts = RULE["scenarios"][scenario]
    ready = op + opts["decision_ms"] + opts["dispatch_ms"]
    exit_at = op + 30 * MIN
    row = {
        "date": str(day),
        "account": account,
        "symbol": "JPN225",
        "scenario": scenario,
        "variant": variant,
        "strategy": strategy,
        "status": "skipped",
        "intent": None,
        "net_points": None,
    }
    if not data:
        return dict(
            row,
            reason=(receipt or {}).get("recording_gap", "no_broker_export"),
            prior_unresolved=prior_exposure,
        )
    row.update(signal(data, op), instrument=data.instrument, quote_digest=data.digest)
    if receipt and "entry_snapshots" in receipt:
        eligible = [b for b in receipt["entry_snapshots"] if op <= b["asof_ms"] <= ready]
        receipt = dict(receipt, entry=max(eligible, key=lambda b: b["asof_ms"], default={}))
    missing = admissions(receipt, account, data, op, ready)
    for field in ("open_bid", "last_bid"):
        if row[field] is None:
            missing.append("missing_0835_bid" if field == "open_bid" else "missing_0859_bid")
    if prior_exposure:
        missing.append("prior_unresolved_exposure")
    if row["open_bid"] is not None and row["last_bid"] is not None:
        delta = row["last_bid"] - row["open_bid"]
        row["signal_direction"] = "sell" if delta > 0 else "buy" if delta < 0 else "flat"
    if missing:
        return dict(row, reason="|".join(dict.fromkeys(missing)))
    delta = row["last_bid"] - row["open_bid"]
    if delta == 0:
        return dict(row, reason="flat_signal")
    side = ("sell" if delta > 0 else "buy") if strategy == "fade" else strategy
    prep = receipt["preparation"]
    book = receipt["entry"]
    if side == "sell" and "broker_short_open" in book and book["broker_short_open"] is not True:
        return dict(row, reason="broker_short_unavailable")
    if (
        side == "sell"
        and "broker_short_intervals_ms" in prep
        and not inside(ready, prep["broker_short_intervals_ms"])
    ):
        return dict(row, reason="broker_short_unavailable")
    row["side"] = side
    plan = None
    if variant == "protected":
        plan, reason = protection(receipt, data, side, ready)
        if reason:
            return dict(row, reason=reason)
    # Each independent scenario has an immutable session intent in the local ledger.
    row["intent"] = f"{account}:JPN225:{day}"
    hours = broker_hours(receipt["preparation"])
    first = next(
        (
            q
            for q in data.quotes
            if ready <= q.at < op + RULE["entry_window_ms"]
            and inside(q.at, hours)
            and (
                side != "sell"
                or "broker_short_intervals_ms" not in prep
                or inside(q.at, prep["broker_short_intervals_ms"])
            )
        ),
        None,
    )
    if not first:
        return dict(
            row,
            reason="entry_window_expired"
            if data.end >= op + RULE["entry_window_ms"]
            else "entry_tape_incomplete",
        )
    factor = opts["spread_factor"]
    row.update(quote_fields(first, op, factor, "entry_quote"))
    book = receipt["entry"]
    if first.at > book["valid_until_ms"] or first.at - book["asof_ms"] > RULE["max_side_age_ms"]:
        return dict(row, reason="entry_snapshot_expired_at_quote")
    if row["entry_quote_spread"] > book["max_spread_points"]:
        return dict(row, reason="spread_limit")
    bid, ask = first.sides(factor)
    sign = 1 if side == "buy" else -1
    entry = ask if sign == 1 else bid
    slip = book["slippage_bps_side"] * opts["slippage_factor"] / 10000
    estimated_cost = (ask - bid) + book["commission_rt_points"] + 2 * entry * slip
    if estimated_cost > book["max_roundtrip_cost_points"]:
        return dict(row, reason="roundtrip_cost_limit")
    entry_fill = entry * (1 + sign * slip)
    if plan:
        risk = (plan["stop_points"] + book["commission_rt_points"] + 2 * entry * slip) * plan[
            "account_cash_per_point"
        ]
        if risk > min(plan["approved_loss_cash"], plan["sizing"]["max_risk"]):
            return dict(row, reason="planned_loss_above_approved_budget")
    row.update(
        entry_fill=entry_fill,
        size=1 if not plan else plan["sizing"]["volume"],
        size_unit="research_unit" if not plan else "native_cent_units",
        policy_ref=plan["policy_ref"] if plan else None,
        status="unresolved",
        reason="no_executable_exit_quote",
        exit_ms=None,
    )
    prev = first.at
    for q in data.quotes:
        if q.at <= first.at:
            continue
        if q.at >= op + 150 * MIN:  # end of Tokyo cash morning
            break
        if not inside(q.at, hours):
            continue
        bid, ask = q.sides(factor)
        px = bid if sign == 1 else ask
        gap = q.at - prev
        prev = q.at
        if plan and gap > RULE["gap_flag_ms"]:
            return dict(row, reason="protection_path_unknown_feed_gap", gap_ms=gap)
        move = sign * (px - entry_fill)
        if plan and move <= -plan["stop_points"]:
            why = "stop"
        elif plan and move >= plan["target_points"]:
            why = "target"
            px = entry_fill + sign * plan["target_points"]
        elif q.at >= exit_at + opts["dispatch_ms"]:
            why = "time"
        else:
            continue
        # Resting take-profit is a limit. Stops and timed market exits incur adverse slippage.
        exit_fill = px if why == "target" else px * (1 - sign * slip)
        net = sign * (exit_fill - entry_fill) - book["commission_rt_points"]
        row.update(quote_fields(q, exit_at, factor, "exit_quote"))
        row.update(
            status="closed",
            reason=why,
            exit_ms=q.at,
            exit_fill=exit_fill,
            exit_gap_ms=gap,
            delayed_over_10s=why == "time" and q.at - exit_at > RULE["gap_flag_ms"],
            gross_executable_points=sign * (px - entry),
            slippage_points=abs(entry_fill - entry) + abs(exit_fill - px),
            commission_points=book["commission_rt_points"],
            net_points=round(net, 8),
            net_cash=round(net * plan["account_cash_per_point"], 8) if plan else None,
        )
        return row
    return row
