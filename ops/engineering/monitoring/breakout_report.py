"""Daily private S3 opening-range observations. Each count uses its own event day."""
from collections import Counter, defaultdict
from decimal import Decimal
from math import ceil, isfinite
from statistics import median

from .projection import obj, instant
from .sql_evidence import _cash

ORB_SYMBOLS = ('AUS200', 'BTCUSD', 'ETHUSD', 'JPN225', 'NAS100', 'USDJPY', 'XAGUSD', 'XAUUSD')
SIDES = ('buy', 'sell', 'unknown')
ORDER_STAGES = {'submitted': 'first_sent_at', 'acknowledged': 'first_ack_at',
                'broker_rejected': 'first_rejection_at', 'filled': 'first_fill_at'}
CROSS_REASONS = {'spread_over_quarter_r', 'back_inside_range', 'invalid_order_geometry'}


def strategy(row):
    if row['entry_key'].startswith('s3:orb1:'):
        return 'opening_range'
    if str(row.get('policy') or '').startswith('s3_macro_pullback_'):
        return 'macro_pullback'
    return 'other_s3'


def _stats(values):
    if not values:
        return {'n': 0, 'median': None, 'p95': None, 'max': None}
    values = sorted(values)
    return {'n': len(values), 'median': median(values), 'p95': values[ceil(.95 * len(values)) - 1], 'max': values[-1]}


def _timing(orders):
    samples = defaultdict(list)
    prepared = Counter()
    for order in orders:
        timing = obj(order.get('timing'))
        key = {True: 'prepared', False: 'cold'}.get(timing.get('prepared'), 'unknown')
        prepared[key] += 1
        offsets = obj(timing.get('offsets_ms'))
        write = offsets.get('frame_written')
        if type(write) is int and write >= 0:
            if timing.get('origin') == 'quote_receipt':
                samples['quote_to_send_ms'].append(write)
                if key == 'prepared':
                    samples['prepared_quote_to_send_ms'].append(write)
            for stage, metric in [('order_accepted', 'send_to_ack_ms'), ('first_positive_fill', 'send_to_fill_ms')]:
                offset = offsets.get(stage)
                if type(offset) is int and offset >= write:
                    samples[metric].append(offset - write)
        cost = timing.get('adverse_slippage_bps')
        if type(cost) in (int, float) and isfinite(cost):
            samples['adverse_slippage_bps'].append(cost)
    metrics = ('quote_to_send_ms', 'prepared_quote_to_send_ms', 'send_to_ack_ms', 'send_to_fill_ms', 'adverse_slippage_bps')
    return {'submissions': len(orders), 'preparation': dict(prepared),
            **{m: _stats(samples[m]) for m in metrics}}


def opening_range_report(rows, orders, start, end, decisions_ok, orders_ok):
    result = {}
    for symbol in ORB_SYMBOLS:
        counts = {s: defaultdict(set) for s in SIDES}
        rejects = {s: defaultdict(set) for s in SIDES}
        before_cross = Counter()
        sessions = defaultdict(set)
        cost_bps = {}
        latest = None
        for row in rows[symbol]:
            kind = row.get('kind')
            if kind not in ('opening_range_decision', 'opening_range_crossing'):
                continue
            at = instant(row.get('at'))
            if at is None or not start <= at < end:
                continue
            latest = max(latest, at) if latest else at
            detail = obj(row.get('detail'))
            side = detail.get('side')
            side = side if side in SIDES else 'unknown'
            session = instant(detail.get('session_open'))
            identity = session if session else row['id']
            reason = str(row.get('reason', '')).split(':', 1)[0]
            # Avoid echoing broker messages, identifiers or dynamic numeric parameters.
            code = reason.replace('_', '')
            safe = len(reason) <= 64 and (code.isalpha() or (reason.startswith('ENTRY_') and code.isalnum()))
            reason = reason if safe else 'other_refusal'
            setup = detail.get('has_setup') is True
            if setup or side != 'unknown' or reason in CROSS_REASONS:
                trigger = instant(detail.get('trigger_at')) or at
                if start <= trigger < end:
                    counts[side]['crossed'].add(identity)
                    if setup:
                        counts[side]['setup'].add(identity)
                if session:
                    sessions[(session.isoformat(), side)].add(reason)
                if kind == 'opening_range_decision' and reason != 'sent':
                    stage = 'admission' if setup else 'geometry'
                    counts[side]['refused'].add(identity)
                    rejects[side][f'{stage}/{reason}'].add(identity)
            else:
                before_cross[reason] += 1
        submissions = []
        for order in orders[symbol]:
            k = order.get('entry_key') or ''
            if not k.startswith('s3:orb1:'):
                continue
            side = order.get('side')
            side = side if side in SIDES else 'unknown'
            for stage, field in ORDER_STAGES.items():
                at = instant(order.get(field))
                if at is not None and start <= at < end:
                    counts[side][stage].add(k)
                    session = instant(order.get('session_open'))
                    if session:
                        identity = (session.isoformat(), side)
                        sessions[identity].add(stage)
                        cost, arrival = order.get('estimated_cost'), order.get('trigger_price_e5')
                        if type(cost) in (float, int) and type(arrival) is int and arrival > 0:
                            cost_bps[identity] = cost * 1_000_000_000 / arrival
                    if stage == 'submitted':
                        submissions.append(order)
        result[symbol] = {
            'last_recorded_decision_at': latest.isoformat() if latest else None,
            'before_cross': dict(before_cross) if decisions_ok else None,
            'reasons': {s: {k: len(v) for k, v in r.items()} for s, r in rejects.items()} if decisions_ok else None,
            'timing': _timing(submissions) if orders_ok else None,
            'sessions': [{'open': at, 'side': side, 'observations': sorted(reasons),
                          'estimated_round_trip_cost_bps': cost_bps.get((at, side))}
                         for (at, side), reasons in sorted(sessions.items())] if decisions_ok else None,
            **{s: {k: (len(counts[s][k]) if (orders_ok if k in ORDER_STAGES else decisions_ok) else None)
                   for k in ('crossed', 'setup', 'refused', *ORDER_STAGES)} for s in SIDES}}
    return result


def realized_report(closes, history_complete):
    """Subtotal of broker closing deals with a proven S3 opening. Partial closes count once."""
    if not isinstance(closes, list):
        return None
    groups = defaultdict(list)
    unattributed = 0
    for row in closes:
        key, symbol, side = row.get('entry_key'), row.get('symbol'), row.get('side')
        if not key or not symbol or side not in ('buy', 'sell'):
            unattributed += 1
            continue
        groups[(strategy(row), symbol, side)].append(_cash(row))
    by_side = []
    for (model, symbol, side), amounts in sorted(groups.items()):
        verified = [v for v in amounts if v is not None]
        by_side.append({'strategy': model, 'symbol': symbol, 'side': side, 'closing_deals': len(amounts),
                        'missing_cost_deals': len(amounts) - len(verified),
                        'observed_net': float(sum(verified, Decimal(0))) if len(verified) == len(amounts) else None})
    return {'history_covers_day': history_complete, 'unattributed_closing_deals': unattributed, 'groups': by_side}
