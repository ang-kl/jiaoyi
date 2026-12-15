"""Offline comparison of verified Pepperstone midpoint decisions. No orders or fills.

Pass a JSON object per opportunity on stdin. All times are UTC seconds, all
prices are integer ticks. Bars begin immediately after both pivots became known.
The caller supplies the exchange's hourly boundaries, timestamped structural
targets at the first test and first executable evidence after each close.
Missing evidence cannot turn into a zero return or an accepted signal.
"""
import json
import sys


def compare(case):
    bias = case["h12"]
    if not case["symbol"].startswith("PEPPERSTONE:") or bias not in (-1, 1):
        return {"status": "unverified"}
    if case["daily"] == bias:
        arms = ("A", "B")
    elif case["daily"] == 0 and case["h4"] == bias:
        arms = ("D",)  # Never relax direction and timing in the same comparison.
    else:
        return {"status": "unaligned"}
    low, high = case["range"]
    if not 0 < low < high:
        raise ValueError("invalid frozen range")
    prev = case["known"]
    result = {}
    frozen = None
    status = "incomplete"

    def decision(row, stop, tp1):
        q = row.get("first_quote")
        t = row["end"]
        if not q or not (t <= q["at"] <= case["as_of"]) or q.get("fresh") is not True:
            return "unverified"
        if q["at"] >= case["expiry"]:
            return "expired"
        if q.get("intact") is False:
            return "invalid"
        cost = q.get("round_trip_cost")
        if (q.get("intact") is not True or not 0 < q["bid"] <= q["ask"]
                or type(cost) is not int or cost < 0):
            return "unverified"
        entry = q["ask"] if bias == 1 else q["bid"]
        risk = bias * (entry - stop) + cost
        reward = bias * (tp1 - entry) - cost
        if bias * (entry - stop) <= 0 or reward <= 0:
            return "invalid"
        return "qualifies" if reward >= 2 * risk else "below_2R"

    for row in case["bars"]:
        t = row["end"]
        if t > case["as_of"] or t >= case["expiry"]:
            break
        if t != prev + 900 or not row["low"] <= row["close"] <= row["high"]:
            break
        prev = t
        if row["low"] < low or row["high"] > high:
            status = "broken_range"
            break
        if frozen is None:
            extreme = row["low"] if bias == 1 else row["high"]
            if bias * (2 * extreme - low - high) >= 0:
                continue
            targets = row.get("targets")
            if not targets or len(targets) != 2 or row.get("targets_known", t + 1) > t:
                break
            tp1, tp2 = targets
            if bias * (tp2 - tp1) <= 0 or bias * (2 * tp1 - low - high) <= 0:
                break
            stop = extreme - bias
            frozen = {"first_test": t, "stop": stop, "tp1": tp1, "tp2": tp2}
        elif ((row["low"] <= stop or row["high"] >= tp1) if bias == 1 else
              (row["high"] >= stop or row["low"] <= tp1)):
            status = "prior_touch"
            break
        if bias * (2 * row["close"] - low - high) > 0:
            for arm in arms:
                if arm not in result and (arm == "B" or row["hour_end"]):
                    result[arm] = {"signal": t, "decision": decision(row, stop, tp1)}
        if len(result) == len(arms):
            status = "observed"
            break
    if status == "incomplete" and case["as_of"] >= case["expiry"] and prev + 900 >= case["expiry"]:
        status = "expired"
    return {"status": status, "frozen": frozen, "arms": {k: result.get(k) for k in arms}}


if __name__ == "__main__":
    for line in sys.stdin:
        print(json.dumps(compare(json.loads(line)), allow_nan=False))
