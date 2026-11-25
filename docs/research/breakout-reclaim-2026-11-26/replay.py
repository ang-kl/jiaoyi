#!/usr/bin/env python3
"""Causal, single-venue bid/ask event study. Only the Python standard library is required."""
import argparse
import csv
import gzip
import json
import math
from collections import Counter, deque
from dataclasses import dataclass, field
from decimal import Decimal, InvalidOperation
from datetime import datetime, timezone
from pathlib import Path

SECOND = 1_000_000
MINUTE = 60 * SECOND
MAX_GAP = 10 * SECOND
HOLD = 2 * SECOND
LIFETIME = MINUTE
HORIZON = 5 * MINUTE
FIELDS = (
    "symbol", "edge", "pattern", "side", "level", "buffer", "breach_utc",
    "signal_utc", "entry_utc", "entry_price", "exit_utc", "exit_price", "status",
    "midpoint_bps", "spread_inclusive_bps", "net_bps",
)
EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)


def timestamp(value):
    parsed = datetime.fromisoformat(value.strip().replace("Z", "+00:00"))
    if parsed.utcoffset() is None:
        raise ValueError("timestamps must include a UTC offset")
    delta = parsed - EPOCH
    return (delta.days * 86400 + delta.seconds) * SECOND + delta.microseconds


def iso(stamp):
    return datetime.fromtimestamp(stamp // SECOND, timezone.utc).replace(
        microsecond=stamp % SECOND
    ).isoformat().replace("+00:00", "Z")


@dataclass
class Quote:
    t: int
    bid: Decimal
    ask: Decimal

    @property
    def mid(self):
        return (self.bid + self.ask) / 2


@dataclass
class Arm:
    edge: str
    level: Decimal
    buffer: Decimal
    breach: int
    since: dict = field(default_factory=dict)
    fired: set = field(default_factory=set)


class Replay:
    def __init__(self, symbol, start, end, costs):
        self.symbol, self.start, self.end, self.costs = symbol, start, end, costs
        self.previous = None
        self.bars = deque(maxlen=15)
        self.minute = None
        self.full_bar = False
        self.low = self.high = None
        self.levels = {}
        self.arms = []
        self.seen = set()
        self.pending = []
        self.open = []
        self.rows = []
        self.counts = Counter()

    def advance_bar(self, quote, gap):
        minute = quote.t // MINUTE
        if gap:
            self.bars.clear()
            self.arms.clear()
        if minute != self.minute or gap:
            if self.full_bar and not gap:
                self.bars.append((self.low, self.high))
            if len(self.bars) == 15:
                self.levels = {"low": min(x[0] for x in self.bars),
                               "high": max(x[1] for x in self.bars)}
            else:
                self.levels = {}
            self.full_bar = (self.previous is not None and not gap) or quote.t % MINUTE == 0
            self.minute = minute
            self.low = self.high = quote.mid
            self.seen.clear()
        else:
            self.low = min(self.low, quote.mid)
            self.high = max(self.high, quote.mid)

    def process_orders(self, q, gap):
        for row in self.pending:
            if gap or q.t >= self.end:
                row["status"] = "censored_entry_gap" if gap else "censored_entry_window"
                continue
            row["entry_utc"] = iso(q.t)
            row["entry_price"] = q.ask if row["side"] == "buy" else q.bid
            row["status"] = "awaiting_exit"
            self.open.append((q.t + HORIZON, q.mid, row))
        self.pending.clear()
        carry = []
        for due, entry_mid, row in self.open:
            if q.t < due:
                carry.append((due, entry_mid, row))
                continue
            # A fixed-horizon return only requires complete quotes at its two endpoints.
            if q.t - due > MAX_GAP or (gap and self.previous.t < due):
                row["status"] = "censored_exit_gap"
                continue
            sign = 1 if row["side"] == "buy" else -1
            exit_price = q.bid if sign == 1 else q.ask
            entry = row["entry_price"]
            row.update(exit_utc=iso(q.t), exit_price=exit_price, status="completed",
                       midpoint_bps=float(sign * (q.mid / entry_mid - 1) * 10000),
                       spread_inclusive_bps=float(sign * (exit_price / entry - 1) * 10000))
            row["net_bps"] = row["spread_inclusive_bps"] - self.costs
        self.open = carry

    def arm_crossings(self, q):
        if not self.levels or self.previous is None:
            return
        for edge, level in self.levels.items():
            if edge == "low":
                crossed = self.previous.ask >= level > q.ask
            else:
                crossed = self.previous.bid <= level < q.bid
            if not crossed or edge in self.seen:
                continue
            self.seen.add(edge)
            if any(a.edge == edge and a.level == level for a in self.arms):
                continue
            spread = q.ask - q.bid
            self.arms.append(Arm(edge, level, spread if spread > 0 else q.mid / 10000, q.t))
            if self.start <= q.t < self.end:
                self.counts["breaches_" + edge] += 1

    def evaluate(self, q):
        for arm in self.arms:
            low = arm.edge == "low"
            for pattern in ("continuation", "reclaim"):
                if pattern in arm.fired:
                    continue
                buy = (low and pattern == "reclaim") or (not low and pattern == "continuation")
                held = q.bid > arm.level + arm.buffer if buy else q.ask < arm.level - arm.buffer
                if not held:
                    arm.since.pop(pattern, None)
                    continue
                if q.t - arm.since.setdefault(pattern, q.t) < HOLD:
                    continue
                arm.fired.add(pattern)
                if self.start <= q.t < self.end:
                    row = dict(symbol=self.symbol, edge=arm.edge, pattern=pattern,
                               side="buy" if buy else "sell", level=arm.level, buffer=arm.buffer,
                               breach_utc=iso(arm.breach), signal_utc=iso(q.t),
                               status="awaiting_entry")
                    self.rows.append(row)
                    self.pending.append(row)

    def observe(self, q):
        gap = self.previous is not None and q.t - self.previous.t > MAX_GAP
        window = self.start <= q.t < self.end
        if gap and window:
            self.counts["gaps_over_10s"] += 1
        self.process_orders(q, gap)
        self.advance_bar(q, gap)
        if window:
            self.counts["quotes_in_window"] += 1
            if self.levels:
                self.counts["quotes_with_valid_lookback"] += 1
        if q.t < self.end:
            self.arms = [arm for arm in self.arms if q.t - arm.breach < LIFETIME]
            self.arm_crossings(q)
            self.evaluate(q)
        self.previous = q

    def finish(self):
        for row in self.pending:
            row["status"] = "censored_entry_end_of_data"
        for _, _, row in self.open:
            row["status"] = "censored_exit_end_of_data"
        return {
            **{key: self.counts[key] for key in ("quotes_in_window", "quotes_with_valid_lookback",
                "gaps_over_10s", "breaches_low", "breaches_high", "same_time_rows_collapsed",
                "same_time_changed_quotes")},
            "signals": len(self.rows), "outcomes": dict(Counter(r["status"] for r in self.rows)),
        }


def run(source, start, end, slippage, fee):
    engines = {}
    held = {}
    for lineno, record in enumerate(csv.DictReader(source), start=2):
        try:
            symbol = record["symbol"].strip()
            quote = Quote(timestamp(record["timestamp"]), Decimal(record["bid"]), Decimal(record["ask"]))
            if not symbol or not (quote.bid.is_finite() and quote.ask.is_finite() and 0 < quote.bid <= quote.ask):
                raise ValueError("expected a nonempty symbol and finite, positive, uncrossed prices")
            if symbol not in engines:
                engines[symbol] = Replay(symbol, start, end, 2 * (slippage + fee))
            prior = held.get(symbol)
            if prior:
                if quote.t < prior.t:
                    raise ValueError("timestamps out of order for " + symbol)
                if quote.t == prior.t:
                    if start <= quote.t < end:
                        engines[symbol].counts["same_time_rows_collapsed"] += 1
                        if (quote.bid, quote.ask) != (prior.bid, prior.ask):
                            engines[symbol].counts["same_time_changed_quotes"] += 1
                else:
                    engines[symbol].observe(prior)
            held[symbol] = quote
        except (KeyError, ValueError, AttributeError, OverflowError, InvalidOperation) as exc:
            raise ValueError(f"input row {lineno}: {exc}") from exc
    for symbol, quote in held.items():
        engines[symbol].observe(quote)
    summary = {s: e.finish() for s, e in engines.items()}
    rows = sorted((r for e in engines.values() for r in e.rows),
                  key=lambda r: (timestamp(r["signal_utc"]), r["symbol"], r["pattern"]))
    return rows, summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=Path, help="CSV[.gz]: symbol,timestamp,bid,ask. Sort within each symbol. Separate feeds.")
    parser.add_argument("--start", required=True, type=timestamp)
    parser.add_argument("--end", required=True, type=timestamp)
    parser.add_argument("--ledger", required=True, type=Path)
    parser.add_argument("--summary", required=True, type=Path)
    parser.add_argument("--slippage-bps", type=float, default=0, help="per side, additive")
    parser.add_argument("--fee-bps", type=float, default=0, help="per side, additive")
    args = parser.parse_args()
    if args.end <= args.start or not all(math.isfinite(n) and n >= 0 for n in (args.slippage_bps, args.fee_bps)):
        parser.error("end must follow start and costs must be finite and nonnegative")
    opener = gzip.open if args.input.suffix == ".gz" else open
    with opener(args.input, "rt", newline="", encoding="utf-8-sig") as f:
        rows, summary = run(f, args.start, args.end, args.slippage_bps, args.fee_bps)
    with args.ledger.open("w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=FIELDS)
        writer.writeheader()
        writer.writerows(rows)
    args.summary.write_text(json.dumps({
        "start_utc": iso(args.start), "end_utc_exclusive": iso(args.end),
        "slippage_bps_per_side": args.slippage_bps, "fee_bps_per_side": args.fee_bps,
        "symbols": summary,
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
