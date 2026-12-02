"""Count observed daily S3 receipts. No trading code or broker calls."""
from collections import Counter, defaultdict
from datetime import timedelta
from math import isfinite

from .session_evidence import session_evidence
from .breakout_report import ORB_SYMBOLS, opening_range_report, realized_report
from .direction_source import ACCOUNT_ID
from .projection import CORE_SYMBOLS, instant, obj

SIDES = ("buy", "sell", "unknown")
STAGES = ("band_break", "trend_pass", "pullback_confirmation", "submitted", "filled")
CONFIRMED_POLICIES = ("s3_macro_pullback_owner_18407_v1", "s3_macro_pullback_owner_18409_v1")
# arm_window checks the band before impulse, cost, macro and peer in that order.
MARK_FAILURES = {"impulse_below_48bps", "cost_ge_r", "vetoed_by_5d_20d_macro_trend", "peer_coherence"}
PRE_SIGNAL = {
    "CRYPTO_4H_DISABLED_ARM_B", "LIVE_EXECUTION_PAUSED_PRE_QUALIFICATION",
    "outside_native_broker_session_18409", "outside_authorized_entry_session_18407",
    "outside production evaluation window", "human_reserved_symbol", "symbol_retired_from_s3_core",
    "symbol_occupied_by_other_position_or_order", "yield_to_human_position_or_order",
    "human_ownership_book_requires_refresh", "pair_risk_reservation_active",
    "unresolved_s3_symbol",
    "macro_preparation_unavailable", "opening_reference_unavailable", "no_band",
}
OUTCOMES = {"refused", "filled", "partly_filled", "broker_rejected", "unconfirmed",
            "unexpected_broker_answer", "error", "pending", "dispatch_attempted"}
POST_REFUSALS = PRE_SIGNAL | {
    "current_execution_window_unavailable", "peer_unconfigured_or_arm_expired", "entry_retry_cooldown",
    "funding_retry_cooldown", "source_session_already_entered", "pullback_source_day_unavailable",
    "symbol_volume_limits_unavailable", "owner_pause_active", "kelly_fraction_not_positive",
    "confirmed_pullback_proof_unavailable",
}
WRITER_REFUSALS = {
    "ENTRY_PEER_CONFLICT", "ENTRY_PEER_HOLD_BELOW_24BPS", "ENTRY_PEER_HOLD_UNVERIFIED",
    "ENTRY_COST_GE_R", "ENTRY_EXPIRED", "ENTRY_WRITE_WAIT_TIMEOUT", "ENTRY_ACCOUNT_CHANGED",
    "ENTRY_CONNECTION_CHANGED", "ENTRY_QUOTE_UNKNOWN", "ENTRY_COST_UNKNOWN", "ENTRY_FX_UNAVAILABLE",
    "ENTRY_FX_ACCOUNT_MISMATCH", "ENTRY_BROKER_CALENDAR_UNKNOWN", "ENTRY_BROKER_CALENDAR_MISMATCH",
    "ENTRY_BROKER_MARKET_CLOSED", "ENTRY_PULLBACK_BOUND_EXCEEDED", "ENTRY_PULLBACK_PRICE_CHANGED",
    "ENTRY_SIGNAL_CHANGED", "ENTRY_TOUCH_UNVERIFIED", "ENTRY_TURN_UNVERIFIED",
}
HALF_HOUR = timedelta(minutes=30)


def _arm_side(arm):
    long = arm.get("long")
    return ("buy" if long else "sell") if isinstance(long, bool) else "unknown"


def _break_side(detail):
    band, quote = obj(detail.get("band")), obj(detail.get("impulse_quote"))
    lower, upper = band.get("lower"), band.get("upper")
    bid, ask = quote.get("bid"), quote.get("ask")
    if not all(type(v) in (int, float) and isfinite(v) for v in (lower, upper, bid, ask)):
        return "unknown"
    if not (0 < lower <= upper and 0 < bid <= ask and ask - bid <= upper - lower):
        return "unknown"
    mid = (bid + ask) / 2
    if mid > upper:
        return "buy"
    if mid < lower:
        return "sell"
    return "unknown"


def _mark(session_open, observed_at):
    if session_open is not None and observed_at is not None and observed_at >= session_open:
        return session_open + ((observed_at - session_open) // HALF_HOUR) * HALF_HOUR
    return None


def _outcome_reason(status, reason):
    if status != "refused":
        return status
    if isinstance(reason, str):
        code = reason.partition(":")[0]
        if code in POST_REFUSALS or code in WRITER_REFUSALS:
            return code
        if code in ("margin buffer", "external_margin_block"):
            return "margin_refusal"
        if code in ("external_entry_block", "external_pair_entry_block"):
            return "external_exposure"
        if code == "fresh equity unreadable":
            return "equity_unavailable"
    return "other_refusal"


def _admission_counts(consumed, outcomes, notes):
    matched, unpaired = Counter(), Counter()
    reasons = {s: Counter() for s in SIDES}
    for identity in consumed.keys() | outcomes.keys():
        receipts = outcomes.get(identity, set())
        states = {status for status, _ in receipts}
        if not states:
            status = reason = "unresolved"
            notes["consumed_without_same_day_outcome"] += 1
        elif len(states) > 1:
            status = reason = "conflicting_outcomes"
            notes["conflicting_trigger_outcomes"] += 1
        else:
            status = states.pop()
            codes = {code for _, code in receipts}
            reason = codes.pop() if len(codes) == 1 else "conflicting_reason"
        if identity in consumed:
            matched[status] += 1
            reasons[consumed[identity]][reason] += 1
        else:
            unpaired[status] += 1
    return matched, unpaired, reasons


def _count_opening_orders(orders, start, end, stages, notes):
    # A partial and its reconciliation share one opening key. Evaluate the two
    # lifecycle timestamps independently, even for carry-ins across midnight.
    order_groups = defaultdict(list)
    for row in orders:
        key = row.get("entry_key")
        if isinstance(key, str) and key:
            order_groups[key].append(row)
        else:
            notes["missing_order_identity"] += 1
    for key, group in order_groups.items():
        sides = {r.get("side") for r in group if r.get("side") in ("buy", "sell")}
        side = next(iter(sides)) if len(sides) == 1 else "unknown"
        for stage, field in (("submitted", "first_sent_at"), ("filled", "first_fill_at")):
            times = [v for row in group if (v := instant(row.get(field))) is not None]
            if times and start <= min(times) < end:
                stages[side][stage].add(key)
            if stage == "submitted" and not times:
                notes["submission_time_unverified"] += 1
    return bool(order_groups)


def _symbol(rows, orders, start, end, decisions_complete, orders_complete):
    stages = {s: {k: set() for k in STAGES} for s in SIDES}
    failures = {s: defaultdict(set) for s in SIDES}
    pre_signal, notes = Counter(), Counter()
    outcomes = defaultdict(set)
    consumed, qualified, arm_sides = {}, set(), defaultdict(set)
    seen, preparation_seen, signal_seen = set(), False, False

    for row in rows:
        at = instant(row.get("at"))
        if at is None or not start <= at < end:
            continue
        rid = row.get("id")
        if type(rid) is not int or rid <= 0:
            notes["missing_decision_identity"] += 1
            continue
        if rid in seen:
            continue
        seen.add(rid)
        kind = row.get("kind")
        reason = str(row.get("reason") or "").split(" [", 1)[0]
        outer = obj(row.get("detail"))
        registration = outer.get("prereg_hash")
        if not isinstance(registration, str) or not registration:
            registration = None
        detail = obj(outer.get("detail"))
        session = instant(obj(outer.get("session")).get("open"))
        if kind == "s3_preopen":
            preparation_seen = True
            continue
        if kind == "s3_session":
            preparation_seen = True
            if "Err" in obj(outer.get("macro_context")):
                pre_signal["macro_preparation_unavailable"] += 1
            if reason.startswith("session preparation incomplete:") and "Err" not in obj(outer.get("macro_context")):
                pre_signal["session_preparation_incomplete"] += 1
            continue
        if kind == "s3_trigger_outcome":
            trigger_id = outer.get("consumed_decision_id")
            outcome = obj(outer.get("outcome"))
            status = outcome.get("status")
            status = status if isinstance(status, str) and status in OUTCOMES else "unknown"
            if type(trigger_id) is int and trigger_id > 0 and registration:
                outcomes[(registration, trigger_id)].add((status, _outcome_reason(status, outcome.get("reason"))))
            else:
                notes["outcome_missing_identity_or_registration"] += 1
            continue
        if kind in ("s3_skip", "s3_inactive"):
            # cost_ge_r also has an assessment with the original bid, ask and
            # band. The separate skip receipt cannot establish a second mark.
            if reason in PRE_SIGNAL and not outer.get("had_arm") and not detail.get("armed") and not outer.get("armed"):
                pre_signal[reason] += 1
            else:
                notes["other_skip_receipts"] += 1
            continue
        if kind in ("s3_paused", "s3_refused"):
            notes["owner_pause_receipts" if kind == "s3_paused" else "other_refusal_receipts"] += 1
            continue
        if kind == "s3_mark_decision" and reason == "qualified impulse consumed mark":
            signal_seen = True
            mark = instant(outer.get("decision_mark"))
            if registration and session is not None and mark is not None and _mark(session, mark) == mark:
                qualified.add((registration, session, mark))
            else:
                notes["missing_mark_identity"] += 1
            continue
        if kind not in ("s3_pullback_state", "s3_pullback_assessment"):
            continue
        if reason == "armed_pullback" and kind == "s3_pullback_state":
            arm = obj(outer.get("state"))
            origin = instant(obj(arm.get("session")).get("open")) or session
            mark = _mark(origin, instant(arm.get("armed_at")))
            signal_seen = True
            if mark is None or not registration:
                notes["missing_mark_identity"] += 1
                continue
            identity = (registration, origin, mark)
            arm_sides[identity].add(_arm_side(arm))
            qualified.add(identity)
        elif reason == "pullback_trigger_consumed" and kind == "s3_pullback_state":
            # Legacy touch-only policies also wrote this reason.
            if not registration or outer.get("production_policy") not in CONFIRMED_POLICIES:
                notes["unverified_confirmation_policy"] += 1
                continue
            signal_seen = True
            arm = obj(detail.get("armed"))
            side = _arm_side(arm)
            armed_at = instant(arm.get("armed_at"))
            origin = instant(obj(arm.get("session")).get("open")) or session
            identity = (registration, origin, armed_at) if origin and armed_at else ("receipt", rid)
            stages[side]["pullback_confirmation"].add(identity)
            consumed[(registration, rid)] = side
            if side == "unknown":
                notes["confirmation_side_unknown"] += 1
        elif reason in MARK_FAILURES:
            signal_seen = True
            side = _break_side(detail)
            # The decision insert may occur after a slow read crosses a mark.
            # Use the frozen impulse quote's time, not the later insert time.
            mark = _mark(session, instant(obj(detail.get("impulse_quote")).get("received_at")))
            if mark is None or not registration:
                notes["missing_mark_identity"] += 1
                continue
            identity = (registration, session, mark)
            stages[side]["band_break"].add(identity)
            if reason == "peer_coherence":
                stages[side]["trend_pass"].add(identity)
            failures[side][reason].add(identity)
        elif reason == "cost_evidence_unavailable":
            signal_seen = True
            # This occurs after mark_decision but before arm_window. The
            # producer does not persist the original quote or nominal mark.
            notes["band_crossed_without_quote_or_mark"] += 1
        elif reason in PRE_SIGNAL:
            if detail.get("armed"):
                notes["existing_arm_interrupted"] += 1
            else:
                pre_signal[reason] += 1
        elif reason in ("running_impulse_extended", "pullback_zone_touched", "pullback_not_reached_expired",
                        "invalidated_deep_retracement_gt_61_8pct", "invalid_confirmation_state"):
            occurrences = row.get("occurrences", 1) if reason in ("running_impulse_extended", "pullback_zone_touched") else 1
            notes[reason] += occurrences if type(occurrences) is int and occurrences > 0 else 1

    for identity in qualified:
        known = arm_sides[identity] - {"unknown"}
        side = next(iter(known)) if len(known) == 1 else "unknown"
        if side == "unknown":
            notes["qualified_mark_side_unknown"] += 1
        stages[side]["band_break"].add(identity)
        stages[side]["trend_pass"].add(identity)
    admission, unpaired, post_reasons = _admission_counts(consumed, outcomes, notes)

    has_orders = _count_opening_orders(orders, start, end, stages, notes)
    if not decisions_complete and not orders_complete:
        observation = "unavailable"
    elif not decisions_complete or not orders_complete:
        observation = "partial"
    elif signal_seen:
        observation = "signal_observed"
    elif pre_signal:
        observation = "pre_signal_blocked"
    elif has_orders:
        observation = "execution_only"
    elif any(notes[code] for code in ("running_impulse_extended", "pullback_zone_touched",
                                        "pullback_not_reached_expired", "invalidated_deep_retracement_gt_61_8pct")):
        observation = "existing_arm_observed"
    elif preparation_seen:
        observation = "preparation_only"
    else:
        observation = "other_receipts" if seen else "no_receipts"
    result = {
        "observation": observation,
        "pre_signal_blocks": dict(pre_signal) if decisions_complete else None,
        "evaluated_rejections": {s: {k: len(v) for k, v in failures[s].items()} for s in SIDES} if decisions_complete else None,
        "admission_results": dict(admission) if decisions_complete else None,
        "admission_results_unpaired": dict(unpaired) if decisions_complete else None,
        "post_confirmation_reasons": {s: dict(post_reasons[s]) for s in SIDES} if decisions_complete else None,
        "evidence_notes": dict(notes),
    }
    for side in SIDES:
        result[side] = {k: len(v) if (orders_complete if k in ("submitted", "filled") else decisions_complete) else None
                        for k, v in stages[side].items()}
    return result


def _readiness(sample, start, end):
    sample = obj(sample)
    at = instant(sample.get("sampled_at"))
    if at is None or not start <= at < end:
        return None
    fields = ("state", "fresh", "bid_age_ms", "ask_age_ms", "observed_minute_bars", "last_valid_evaluation_ms", "session_open")
    return {"sampled_at": at.isoformat(), "symbols": {
        symbol: {field: obj(values).get(field) for field in fields}
        for symbol, values in obj(sample.get("symbols")).items() if symbol in ORB_SYMBOLS}}


def summarize_direction_evidence(evidence, account=ACCOUNT_ID):
    """Return only aggregate output; count stages in a half-open SGT report day."""
    evidence = obj(evidence)
    start = instant(evidence.get("window_start"))
    end = instant(evidence.get("window_end"))
    usable = (start is not None and end is not None and start < end
              and evidence.get("account_id") == account and evidence.get("status") in ("ok", "partial"))
    decisions_ok = usable and evidence.get("decisions_complete") is True and isinstance(evidence.get("decisions"), list)
    orders_ok = usable and evidence.get("orders_complete") is True and isinstance(evidence.get("orders"), list)
    status = "available" if decisions_ok and orders_ok else "partial" if decisions_ok or orders_ok else "unavailable"
    decisions, orders = defaultdict(list), defaultdict(list)
    for target, name, complete in ((decisions, "decisions", decisions_ok), (orders, "orders", orders_ok)):
        if complete:
            for row in evidence[name]:
                if isinstance(row, dict) and row.get("symbol") in (*CORE_SYMBOLS, *ORB_SYMBOLS):
                    target[row["symbol"]].append(row)
    return {
        "status": status,
        "definitions": {
            "band_break": "Distinct registration / source session / half-hour mark / side with recorded evidence of a break.",
            "trend_pass": "Distinct marks per side reaching the peer check or a qualified arm after the macro filter.",
            "pullback_confirmation": "Distinct consumed confirmed-turn arms in the day. Touches and unconsumed turns are excluded.",
            "submitted": "Distinct opening keys with a first proven submission timestamp in the day.",
            "filled": "Distinct opening keys with a first positive fill observation in the day, including partial fills.",
            "coverage": "Counts measure persisted evidence. Silent in-band quotes, unrecorded evaluations and unconsumed turns are unmeasured. Zero means zero recorded. Null means the collection is unavailable.",
            "rejections": "Distinct session/mark/side by rejection reason. One mark can carry several reasons as quotes change.",
            "admission": "One status per in-day consumption receipt. Outcomes with no matching same-day consumption are separate and may carry in from an earlier day.",
            "blocks": "Pre-signal block counts are distinct diagnostic receipts. The producer suppresses unchanged reasons, so the number of missed trades is unknown.",
        },
        "symbols": {s: _symbol([r for r in decisions[s] if r.get("kind") not in ("opening_range_crossing", "opening_range_decision")],
                               [r for r in orders[s] if not (r.get("entry_key") or "").startswith("s3:orb1:")],
                               start, end, decisions_ok, orders_ok) for s in CORE_SYMBOLS},
        "cash_session_last_observation": session_evidence(start, end, evidence.get("session_samples") or [],
                                                         decisions, orders) if usable else None,
        "readiness": _readiness(evidence.get("readiness"), start, end) if usable else None,
        "opening_range": opening_range_report(decisions, orders, start, end, decisions_ok, orders_ok),
        "realized": realized_report(evidence.get("closes"), evidence.get("history_complete") is True) if usable else None,
    }
