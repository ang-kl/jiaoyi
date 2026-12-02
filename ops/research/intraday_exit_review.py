"""Offline replay on broker side updates. Times UTC epoch ms, prices integer e5.

orb uses archived first-cross setup JSONL from opening_range_replay and the
identical source quotes. s1 requires an owned entry, its original breakout
edge, original/updated protection and a known baseline exit. See README.
"""
import argparse
import csv
import io
import json
import zipfile
from datetime import datetime
from itertools import groupby


def millis(iso):
    return round(datetime.fromisoformat(iso.replace('Z', '+00:00')).timestamp() * 1000)


def quotes(rows, spread_multiplier=1.0):
    sides = {}
    previous = -1
    for ts, updates in groupby(rows, lambda r: int(r['ts_ms'])):
        if ts < previous:
            raise ValueError('unordered timestamps')
        previous = ts
        for row in updates:
            side, price = row['side'], int(row['price_e5'])
            if side not in ('bid', 'ask') or price <= 0:
                raise ValueError('invalid side update')
            sides[side] = ts, price
        if len(sides) == 2:
            (bt, bid), (at, ask) = sides['bid'], sides['ask']
            if ts - min(at, bt) <= 2000 and bid <= ask:
                # Stress execution after a fixed first-cross signal.
                extra = round((ask - bid) * (spread_multiplier - 1))
                yield ts, bid - extra//2, ask + (extra+1)//2, min(at, bt)


def s1_exit(case, tape, fee, slip, latency):
    """Compare with the recorded baseline exit, including its trailing protection."""
    s = case['setup']
    if s['side'] not in ('buy', 'sell'):
        raise ValueError('invalid side')
    sign = 1 if s['side'] == 'buy' else -1
    start = millis(case['trigger_at'])
    baseline = millis(s['baseline_exit_at'])
    deadline = millis(s['session']['close'])
    if baseline <= start or deadline <= start:
        raise ValueError('exit must follow entry')
    previous = start
    bar = start // 300000
    first_full_bar = (start + 299999) // 300000
    last_close = pending = None
    for ts, bid, ask, oldest in tape:
        if ts <= start:
            continue
        if ts - previous > 10000:
            return {'status': 'unknown_feed_gap'}
        previous = ts
        if ts >= baseline:
            return {'status': 'baseline_exit', 'net_e5': s['baseline_net_e5']}
        px = bid if sign == 1 else ask
        bucket = ts // 300000
        if (pending is None and bucket != bar and bar >= first_full_bar
                and last_close is not None and sign * (last_close-s['edge']) < 0):
            pending = bucket * 300000 + latency
        reason = None
        if sign * (px-s['stop']) <= 0:
            reason = 'stop'
        elif ts >= deadline:
            reason = 'session_close'
        elif pending is not None and ts >= pending:
            reason = 'bar_invalidation'
        if reason:
            return {'status': reason, 'exit_ms': ts,
                    'net_e5': sign*(px-s['entry']) - fee - (s['entry']+px)*slip/10000}
        bar, last_close = bucket, px
    return {'status': 'unknown_end_of_data'}


def orb_retest(case, tape, fee, slip, latency):
    if 'setup' not in case:
        return {'status': case['status']}
    s = case['setup']
    if s['side'] not in ('buy', 'sell'):
        raise ValueError('invalid side')
    sign = 1 if s['side'] == 'buy' else -1
    level = s['high'] if sign == 1 else s['low']
    trigger = millis(case['trigger_at'])
    close = millis(s['session']['close'])
    window_end = min(millis(case['open']) + 95*60000, close-300000)
    previous = trigger
    bar = trigger // 60000
    touched = False
    fill = confirmed = None
    for ts, bid, ask, oldest in tape:
        if ts <= trigger:
            continue
        if ts - previous > 10000:
            return {'status': 'unknown_feed_gap'}
        previous = ts
        px, entry = (bid, ask) if sign == 1 else (ask, bid)
        if fill is not None:
            pnl = sign * (px-fill)
            if pnl <= -risk or pnl >= target or ts >= exit_at:
                return {'status': 'closed', 'entry_ms': filled_at, 'exit_ms': ts,
                        'net_r': (min(pnl,target)-fee-(fill+px)*slip/10000)/risk}
            continue
        if ts >= window_end:
            return {'status': 'no_entry'}
        bucket = ts // 60000
        if confirmed is None and bucket != bar:
            if bar > trigger // 60000 and touched and sign*(last_close-level) > 0:
                confirmed = bucket*60000
                # Same stop buffer, price rounding and 1.5R as breakout_setup.
                tick = 10**(5-case['digits'])
                buffer = (s['high']-s['low']+3)//4
                risk = ((abs(bound-level)+buffer+tick-1)//tick)*tick
                target = ((3*(risk//tick)+1)//2)*tick
                exit_at = min(confirmed+45*60000, close-300000)
                expires = last_oldest + 2000
            touched = False
        if confirmed is not None:
            if ts >= expires:
                return {'status': 'expired'}
            if ts < confirmed+latency:
                continue
            if sign*(px-level) <= 0 or sign*(entry-bound) > 0:
                return {'status': 'execution_refused'}
            spread = max(decision_spread,ask-bid)
            if spread*4 > risk or spread+fee+2*max(bound,entry)*slip/10000 >= risk:
                return {'status': 'cost_refused'}
            fill, filled_at = entry, ts
            continue
        touched |= sign*(px-level) <= 0
        bar, last_close, bound = bucket, px, entry
        decision_spread, last_oldest = ask-bid, oldest
    return {'status': 'unknown_end_of_data'}


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('mode', choices=['orb','s1'])
    p.add_argument('archive')
    p.add_argument('cases', nargs='+')
    p.add_argument('--digits', type=int, required=True)
    p.add_argument('--fee-e5', type=float, required=True)
    p.add_argument('--slip-bps', type=float, default=3.74)
    p.add_argument('--spread-multiplier', type=float, default=1.0)
    p.add_argument('--latency-ms', type=int, default=250)
    args = p.parse_args()
    if not 0 <= args.digits <= 5 or args.spread_multiplier < 1 or min(args.fee_e5,args.slip_bps,args.latency_ms)<0:
        p.error('invalid execution settings')
    with zipfile.ZipFile(args.archive) as archive:
        for path in args.cases:
            with open(path) as cases:
                for line in cases:
                    case = json.loads(line)
                    case['digits'] = args.digits
                    with archive.open('raw/'+case['symbol']+'.csv') as raw:
                        replay = s1_exit if args.mode == "s1" else orb_retest
                        result = replay(case, quotes(csv.DictReader(io.TextIOWrapper(raw)), args.spread_multiplier),
                                        args.fee_e5, args.slip_bps, args.latency_ms)
                    print(json.dumps({'symbol':case['symbol'],'session':case.get('open'),
                                      'baseline':case.get('status'),'candidate':result}))
