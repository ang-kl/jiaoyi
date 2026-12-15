"""Offline only. Compare trailing cohorts before a fixed UTC cutoff.

Input is a JSON object with cutoff (epoch seconds) and samples. Each sample
must be a verified terminal, fully priced entry VWAP with account, original
symbol and opening session, entry_key, decision and send times (UTC seconds),
evidence availability time and signed adverse slippage in bp. Never pool days
across sessions. This script has no connection to the order writer.
"""
from collections import defaultdict
import json
import math
import sys


def compare(samples, cutoff):
    groups = defaultdict(dict)
    for row in samples:
        if not (cutoff - 180 * 86400 <= row["decision"] <= row["sent"]
                <= row["known"] < cutoff):
            continue
        if (row["session"] == "unclassified" or row.get("terminal_vwap") is not True
                or not math.isfinite(row["bps"])):
            continue
        key = row["account"], row["symbol"], row["session"]
        group = groups[key]
        if group.setdefault(row["entry_key"], row) != row:
            raise ValueError("conflicting terminal entry receipts")
    for (account, symbol, session), group in groups.items():
        for window in (90, 180):
            rows = [r for r in group.values() if r["decision"] >= cutoff - window * 86400]
            days = len({r["sent"] // 86400 for r in rows})
            values = sorted(r["bps"] for r in rows)
            n = len(values)
            yield dict(account=account, symbol=symbol, session=session, window=window,
                       days=days, priced_fills=n,
                       measured_bps=max(0, values[math.ceil(n * 0.95)-1]) if days >= 30 else None)


if __name__ == "__main__":
    data = json.load(sys.stdin)
    print(json.dumps(list(compare(**data)), allow_nan=False))
