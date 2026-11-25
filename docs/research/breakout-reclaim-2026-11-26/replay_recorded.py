#!/usr/bin/env python3
"""Replay one export-window.sql CSV for November 25. The output directory must be new."""
import argparse
import csv
import json
import os
from collections import Counter, defaultdict
from decimal import Decimal
from itertools import groupby
from pathlib import Path

import replay

SYMBOLS = {"XAUUSD", "BTCUSD", "JPN225", "USDJPY"}
FIELDS = {"account_id", "symbol", "broker_symbol_id", "received_at", "session_id", "seq", "bid_e5", "ask_e5"}
EXPORT_START, START, END, EXPORT_END = (
    replay.timestamp(f"2026-11-25T{hhmm}:00Z") for hhmm in ("14:44", "15:00", "17:00", "17:06")
)
MAX_SIDE_AGE = 2 * replay.SECOND


def load(source):
    reader = csv.DictReader(source)
    if not reader.fieldnames or set(reader.fieldnames) != FIELDS or len(reader.fieldnames) != len(FIELDS):
        raise ValueError("Expected the exact header from export-window.sql")
    groups = defaultdict(list)
    account = None
    ids = {}
    by_id = {}
    seen = {}
    repeated = Counter()
    for rownum, row in enumerate(reader, 2):
        try:
            name = row['symbol']
            aid = int(row['account_id'])
            symid = int(row['broker_symbol_id'])
            session = row['session_id'].strip()
            seq = int(row['seq'])
            t = replay.timestamp(row['received_at'])
            values = tuple(int(row[x]) if row[x] != '' else None for x in ('bid_e5', 'ask_e5'))
            if None in row or name not in SYMBOLS or aid <= 0 or symid <= 0 or not session or seq < 0 or values == (None, None):
                raise ValueError("missing or invalid row identity or both quote sides absent")
            if account is not None and aid != account:
                raise ValueError("multiple accounts in one input")
            if ids.setdefault(name, symid) != symid or by_id.setdefault(symid, name) != name:
                raise ValueError("symbol name and broker ID are not one-to-one")
            if not EXPORT_START <= t < EXPORT_END:
                raise ValueError("row outside the prescribed UTC export window")
            account = aid
            key = (session, seq)
            identity = (symid, t, *values)
            if key in seen:
                if seen[key] != identity:
                    raise ValueError("conflicting recorder sequence")
                repeated[name, session] += 1
                continue
            seen[key] = identity
            groups[name, session].append((t, seq, *values))
        except (ValueError, TypeError, AttributeError) as exc:
            raise ValueError(f"CSV row {rownum}: {exc}") from exc
    for rows in groups.values():
        rows.sort()
    for name in ids:
        ranges = sorted((rows[0][0], rows[-1][0]) for (symbol, _), rows in groups.items() if symbol == name)
        if any(a[1] >= b[0] for a, b in zip(ranges, ranges[1:])):
            raise ValueError(f"overlapping recorder sessions for {name}")
    return groups, account, repeated


def quote_lines(name, rows, stats):
    yield 'symbol,timestamp,bid,ask\n'
    prices = [None, None]
    last_seq = -1
    for stamp, batch in groupby(rows, key=lambda r: r[0]):
        updates = 0
        for _, seq, bid, ask in batch:
            if seq <= last_seq:
                raise ValueError(f"recorder sequence reverses at {replay.iso(stamp)} for {name}")
            last_seq = seq
            updates += 1
            for side, value in enumerate((bid, ask)):
                if value is None:
                    continue
                if value <= 0:
                    stats['invalid_side_updates'] += 1
                    prices[side] = None
                else:
                    prices[side] = (stamp, value)
        stats['same_timestamp_updates_collapsed'] += updates - 1
        if not all(prices):
            stats['dropped_missing_side'] += 1
            continue
        if any(stamp - price[0] > MAX_SIDE_AGE for price in prices):
            stats['dropped_stale'] += 1
            continue
        bid, ask = (p[1] for p in prices)
        if bid > ask:
            stats['dropped_crossed'] += 1
            continue
        stats['emitted_two_sided_quotes'] += 1
        yield f'{name},{replay.iso(stamp)},{Decimal(bid).scaleb(-5):f},{Decimal(ask).scaleb(-5):f}\n'


def execute(source, output):
    groups, account, repeated = load(source)
    sessions = []
    results = []
    for (name, session), rows in sorted(groups.items()):
        stats = Counter(unique_raw_updates=len(rows), exact_duplicate_rows=repeated[name, session])
        ledger, summary = replay.run(quote_lines(name, rows, stats), START, END, 0, 0)
        info = summary.get(name, {})
        ledger_name = f'{len(sessions) + 1:03d}-{name}-ledger.csv'
        sessions.append(dict(symbol=name, recorder_session=session, first_raw_utc=replay.iso(rows[0][0]),
                             last_raw_utc=replay.iso(rows[-1][0]), reconstruction=dict(stats),
                             replay=info, ledger_file=ledger_name))
        results.append((ledger_name, ledger))
    coverage = dict(account_id=account, window_utc=[replay.iso(START), replay.iso(END)],
                    missing_from_export=sorted(SYMBOLS - {name for name, _ in groups}),
                    no_fresh_quote_in_window=sorted(SYMBOLS - {s['symbol'] for s in sessions if s['replay'].get('quotes_in_window')}),
                    no_eligible_lookback_in_window=sorted(SYMBOLS - {s['symbol'] for s in sessions if s['replay'].get('quotes_with_valid_lookback')}),
                    sessions=sessions)
    # Validate all identity and quote data before making results visible. Never overwrite an earlier run.
    output.mkdir(mode=0o700)
    for filename, ledger in results:
        with (output / filename).open('x', newline='') as f:
            writer = csv.DictWriter(f, fieldnames=replay.FIELDS)
            writer.writeheader()
            writer.writerows(ledger)
    (output / 'coverage.json').write_text(json.dumps(coverage, indent=2) + '\n')
    return coverage


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('input', type=Path, help='one unmodified private CSV from export-window.sql')
    parser.add_argument('output', type=Path, help='new, private per-export output directory')
    args = parser.parse_args()
    os.umask(0o077)
    with args.input.open(encoding='utf-8-sig', newline='') as f:
        execute(f, args.output)
