"""Paired price-only exit diagnostic on the published 5 November 2026 pilot entries.

Read the original cTrader ZIP and the published reference ledger. Use the original
two-sided quote reconstruction, five-minute control and one-minute stop-close.
The cohort requires a contiguous path from the three prior completed UTC five-minute
bars to the first quote at/after entry + 60 minutes. Exclude gaps longer than ten
seconds even when they occur after a potential early exit.

Freeze a long's floor at each bar open from the lowest bid in the preceding three
bars, ratcheting only up. Mirror with highest asks for shorts. A strictly adverse
close after entry exits on the first quote at/after the boundary. Skip a boundary
if either observation is more than two seconds from it. Otherwise exit at the
60-minute cap. The all-fresh sensitivity requires usable boundaries across the
whole hour regardless of the realized exit.

The signed returns in basis points cross the observed spread. Events may overlap;
this comparison has no broker-side hard stop, position sizing, commission, slippage
or account simulation. The cap is an administrative horizon for the comparison.
"""
import argparse
import csv
from bisect import bisect_left, bisect_right
from io import TextIOWrapper
from pathlib import Path
from statistics import mean, median
from tempfile import TemporaryDirectory
from zipfile import ZipFile

import reproduce
from replay import MAX_GAP, MINUTE, SECOND

BAR = 5 * MINUTE
HORIZON = 60 * MINUTE
BAR_FRESHNESS = 2 * SECOND
POLICIES = ("five_minute", "one_minute_stop_close", "three_bar_trail", "fixed_sixty_minute")


def coverage(times, gap_ends, entry_index):
    entry = times[entry_index]
    warmup = (entry // BAR - 3) * BAR
    first = bisect_left(times, warmup)
    due = entry + HORIZON
    cap = bisect_left(times, due)
    if warmup < times[0] or cap == len(times) or times[first] - warmup > MAX_GAP or times[cap] - due > MAX_GAP:
        return "missing_endpoint", None

    # Include the gap crossing the start of warm-up and the one leading into the cap quote.
    before_warmup = times[max(first - 1, 0)]
    if bisect_right(gap_ends, before_warmup) != bisect_right(gap_ends, times[cap]):
        return "gap_over_10s", None
    return "paired", cap


def trailing_exit(times, position, cap_index):
    entry = times[position.start]
    due = entry + HORIZON
    bar_open = entry // BAR * BAR
    stop = None
    exit_index = cap_index
    all_fresh = True
    for opening in range(bar_open, due - BAR, BAR):
        boundary = opening + BAR
        following = bisect_left(times, boundary)
        closing = following - 1
        fresh = (closing >= position.start and boundary - times[closing] <= BAR_FRESHNESS
                 and times[following] - boundary <= BAR_FRESHNESS)
        all_fresh = all_fresh and fresh
        if exit_index < cap_index:
            continue

        # Freeze the level for this entire bar, excluding the bar whose close we test.
        prior = position.exits[bisect_left(times, opening - 3 * BAR):bisect_left(times, opening)]
        if position.long:
            candidate = min(prior)
            stop = candidate if stop is None else max(stop, candidate)
            crossed = position.exits[closing] < stop
        else:
            candidate = max(prior)
            stop = candidate if stop is None else min(stop, candidate)
            crossed = position.exits[closing] > stop
        if fresh and crossed:
            exit_index = following
    return exit_index, all_fresh


def evaluate(row, tape, gap_ends):
    pos = reproduce.Position(row, tape)
    status, cap = coverage(tape.times, gap_ends, pos.start)
    result = {k: row[k] for k in ("symbol", "edge", "breach_utc", "pattern", "side", "entry_utc")}
    result["status"] = status
    if cap is None:
        return result

    exit_index, all_fresh = trailing_exit(tape.times, pos, cap)
    result.update(
        all_fresh=all_fresh,
        trail_exit_utc=tape.rows[exit_index]["timestamp"],
        trail_early=exit_index < cap,
        trail_hold_minutes=(tape.times[exit_index] - tape.times[pos.start]) / MINUTE,
        five_minute_bps=pos.return_at(pos.end),
        one_minute_stop_close_bps=reproduce.stop_close(row, tape, pos)["close_bps"],
        three_bar_trail_bps=pos.return_at(exit_index),
        fixed_sixty_minute_bps=pos.return_at(cap),
    )
    return result


def replay_entries():
    pilot = reproduce.PILOT
    reference = pilot / "follow-up" / "02_after_run_reference.zip"
    with ZipFile(reference) as archive, archive.open("pilot/event-ledger.csv") as member:
        ledger = list(csv.DictReader(TextIOWrapper(member, encoding="utf-8", newline="")))

    results = []
    raw = pilot.parents[1] / "Jiaoyi_Fresh_Market_Data_2026-11-05.zip"
    with TemporaryDirectory() as tmp, ZipFile(raw) as archive:
        for symbol in sorted({r["symbol"] for r in ledger}):
            metadata = reproduce.convert_archive.convert(symbol, archive, Path(tmp))
            tape = reproduce.Tape(Path(tmp) / metadata["reconstructed_csv"])
            gap_ends = [b for a, b in zip(tape.times, tape.times[1:]) if b - a > MAX_GAP]
            results.extend(evaluate(row, tape, gap_ends) for row in ledger if row["symbol"] == symbol)
    return results


def summarize(results):
    for cohort in ("paired", "all_fresh"):
        for symbol in ["ALL", *sorted({r["symbol"] for r in results})]:
            source = [r for r in results if symbol == "ALL" or r["symbol"] == symbol]
            rows = [r for r in source if r["status"] == "paired" and (cohort == "paired" or r["all_fresh"])]
            for policy in POLICIES:
                bps = [r[policy + "_bps"] for r in rows]
                yield {
                    "cohort": cohort, "symbol": symbol, "policy": policy, "original_events": len(source),
                    "paired_events": len(rows), "positive_events": sum(v > 0 for v in bps),
                    "mean_bps": mean(bps) if bps else None, "median_bps": median(bps) if bps else None,
                    "worst_bps": min(bps, default=None), "best_bps": max(bps, default=None),
                }


def write_csv(path, fields, rows):
    with path.open("w", newline="", encoding="utf-8") as out:
        writer = csv.DictWriter(out, fieldnames=fields, lineterminator="\n")
        writer.writeheader()
        for row in rows:
            writer.writerow({k: f"{v:.8f}" if isinstance(v, float) else v for k, v in row.items()})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="directory for events.csv and summary.csv")
    output = parser.parse_args().output
    events = replay_entries()
    output.mkdir(parents=True, exist_ok=True)
    fields = ["symbol", "edge", "breach_utc", "pattern", "side", "entry_utc", "status",
              "all_fresh", "trail_exit_utc", "trail_early", "trail_hold_minutes",
              *(policy + "_bps" for policy in POLICIES)]
    write_csv(output / "events.csv", fields, events)
    summary = list(summarize(events))
    write_csv(output / "summary.csv", list(summary[0]), summary)


if __name__ == "__main__":
    main()
