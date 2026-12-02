"""Collect one account's S3 direction report's recorded signal and execution evidence."""
import datetime as dt
import json
from pathlib import Path
import subprocess

from .sql_evidence import MAX_OUTPUT, _clock, _environment

ACCOUNT_ID = 46130058
ACCOUNTS = {'demo': ACCOUNT_ID, 'live': 43002148}
SQL_PATH = Path(__file__).with_suffix('.sql')


def _unavailable(reason):
    return {'status': 'unavailable', 'reason': reason}


def collect_direction_evidence(env, start, end, account=ACCOUNT_ID, *, ledger=False):
    """Read one bounded repeatable snapshot. Receipt times use the application's clock."""
    try:
        start, end = _clock(start), _clock(end)
        if not dt.timedelta(0) < end - start <= dt.timedelta(days=1):
            return _unavailable('invalid_direction_window')
    except (ValueError, TypeError, OverflowError):
        return _unavailable('invalid_direction_window')
    if account not in ACCOUNTS.values():
        return _unavailable('direction_account_unverified')
    connection = env.get('LIVE_MONITOR_DATABASE_URL')
    if not connection:
        return _unavailable('live_monitor_database_url_missing')
    try:
        pg_env = _environment(connection, 4500)
        pg_env['PGAPPNAME'] = 'jiaoyi-direction-report'
        result = subprocess.run(
            ['psql', '-X', '-q', '-A', '-t', '-w', '--set=ON_ERROR_STOP=1',
             '--set', f'ledger={str(ledger).lower()}', '--set', f'account={account}', '--set', f'since={start.isoformat()}', '--set', f'until={end.isoformat()}'],
            input=SQL_PATH.read_text(), text=True, capture_output=True, env=pg_env,
            timeout=5, check=False)
        if result.returncode:
            return _unavailable('readonly_query_failed')
        if len(result.stdout.encode()) > MAX_OUTPUT:
            return _unavailable('evidence_output_limit')
        payload = json.loads(result.stdout)
        if not isinstance(payload, dict) or payload.get('transaction_read_only') != 'on':
            return _unavailable('readonly_evidence_invalid')
        if payload.get('verified_account') != account:
            return _unavailable('direction_account_unverified')
        if payload.get('decisions_complete') is False or payload.get('orders_complete') is False:
            return _unavailable('evidence_row_limit')
        if (payload.get('decisions_complete') is not True or payload.get('orders_complete') is not True
                or not all(isinstance(payload.get(k), list) for k in ('decisions', 'orders'))):
            return _unavailable('readonly_evidence_invalid')
        return {'status': 'ok', 'account_id': account, 'window_start': start.isoformat(),
                'window_end': end.isoformat(), 'decisions_complete': True, 'orders_complete': True,
                'session_samples': payload.get('session_samples') or [],
                'readiness': payload.get('readiness'), 'decisions': payload['decisions'], 'orders': payload['orders'],
                's1_receipts': payload.get('s1_receipts') or [], 's1_decisions': payload.get('s1_decisions') or [],
                's1_complete': payload.get('s1_complete') is True,
                'closes': payload.get('closes') if payload.get('closes_complete') is True else None,
                'history_complete': payload.get('history_complete') is True}
    except FileNotFoundError:
        return _unavailable('readonly_psql_unavailable')
    except subprocess.TimeoutExpired:
        return _unavailable('readonly_query_timeout')
    except (ValueError, TypeError, KeyError, OSError, OverflowError):
        return _unavailable('readonly_evidence_invalid')
