"""Write the pilot's event and return tables after running replay.py for each symbol."""
import csv
from datetime import datetime
from pathlib import Path
from statistics import mean, median

RESULTS = Path(__file__).resolve().parent / "results"
SYMBOLS = ("BTCUSD", "JPN225", "USDJPY", "XAUUSD")


def write_rows(path, records):
    with path.open("w", newline="") as output:
        writer = csv.DictWriter(output, fieldnames=records[0].keys())
        writer.writeheader()
        writer.writerows(records)


def stamp(row, key):
    return datetime.fromisoformat(row[key].replace("Z", "+00:00"))


def nonoverlapping(rows):
    free_after = {}
    selected = []
    for row in rows:
        key = row["symbol"]
        when = stamp(row, "signal_utc")
        if key not in free_after or when >= free_after[key]:
            selected.append(row)
            free_after[key] = stamp(row, "exit_utc")
    return selected


def describe(symbol, pattern, rows, sample):
    returns = [float(row["spread_inclusive_bps"]) for row in rows]
    return {
        "symbol": symbol,
        "pattern": pattern,
        "sample": sample,
        "completed": len(rows),
        "positive_after_spread": sum(bps > 0 for bps in returns),
        "mean_after_spread_bps": mean(returns),
        "median_after_spread_bps": median(returns),
        "mean_after_spread_and_2bps_extra": mean(returns) - 2,
        "positive_after_spread_and_2bps": sum(bps > 2 for bps in returns),
        "median_breach_to_signal_seconds": median(
            (stamp(row, "signal_utc") - stamp(row, "breach_utc")).total_seconds() for row in rows
        ),
        "median_signal_to_next_quote_seconds": median(
            (stamp(row, "entry_utc") - stamp(row, "signal_utc")).total_seconds() for row in rows
        ),
    }


def main():
    ledger = []
    for symbol in SYMBOLS:
        with (RESULTS / f"{symbol}.csv").open() as handle:
            ledger.extend(csv.DictReader(handle))
    ledger.sort(key=lambda row: (stamp(row, "signal_utc"), row["symbol"], row["pattern"]))
    write_rows(RESULTS / "event-ledger.csv", ledger)
    table = []
    for symbol in (*SYMBOLS, "ALL"):
        for pattern in ("reclaim", "continuation"):
            rows = [
                row for row in ledger
                if (symbol == "ALL" or row["symbol"] == symbol)
                and row["pattern"] == pattern and row["status"] == "completed"
            ]
            groups = {
                "all": rows,
                "buy": [row for row in rows if row["side"] == "buy"],
                "sell": [row for row in rows if row["side"] == "sell"],
                "nonoverlapping_within_symbol_and_pattern": nonoverlapping(rows),
            }
            for sample, chosen in groups.items():
                if chosen:
                    table.append(describe(symbol, pattern, chosen, sample))
    write_rows(RESULTS / "return-summary.csv", table)


if __name__ == "__main__":
    main()
