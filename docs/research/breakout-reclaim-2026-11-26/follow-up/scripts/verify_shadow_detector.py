"""Check the compiled Rust shadow detector against every 5 November pilot entry.

From the repository root with rustc on PATH:
python3 docs/research/breakout-reclaim-2026-11-26/follow-up/scripts/verify_shadow_detector.py
"""
import csv
import io
import json
import subprocess
from collections import Counter
from datetime import datetime, timedelta, timezone
from decimal import Decimal
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZipFile

HERE = Path(__file__).resolve().parent
FOLLOW_UP = HERE.parent
PILOT = FOLLOW_UP.parent
EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)
MICROSECOND = timedelta(microseconds=1)
TICKS = 100_000
SYMBOLS = ("BTCUSD", "JPN225", "USDJPY", "XAUUSD")


def micros(iso):
    date = datetime.fromisoformat(iso.replace("Z", "+00:00"))
    return (date - EPOCH) // MICROSECOND


def published(symbol, feed):
    with (PILOT / "results" / f"{symbol}.csv").open() as source:
        ledger = list(csv.DictReader(source))
    stage_times = {
        micros(row[field])
        for row in ledger
        for field in ("breach_utc", "signal_utc", "entry_utc")
    }
    quote_file = PILOT / "input" / feed["reconstructed_csv"]
    if sha256(quote_file.read_bytes()).hexdigest() != feed["sha256_csv"]:
        raise ValueError(f"{symbol}: reconstructed quote checksum mismatch")
    quotes = {}
    with quote_file.open() as source:
        for row in csv.DictReader(source):
            ts = micros(row["timestamp"])
            if ts in stage_times:
                quotes[ts] = tuple(int(Decimal(row[key]) * TICKS) for key in ("bid", "ask"))

    rows = []
    for row in ledger:
        times = tuple(micros(row[key]) for key in ("breach_utc", "signal_utc", "entry_utc"))
        prices = tuple(value for t in times for value in quotes[t])
        if Decimal(row["entry_price"]) * TICKS != prices[-1 if row["side"] == "buy" else -2]:
            raise ValueError(f"{symbol}: inconsistent published executable price at {times[-1]}")
        rows.append((row["edge"], row["pattern"], row["side"], *times,
                     Decimal(row["level"]), Decimal(row["buffer"]), *prices))
    return Counter(rows)


def check(binary, symbol, archive, source, quote_feed):
    raw = archive.read(source["file"])
    if sha256(raw).hexdigest() != source["sha256"]:
        raise ValueError(f"{symbol}: raw input checksum mismatch")
    output = subprocess.run([binary], input=raw, stdout=subprocess.PIPE, check=True).stdout
    session = micros(source["from_utc"])
    start, end = (session + minutes * 60_000_000 for minutes in (20, 140))
    got = Counter()
    for row in csv.DictReader(io.StringIO(output.decode("ascii"))):
        times = tuple(int(row[key]) for key in ("breach_us", "confirmation_us", "entry_us"))
        if start <= times[1] < end and times[2] < end:
            prices = tuple(int(row[key]) for key in ("breach_bid", "breach_ask", "confirmation_bid",
                                                     "confirmation_ask", "entry_bid", "entry_ask"))
            got[(row["edge"], row["pattern"], row["side"], *times,
                 Decimal(row["level"]), Decimal(row["buffer"]), *prices)] += 1
    expected = published(symbol, quote_feed)
    if got != expected:
        raise ValueError(f"{symbol}: first missing {next(iter(expected - got), None)}, "
                         f"first extra {next(iter(got - expected), None)}")
    print(f"{symbol}: {got.total()} matching entries, {source['raw_updates']} side updates")
    return got.total()


def main():
    quote_feeds = json.loads((PILOT / "input/nov05-input-manifest.json").read_text())["feeds"]
    with TemporaryDirectory() as tmp, ZipFile(FOLLOW_UP / "01_blind_inputs.zip") as archive:
        binary = Path(tmp) / "shadow_replay"
        subprocess.run(["rustc", "--edition=2021", "-Dwarnings", HERE / "shadow_replay.rs",
                        "-o", binary], check=True)
        feeds = json.loads(archive.read("manifest.json"))["series"]
        total = sum(check(binary, symbol, archive, feeds[symbol], quote_feeds[symbol])
                    for symbol in SYMBOLS)
        print(f"Matched {total} pilot entries with zero missing or extra observations.")


if __name__ == "__main__":
    main()
