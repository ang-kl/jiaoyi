"""Calculate a read-only two-ticket proposal from a private Pepperstone snapshot.

Run with --help for the two account identifiers to verify.
Input fields and their units are described in nov30_retest_preflight.md.
"""

import argparse
import json
import sys
from datetime import datetime, timedelta, timezone
from decimal import Decimal, InvalidOperation, ROUND_CEILING, ROUND_FLOOR

D = Decimal
CENT = D("0.01")
SGT = timezone(timedelta(hours=8))
SESSION_START = datetime(2026, 11, 30, 18, tzinfo=SGT)
EXPIRY = datetime(2026, 12, 1, 5, tzinfo=SGT)
# Values are (side, lower entry, upper entry, stop, target) in quote currency.
SETUPS = {
    "USDJPY": ("buy", D("159.750"), D("159.760"), D("159.620"), D("159.980")),
    "BTCUSD": ("sell", D("59170"), D("59180"), D("59400"), D("58800")),
}


def amount(value, name, *, positive=False):
    if isinstance(value, bool):
        raise ValueError(f"invalid {name}")
    try:
        number = D(str(value))
    except InvalidOperation as exc:
        raise ValueError(f"invalid {name}") from exc
    if not number.is_finite() or number < 0 or (positive and number == 0):
        raise ValueError(f"invalid {name}")
    return number


def whole_count(value, name):
    if type(value) is not int or value < 0:
        raise ValueError(f"invalid {name}")
    return value


def cents_down(value):
    return value.quantize(CENT, rounding=ROUND_FLOOR)


def market_evidence(symbol, market, observed):
    """Describe the first retest in a continuous broker candle export."""
    if market is None:
        return "pending - no broker candle and quote evidence"
    side, lower, upper, _, _ = SETUPS[symbol]
    start = datetime.fromisoformat(market["first_bar_open"])
    if (start.utcoffset() is None or start < SESSION_START or start > observed
            or start.minute % 15 or start.second or start.microsecond):
        raise ValueError("invalid first M15 bar boundary")
    first_allowed = datetime(2026, 11, 30, 22, 45, tzinfo=SGT) if side == "buy" else start
    expected = start
    breakout = False
    retest = None
    if not isinstance(market["bars"], list):
        raise ValueError("expected an array of broker M15 bars")
    for bar in market["bars"]:
        opened = datetime.fromisoformat(bar["open_at"])
        closed = expected + timedelta(minutes=15)
        if opened != expected or opened.utcoffset() is None or closed > observed:
            raise ValueError("M15 series contains a gap, duplicate or uncompleted bar")
        lo, hi, close = (amount(bar[k], k, positive=True) for k in ("low", "high", "close"))
        if not lo <= close <= hi:
            raise ValueError("inconsistent M15 prices")
        expected = closed
        if opened < first_allowed:
            continue
        beyond = close > lower if side == "buy" else close < upper
        if breakout and retest is None and beyond and lo <= upper and hi >= lower:
            retest = closed
        if beyond:
            breakout = True
    if expected + timedelta(minutes=15) <= observed:
        raise ValueError("missing completed M15 bars at end of export")
    if retest is None:
        return "pending - awaiting retest" if breakout else "pending - awaiting breakout"
    if retest != expected:
        return "skipped - first retest already passed without a verified entry"
    price_side = "ask" if side == "buy" else "bid"
    if market.get("quote_at") is None or market.get(price_side) is None:
        return "pending - missing executable quote after retest"
    quote_time = datetime.fromisoformat(market["quote_at"])
    if (quote_time.utcoffset() is None or not retest <= quote_time <= observed
            or observed - quote_time > timedelta(seconds=2)):
        return "pending - no fresh executable quote after retest"
    quote = amount(market[price_side], "executable price", positive=True)
    if not lower <= quote <= upper:
        return "skipped - executable price outside band after retest"
    return "two candle conditions and quoted entry band matched in supplied evidence"


def minimum_ticket(symbol, spec, cap, combined, free_slots):
    side, lower, upper, stop, target = SETUPS[symbol]
    units = amount(spec["min_units"], "min_units", positive=True)
    step = amount(spec["step_units"], "step_units", positive=True)
    maximum = amount(spec["max_units"], "max_units", positive=True)
    lot = amount(spec["units_per_lot"], "units_per_lot", positive=True)
    if units > maximum or units % step:
        raise ValueError(f"{symbol}: inconsistent broker volume limits")
    slip = amount(spec["stop_slippage_price"], "stop_slippage_price", positive=True)
    fees = amount(spec["round_trip_fees_usd_at_min"], "round_trip_fees_usd_at_min")
    # Entry spread is already in the allowed executable ask/bid. Budget the
    # least favourable allowed entry and an adverse executable stop fill.
    if side == "buy":
        exit_price = stop - slip
        if exit_price <= 0:
            raise ValueError("invalid stressed USDJPY stop")
        # A JPY loss is paid from a USD account at the stressed USDJPY bid.
        price_loss_usd = units * (upper - exit_price) / exit_price
    else:
        price_loss_usd = units * (stop + slip - lower)
    loss = (price_loss_usd + fees).quantize(CENT, rounding=ROUND_CEILING)

    exposure = whole_count(spec["open_positions"], "open_positions")
    working = whole_count(spec["working_entries"], "working_entries")
    reasons = []
    if spec["session_attempt"] not in ("none", "submitted", "filled", "unconfirmed"):
        raise ValueError(f"{symbol}: unknown session attempt state")
    if spec["session_attempt"] != "none":
        reasons.append("prior session submission or unresolved outcome")
    if exposure or working:
        reasons.append("existing position or working entry on symbol")
    if free_slots == 0:
        reasons.append("live position limit")
    if loss > cap or loss > combined:
        reasons.append("broker minimum exceeds remaining cash budget")
    return {
        "side": side, "entry_band": [str(lower), str(upper)],
        "sl": str(stop), "tp": str(target), "cap_usd": str(cap),
        "minimum_lots": str(units / lot), "minimum_planned_loss_usd": str(loss),
        "proposed_units": None if reasons else str(units), "reasons": reasons,
    }


def proposal(snapshot, now, login, account_id):
    observed = datetime.fromisoformat(snapshot["as_of"])
    if observed.utcoffset() is None or now.utcoffset() is None:
        raise ValueError("timezone required")
    if not SESSION_START <= observed <= now < EXPIRY:
        raise ValueError("outside session or future snapshot")
    # A proposal is an as-of estimate. A new broker snapshot is needed at send.
    if now - observed > timedelta(minutes=1):
        raise ValueError("snapshot older than one minute")
    if not (login.isascii() and login.isdigit() and account_id.isascii()
            and account_id.isdigit() and len(account_id) >= 4):
        raise ValueError("both complete account identifiers required")
    if (snapshot["broker"] != "Pepperstone" or snapshot["is_live"] is not True
            or str(snapshot["login"]) != login or str(snapshot["account_id"]) != account_id
            or snapshot["deposit_currency"] != "USD"):
        raise ValueError("live broker, account, login or deposit currency mismatch")
    equity = amount(snapshot["equity_usd"], "equity_usd", positive=True)
    room = amount(snapshot["aggregate_room_usd"], "aggregate_room_usd")
    combined = cents_down(min(equity * D("0.005"), room))
    ceiling = whole_count(snapshot["position_limit"], "position_limit")
    used = whole_count(snapshot["occupied_and_reserved_slots"], "occupied_and_reserved_slots")
    free_slots = max(0, min(2, ceiling) - used)
    tickets = {}
    for symbol in SETUPS:
        spec = snapshot["symbols"][symbol]
        tighter = amount(spec["trade_room_usd"], "trade_room_usd")
        cap = cents_down(min(equity * D("0.0025"), tighter, combined))
        tickets[symbol] = minimum_ticket(symbol, spec, cap, combined, free_slots)
        tickets[symbol]["market_evidence"] = market_evidence(symbol, spec.get("market"), observed)
    both_loss = sum(D(t["minimum_planned_loss_usd"]) for t in tickets.values())
    both_fit = (all(t["proposed_units"] is not None for t in tickets.values())
                and free_slots >= 2 and both_loss <= combined)
    return {
        "mode": "proposal_only", "account": f"Live ...{account_id[-4:]}",
        "as_of": observed.astimezone(SGT).isoformat(), "entry_expiry": EXPIRY.isoformat(),
        "equity_usd": str(equity), "combined_cap_usd": str(combined),
        "free_slots": free_slots, "tickets": tickets, "both_fit": both_fit,
        "both_minimum_planned_loss_usd": str(both_loss),
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--login", required=True, help="confirmed Pepperstone live login")
    parser.add_argument("--account-id", required=True, help="confirmed full cTrader account ID")
    args = parser.parse_args()
    try:
        result = proposal(json.load(sys.stdin, parse_float=Decimal), datetime.now(SGT),
                          args.login, args.account_id)
    except (KeyError, TypeError, ValueError, InvalidOperation) as exc:
        sys.exit(f"No proposal: {exc}")
    print(json.dumps(result, indent=2))
