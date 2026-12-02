"""Compare cash ORB variants from a predeclared CSV session manifest and raw broker quotes."""

import argparse
import csv
import io
import json
import math
import zipfile
from datetime import datetime

from intraday_exit_review import quotes


def timestamp(value):
    dt = datetime.fromisoformat(value.replace("Z", "+00:00"))
    if dt.utcoffset() is None:
        raise ValueError("session requires timezone")
    return int(dt.timestamp() * 1000)


def crossing(tape, start, end):
    previous, high, low = start, None, None
    for index, (at, bid, ask, oldest) in enumerate(tape):
        if oldest < start:
            continue
        if at >= end:
            return "unknown_feed_gap" if at - previous > 10000 else "no_cross"
        if at < start + 300000:
            if at - previous > 10000:
                return "incomplete_opening_range"
            high = ask if high is None else max(high, ask)
            low = bid if low is None else min(low, bid)
        else:
            if high is None or previous < start + 290000:
                return "incomplete_opening_range"
            if high <= low:
                return "empty_opening_range"
            if bid > high or ask < low:
                if at - previous > 2000:
                    return "cross_after_quote_gap"
                return index, high, low, 1 if bid > high else -1
            if at - previous > 10000:
                return "unknown_feed_gap"
        previous = at
    return "missing_feed" if high is None else "unknown_end_of_data"


def retest(tape, index, sign, edge, end):
    trigger_bar = previous = tape[index][0]
    trigger_bar //= 60000
    bucket, touched = trigger_bar, False
    for i in range(index + 1, len(tape)):
        at, bid, ask, _ = tape[i]
        if at - previous > 10000:
            return "unknown_feed_gap"
        if at >= end:
            return "no_retest"
        if at // 60000 != bucket:
            if bucket > trigger_bar and touched and sign * (last - edge) > 0:
                # The new quote makes the prior minute's close knowable.
                return i - 1, at
            bucket, touched = at // 60000, False
        previous, last = at, bid if sign == 1 else ask
        touched |= sign * (last - edge) <= 0
    return "unknown_end_of_data"


def execute(tape, signal, sign, edge, width, tick, end, close, fee, slip, delay):
    if isinstance(signal, str):
        return {"status": signal}
    i, decision = signal
    _, bid, ask, oldest = tape[i]
    bound = ask if sign == 1 else bid
    risk = ((abs(bound - edge) + (width + 3) // 4 + tick - 1) // tick) * tick
    target = ((3 * (risk // tick) + 1) // 2) * tick
    if bound % tick or min(bound - sign * risk, bound + sign * target) <= 0:
        return {"status": "invalid_order_geometry"}
    if 4 * (ask - bid) > risk or ask - bid + fee + 2 * bound * slip / 10000 >= risk:
        return {"status": "cost_refused"}
    fill = None
    previous = tape[i][0]
    for j in range(i + 1, len(tape)):
        at, bid, ask, _ = tape[j]
        px, entry = (bid, ask) if sign == 1 else (ask, bid)
        if fill is None:
            if at >= min(oldest + 2000, end):
                return {"status": "expired"}
            if at < decision + delay:
                continue
            if sign * (px - edge) <= 0 or sign * (entry - bound) > 0:
                return {"status": "execution_refused"}
            if (
                4 * (ask - bid) > risk
                or max(ask - bid, tape[i][2] - tape[i][1])
                + fee
                + 2 * entry * slip / 10000
                >= risk
            ):
                return {"status": "cost_refused"}
            fill, filled = entry, at
        else:
            if at - previous > 10000:
                return {"status": "unknown_exit_gap", "entry_ms": filled}
            gain = sign * (px - fill)
            if (
                gain <= -risk
                or gain >= target
                or at >= min(decision + 2700000, close - 300000)
            ):
                return {
                    "status": "closed",
                    "entry_ms": filled,
                    "exit_ms": at,
                    "net_r": (min(target, gain) - fee - (fill + px) * slip / 10000)
                    / risk,
                }
        previous = at
    return {
        "status": "unknown_end_of_data",
        "entry_ms": filled if fill is not None else None,
    }


def stressed_quotes(rows, multiplier, tick):
    for at, bid, ask, oldest in quotes(rows):
        extra_ticks = math.ceil((ask - bid) * (multiplier - 1) / tick)
        yield (
            at,
            bid - (extra_ticks // 2) * tick,
            ask + ((extra_ticks + 1) // 2) * tick,
            oldest,
        )


def compare(tape, start, close, digits, fee, slip, delay):
    end = min(start + 5700000, close - 300000)
    cross = crossing(tape, start, end)
    if isinstance(cross, str):
        return {key: {"status": cross} for key in ("first_cross", "retest")}
    i, high, low, sign = cross
    edge = high if sign == 1 else low
    signals = {
        "first_cross": (i, tape[i][0]),
        "retest": retest(tape, i, sign, edge, end),
    }
    return {
        key: execute(
            tape,
            sig,
            sign,
            edge,
            high - low,
            10 ** (5 - digits),
            end,
            close,
            fee,
            slip,
            delay,
        )
        for key, sig in signals.items()
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("archive")
    p.add_argument("manifest", help="CSV with symbol,open,close,digits")
    p.add_argument("--fee-e5", required=True, type=float)
    p.add_argument("--slip-bps", required=True, type=float)
    p.add_argument("--delay-ms", required=True, type=int)
    p.add_argument("--spread", default=1.0, type=float)
    a = p.parse_args()
    if (
        not all(
            math.isfinite(x) and x >= 0
            for x in (a.fee_e5, a.slip_bps, a.delay_ms, a.spread)
        )
        or a.spread < 1
    ):
        p.error("invalid execution assumptions")
    with zipfile.ZipFile(a.archive) as z, open(a.manifest) as sessions:
        seen = set()
        for row in csv.DictReader(sessions):
            symbol, start, close = (
                row["symbol"],
                timestamp(row["open"]),
                timestamp(row["close"]),
            )
            digits = int(row["digits"])
            if (
                not 0 <= digits <= 5
                or close <= start + 600000
                or (symbol, start) in seen
            ):
                raise ValueError("invalid or duplicate session")
            seen.add((symbol, start))
            name = "raw/" + symbol + ".csv"
            tape = []
            if name in z.namelist():
                with z.open(name) as f:
                    tape = [
                        q
                        for q in stressed_quotes(
                            csv.DictReader(io.TextIOWrapper(f)),
                            a.spread,
                            10 ** (5 - digits),
                        )
                        if start <= q[0] < close
                    ]
            print(
                json.dumps(
                    {
                        **row,
                        **compare(
                            tape, start, close, digits, a.fee_e5, a.slip_bps, a.delay_ms
                        ),
                    }
                )
            )


if __name__ == "__main__":
    main()
