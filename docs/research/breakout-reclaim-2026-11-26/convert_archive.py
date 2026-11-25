"""Reconstruct bounded two-sided quotes from the 2026-11-05 cTrader research ZIP."""
import argparse
import csv
import hashlib
import json
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path
from zipfile import ZipFile

SYMBOLS = ("XAUUSD", "BTCUSD", "JPN225", "USDJPY")
FRESH_MS = 2_000
SOURCE_FILE = "docs/Jiaoyi_Fresh_Market_Data_2026-11-05.zip"

def iso(t):
    return datetime.fromtimestamp(t / 1000, timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")

def millis(s):
    return round(datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp() * 1000)

def price(n):
    return f"{n // 100_000}.{n % 100_000:05d}"

def summarize_percentiles(values):
    if not values:
        return {}
    values.sort()
    return {str(p): values[round((len(values)-1)*p/100)] for p in (50, 90, 99, 100)}

def convert(symbol, z, out):
    name = f"data/{symbol}.json"
    raw = z.read(name)
    doc = json.loads(raw)
    req = doc["request"]
    data = doc["result"]["input"]
    first, end = millis(req["from"]), millis(req["to"])
    events = {}
    cnt = Counter()
    for idx, side in enumerate(("bids", "asks")):
        src = data[side]
        cnt[f"{side}_source_rows"] = len(src)
        for item in src:
            ts, px = item["ts_ms"], item["price_e5"]
            if not first <= ts < end:
                cnt[f"{side}_outside_requested_bounds"] += 1
                continue
            prices = events.setdefault(ts, [set(), set()])[idx]
            if px in prices:
                cnt[f"{side}_redundant_rows"] += 1
            prices.add(px)

    last = [None, None]
    lag, gaps = [], []
    prev = first_emitted = None
    outfile = out / f"{symbol}-20261105.csv"
    with outfile.open("w", newline="") as f:
        writer = csv.writer(f)
        writer.writerow(["symbol", "timestamp", "bid", "ask"])
        for ts, updates in sorted(events.items()):
            ambiguous = False
            cnt["distinct_source_timestamps"] += 1
            for i, vals in enumerate(updates):
                if not vals:
                    continue
                if len(vals) != 1 or min(vals) <= 0:
                    cnt[("bid", "ask")[i] + "_ambiguous_or_nonpositive_timestamps"] += 1
                    last[i] = None
                    ambiguous = True
                else:
                    last[i] = (ts, next(iter(vals)))
            if ambiguous:
                cnt["dropped_ambiguous_timestamps"] += 1
                continue
            if not all(last):
                cnt["dropped_missing_side"] += 1
                continue
            age = ts - min(last[0][0], last[1][0])
            b, a = last[0][1], last[1][1]
            if age > FRESH_MS:
                cnt["dropped_stale"] += 1
                continue
            if a < b:
                cnt["dropped_crossed"] += 1
                continue
            if a == b:
                cnt["emitted_locked"] += 1
            writer.writerow([symbol, iso(ts), price(b), price(a)])
            cnt["emitted"] += 1
            lag.append(age)
            if prev is None:
                first_emitted = ts
            else:
                gaps.append(ts - prev)
            prev = ts
    return {
        "member": name,
        "sha256_original_json": hashlib.sha256(raw).hexdigest(),
        "reconstructed_csv": outfile.name,
        "sha256_csv": hashlib.sha256(outfile.read_bytes()).hexdigest(),
        "source": doc["result"]["source"],
        "environment": doc["result"]["environment"],
        "requested_from": req["from"], "requested_to_exclusive": req["to"],
        "first_quote": iso(first_emitted) if first_emitted is not None else None,
        "last_quote": iso(prev) if prev is not None else None,
        "counts": dict(cnt), "older_side_age_ms_percentile": summarize_percentiles(lag),
        "accepted_quote_gap_ms_percentile": summarize_percentiles(gaps),
        "accepted_quote_gaps_gt_10_seconds": sum(g > 10_000 for g in gaps),
    }

def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("archive", type=Path)
    p.add_argument("out", type=Path)
    args = p.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    manifest = {
        "source_archive": SOURCE_FILE,
        "archive_sha256": hashlib.sha256(args.archive.read_bytes()).hexdigest(),
        "source_revision": "20a5a7ebca963c82e6e0482b93f177feca341b96",
        "max_age_each_side_ms": FRESH_MS,
        "rule": "Same-timestamp updates are combined before use. Repeated prices for a side at one timestamp are collapsed. Differing same-side prices at an instant invalidate that side until the next unambiguous side update. Require both sides positive and bid <= ask. No forward look, no synthetic interpolation, no output outside the half-open original four-hour request.",
    }
    with ZipFile(args.archive) as z:
        manifest["feeds"] = {s: convert(s,z,args.out) for s in SYMBOLS}
    (args.out / "nov05-input-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")

if __name__ == "__main__":
    main()
