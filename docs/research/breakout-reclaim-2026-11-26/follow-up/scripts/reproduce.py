"""Reproduce the four-market follow-ups and separate NAS100 study from repository inputs."""
import argparse
import csv
from bisect import bisect_left
from decimal import Decimal
from pathlib import Path
from statistics import mean
import sys
from tempfile import TemporaryDirectory
from zipfile import ZipFile

PILOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(PILOT))
import convert_archive
import replay

PILOT_HORIZONS = (5, 15, 30, 60, 120, 180, 240, 360)
NAS100_HORIZONS = (5, 15, 30, 60, 120, 180, 240, 385)
PAIRED_HORIZONS = (5, 15, 30, 60, 120)


def read_rows(path):
    with path.open(newline="") as source:
        return list(csv.DictReader(source))


def write_rows(path, rows):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", newline="") as output:
        writer = csv.DictWriter(output, fieldnames=list(rows[0]))
        writer.writeheader()
        writer.writerows(rows)


class Tape:
    def __init__(self, path):
        self.rows = read_rows(path)
        self.times = [replay.timestamp(row["timestamp"]) for row in self.rows]
        if any(a >= b for a, b in zip(self.times, self.times[1:])):
            raise ValueError(f"Expected one quote per timestamp in ascending order in {path}")
        self.bids = [Decimal(row["bid"]) for row in self.rows]
        self.asks = [Decimal(row["ask"]) for row in self.rows]

    def exact_index(self, stamp):
        time = replay.timestamp(stamp)
        index = bisect_left(self.times, time)
        if index == len(self.times) or self.times[index] != time:
            raise ValueError(f"No quote at ledger timestamp {stamp}")
        return index


class Position:
    def __init__(self, row, tape):
        self.long = row["side"] == "buy"
        self.entry = Decimal(row["entry_price"])
        self.start = tape.exact_index(row["entry_utc"])
        self.end = tape.exact_index(row["exit_utc"])
        self.exits = tape.bids if self.long else tape.asks
        entries = tape.asks if self.long else tape.bids
        if self.entry != entries[self.start] or self.exits[self.end] != Decimal(row["exit_price"]):
            raise ValueError("Ledger prices do not match the executable sides of the tape")
        if abs(self.return_at(self.end) - float(row["spread_inclusive_bps"])) > 1e-8:
            raise ValueError("Failed to reproduce five-minute spread-inclusive return")

    def return_at(self, index):
        signed_bps = 10_000 if self.long else -10_000
        return float((self.exits[index] / self.entry - 1) * signed_bps)


def horizon_marks(tape, position, horizons):
    marks = {}
    for minutes in horizons:
        due = tape.times[position.start] + minutes * replay.MINUTE
        index = bisect_left(tape.times, due)
        if (index >= len(tape.times) or tape.times[index] - due > replay.MAX_GAP
                or tape.times[index] - tape.times[index - 1] > replay.MAX_GAP):
            marks[minutes] = None
        else:
            marks[minutes] = position.return_at(index)
            if minutes == 5 and index != position.end:
                raise ValueError("Five-minute horizon does not match pilot exit")
    return marks


def stop_close(row, tape, position):
    level, buffer = Decimal(row["level"]), Decimal(row["buffer"])
    lower, upper = level - buffer, level + buffer
    times = tape.times
    start, end = position.start, position.end

    def invalid(index):
        price = position.exits[index]
        return price < lower if position.long else price > upper

    # Retain all events in the file. Exclude a path with a gap from every arm of a paired comparison.
    qualified = all(times[i] - times[i - 1] <= replay.MAX_GAP for i in range(start + 1, end + 1))
    tick_exit = next((i + 1 for i in range(start, end) if invalid(i)), end)
    close_exit, skipped = end, 0
    next_boundary = (times[start] // replay.MINUTE + 1) * replay.MINUTE
    for boundary in range(next_boundary, times[end], replay.MINUTE):
        following = bisect_left(times, boundary)
        closing = following - 1
        if closing < start:
            continue
        if boundary - times[closing] > 2 * replay.SECOND or times[following] - boundary > 2 * replay.SECOND:
            skipped += 1
            continue
        if invalid(closing):
            close_exit = following
            break
    return {
        "symbol": row["symbol"], "pattern": row["pattern"], "side": row["side"],
        "entry_utc": row["entry_utc"], "qualified_path": qualified,
        "stale_boundaries_skipped_before_exit": skipped,
        "baseline_bps": position.return_at(end), "tick_bps": position.return_at(tick_exit),
        "close_bps": position.return_at(close_exit), "tick_early": tick_exit < end,
        "close_early": close_exit < end, "close_exit_utc": tape.rows[close_exit]["timestamp"],
    }


def pilot_follow_up(output):
    ledger = read_rows(PILOT / "results/event-ledger.csv")
    exits, records = [], []
    for path in sorted((PILOT / "input").glob("*-20261105.csv")):
        tape = Tape(path)
        symbol = tape.rows[0]["symbol"]
        for row in ledger:
            if row["symbol"] != symbol:
                continue
            position = Position(row, tape)
            exits.append(stop_close(row, tape, position))
            marks = horizon_marks(tape, position, PILOT_HORIZONS)
            record = {key: row[key] for key in ("symbol", "pattern", "side", "entry_utc")}
            record.update({f"bps_{minutes}m": value for minutes, value in marks.items()})
            records.append(record)
    if len(ledger) != len(records):
        raise ValueError("Missing input tape for one or more pilot events")
    write_rows(output / "stop-close/events.csv", exits)
    records.sort(key=lambda row: row["entry_utc"])
    write_rows(output / "horizons/events.csv", records)

    paired = [row for row in records if all(row[f"bps_{h}m"] is not None for h in PAIRED_HORIZONS)]
    summaries = []
    for pattern in ("all", "reclaim", "continuation"):
        for side in ("all", "buy", "sell"):
            cohort = [row for row in paired if side in ("all", row["side"])
                      and pattern in ("all", row["pattern"])]
            summary = {"pattern": pattern, "side": side, "entries": len(cohort)}
            for minutes in PAIRED_HORIZONS:
                key = f"bps_{minutes}m"
                summary[f"mean_{key}"] = mean(row[key] for row in cohort) if cohort else None
            summaries.append(summary)
    write_rows(output / "horizons/common-cohort.csv", summaries)
    coverage = [{"minutes": h, "observed": sum(row[f"bps_{h}m"] is not None for row in records),
                 "total": len(records)} for h in PILOT_HORIZONS]
    write_rows(output / "horizons/coverage.csv", coverage)


def nas100_extension(output):
    archive = PILOT.parents[1] / "Jiaoyi_Fresh_Market_Data_2026-11-05.zip"
    with TemporaryDirectory() as tmp:
        with ZipFile(archive) as source:
            metadata = convert_archive.convert("NAS100", source, Path(tmp))
        quotes = Path(tmp) / metadata["reconstructed_csv"]
        opening = replay.timestamp(metadata["requested_from"])
        with quotes.open(newline="") as source:
            ledger, _ = replay.run(source, opening + 20 * replay.MINUTE, opening + 140 * replay.MINUTE, 0, 0)
        tape = Tape(quotes)
    for row in ledger:
        if row["status"] == "completed":
            row.update(horizon_marks(tape, Position(row, tape), NAS100_HORIZONS))
    write_rows(output / "nas100-extension/events.csv", ledger)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="directory for the regenerated CSVs")
    args = parser.parse_args()
    pilot_follow_up(args.output)
    nas100_extension(args.output)
