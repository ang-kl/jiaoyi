# Breakout observation and stop-loss reassessment

**Decision, 26 November 2026.** Collect breakout and reclaim signals independently of the S3 entry decision. Keep the current metals reservation and broker protection. The three-bar trailing exit performed worse than the five-minute research control in each market tested.

## What changed the exit recommendation

The 5 November pilot contained 133 hypothetical entries across BTCUSD, JPN225, USDJPY and XAUUSD. For this comparison every exit policy used the same entries and next executable-side quotes. A continuous path was required from three prior completed five-minute bars through one hour after entry, even for an exit triggered early. Gaps over ten seconds excluded 29 events. The results below include the spread. One basis point (bp) is 0.01%.

| Exit policy | Paired entries | Positive | Mean bp | Median bp | Worst event bp |
|---|---:|---:|---:|---:|---:|
| Five-minute control | 104 | 49 | -0.74 | -0.62 | -27.90 |
| One-minute failed-level close | 104 | 32 | -1.20 | -1.26 | -19.64 |
| Three-bar trailing close, one-hour cap | 104 | 26 | -4.85 | -3.22 | -37.42 |
| Hold to one hour | 104 | 60 | +0.68 | +1.83 | -30.49 |

The trailing rule ratchets against the previous three completed five-minute bars, using bids for longs and asks for shorts. A strict adverse bar close triggers an exit at the next executable quote. The first test uses the close of the bar containing entry, including when the entry quote is already beyond the initial level. Each side of the bar boundary must have a quote within two seconds. Restricting the cohort to fresh quotes at every boundary left 73 events and no USDJPY entries. On these 73, the trail averaged -6.78 bp and the five-minute exit averaged -1.20 bp. [Full event ledger](events.csv) · [Summary by symbol](summary.csv)

These overlapping entries come from one day. Their returns omit broker-side protective stops, commission, slippage, sizing and competition for the same risk budget. The five-minute exit is the original research control. Production manages two-stage trades with broker protection, a take-profit and a breakeven rule. The positive one-hour mark gives no basis for replacing those exits. A strategy-level comparison needs the deployed policy as its control, identical initial risk, executable prices and fresh sessions. [Original protocol](../../protocol.md)

## What the observer can establish

In the 25-26 November production audit, 36 Live gold reservation messages occurred between the silver opening and closing receipts. The deployed S3 code checks sibling exposure before qualifying a new signal. The missing fact is whether a separately defined research signal appeared during that exposure. Observing both independently can answer that question on future covered sessions. The 5 November replay cannot recover the missing overnight tick tape.

The observer is off by default. In an enabled Jiaoyi process, `JIAOYI_BREAKOUT_SHADOW=true` starts an independent subscriber to each S3 session's existing spot stream. A `breakout shadow signal` record includes the breach, confirmation and next executable quote with their receipt times, prices and a session-scoped event ID. These are simulated entries. Following a broadcast loss, the observer records the number of lost messages, discards its ranges and warms up again. Neither additional subscriptions at the broker nor an order writer are required.

The sibling state comes from a time-stamped sample of the S3 actor's book. At the simulated entry time the observer can report a preceding sample up to two seconds old. Missing, stale or unverifiable evidence yields `unknown`. The field describes the peer at the sampling time. It cannot establish the exact state between samples or whether the deployed strategy would pass its trend, margin, ownership and execution checks.

## Reproduce the exit comparison

From the repository root, write to a fresh local directory and compare both outputs with the committed files.

```sh
study=docs/research/breakout-reclaim-2026-11-26/follow-up
out=$(mktemp -d)
python3 "$study/scripts/trailing_exit.py" "$out"
diff -u "$study/trailing-exit/events.csv" "$out/events.csv"
diff -u "$study/trailing-exit/summary.csv" "$out/summary.csv"
```

To check the compiled observer against the published event ledger, put the repository's Rust toolchain on your path and run `python3 "$study/scripts/verify_shadow_detector.py"`. The four feeds contain 347,540 single-side updates. The comparison checks all 133 events, including their side, level, buffer, breach time, confirmation time, hypothetical entry time and bid/ask at each stage. Reproducing those events tests implementation fidelity. Establishing a trading advantage requires independent sessions.
