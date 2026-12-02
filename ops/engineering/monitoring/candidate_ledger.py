"""Private direction-report view. Preserve unlinked evidence without guessing its owner."""
from .breakout_report import strategy
from .sql_evidence import _cash


def candidate_ledger(evidence, account):
    if evidence.get('account_id') != account or evidence.get('status') != 'ok':
        return {'account': account, 'status': 'unavailable', 'reason': evidence.get('reason'), 'rows': None}
    by_key = {}
    rows = []

    def candidate(key):
        if key and key in by_key:
            return by_key[key]
        row = {'entry_key': key, 'decisions': [], 'order': None, 'closes': []}
        rows.append(row)
        if key:
            by_key[key] = row
        return row

    for receipt in evidence['orders']:
        row = candidate(receipt['entry_key'])
        row.update(symbol=receipt['symbol'], strategy=strategy(receipt), session=receipt.get('session_open'))
        row['order'] = {k: receipt.get(k) for k in ('decided_at', 'first_sent_at', 'first_ack_at',
                        'first_fill_at', 'fill_status', 'position_ids')}
    for receipt in evidence['s1_receipts']:
        row = candidate(receipt['entry_key'])
        row.update(strategy='s1', symbol=receipt['symbol'], order=receipt)
    for decision in evidence['s1_decisions']:
        row = candidate(decision.get('entry_key'))
        row.setdefault('strategy', 's1' if decision.get('entry_key', '') and
                       decision['entry_key'].startswith('s1:') else None)
        row.setdefault('symbol', decision['symbol'])
        row['decisions'].append(decision)
    for decision in evidence['decisions']:
        detail = decision.get('detail') or {}
        outcome = detail.get('outcome') or {}
        key = detail.get('entry_key') or outcome.get('entry_key')
        row = candidate(key)
        row.setdefault('symbol', decision.get('symbol'))
        row.setdefault('session', detail.get('session_open') or detail.get('open_at'))
        row.setdefault('strategy', 'opening_range' if decision['kind'].startswith('opening_range') else 'legacy_s3')
        row['decisions'].append({k: decision.get(k) for k in ('id', 'at', 'kind', 'reason')})
    for close in evidence.get('closes') or []:
        row = candidate(close.get('entry_key'))
        row.setdefault('symbol', close.get('symbol') or close.get('s1_exit_symbol'))
        if close.get('entry_key'):
            row['strategy'] = 's1' if close['entry_key'].startswith('s1:') else strategy(close)
        else:
            row['strategy'] = None
        cash = _cash(close)
        row['closes'].append({**{k: close.get(k) for k in ('deal_id', 'order_id', 'position_id',
                              'executed_at', 'exit_reason', 's1_exit_symbol')},
                              'net': str(cash) if cash is not None else None})
    return {'account': account, 'status': 'observed', 'start': evidence['window_start'],
            'end_exclusive': evidence['window_end'], 'latest_readiness_sample': evidence.get('readiness'),
            's1_complete': evidence.get('s1_complete'), 'continuous_feed_coverage': None, 'history_complete': evidence.get('history_complete'),
            'closes_available': isinstance(evidence.get('closes'), list), 'rows': rows}


def reconcile_statement(path, ledger, account):
    """Join the broker's closing deal ID within one account, never by proximity."""
    import csv
    from decimal import Decimal
    from pathlib import Path

    if f'({account})' not in Path(path).name or ledger.get('account') != account:
        raise ValueError('statement and ledger must identify the requested account')
    matches = {}
    for row in ledger.get('rows') or []:
        for close in row['closes']:
            matches.setdefault(str(close['deal_id']), []).append((row, close))
    deals = []
    seen = set()
    with open(path, encoding='utf-8-sig', newline='') as source:
        if source.readline().strip() != 'Deals':
            raise ValueError('expected cTrader Deals section')
        for receipt in csv.DictReader(iter(lambda: source.readline().strip(), '')):
            deal_id = receipt['Deal ID']
            if not deal_id:
                continue
            if deal_id in seen:
                raise ValueError('duplicate broker closing deal')
            seen.add(deal_id)
            linked = matches.get(deal_id.removeprefix('DID'), [])
            net = Decimal(receipt['Net USD'].replace('\xa0','').replace(' ',''))
            strategy_name = None
            reason = 'no_owned_open_receipt'
            if len(linked) == 1:
                row, close = linked[0]
                if (str(close['order_id']) == receipt['Order ID'] and
                        row.get('symbol') == receipt['Symbol'] and row.get('entry_key')):
                    strategy_name = row.get('strategy')
                    reason = 'matched' if strategy_name else 'unknown_strategy'
                elif row.get('entry_key'):
                    reason = 'conflicting_order_or_symbol'
            elif linked:
                reason = 'ambiguous'
            deals.append({'account': account, 'deal_id': deal_id, 'order_id': receipt['Order ID'],
                          'symbol': receipt['Symbol'], 'side': receipt['Opening direction'],
                          'opened_sgt': receipt['Opening time (UTC+8)'], 'closed_sgt': receipt['Closing time (UTC+8)'],
                          'quantity': receipt['Closing quantity'], 'net_usd': str(net),
                          'strategy': strategy_name, 'attribution': reason})
    return deals
