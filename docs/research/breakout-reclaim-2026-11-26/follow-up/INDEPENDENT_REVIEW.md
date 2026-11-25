# Independent review of the Superluminal breakout experiment

**Assignment for the reviewing AI · 26 November 2026 · Reference PR #255**

Determine whether Jiaoyi can identify and trade an intraday breakout or a failed breakout quickly enough to improve results after costs. Run your own experiment. Give the owner a recommendation they can act on: fix a demonstrated defect, test a specific strategy change, or retain the existing behavior. “Superluminal” is the name of the research idea. Establish reaction times from timestamped evidence.

Work in an isolated local checkout or with an owner-provided research packet. Production access is read-only. Keep private code, account records and broker exports in the owner's approved environment. Return a proposal for review. Publishing a PR, changing service configuration, deploying, and sending orders require separate owner authorization.

## 1. Establish whether the original experiment reproduces

Use merge commit `22ffd94a9c3d7dcf6dab52cb492b78bcd5fd50c8`. Start with the written protocol at `docs/research/breakout-reclaim-2026-11-26/protocol.md` and the original cTrader archive at `docs/Jiaoyi_Fresh_Market_Data_2026-11-05.zip`. Expected archive SHA-256 is `b1d1c7b7985440755ce8c115a4c71f6f28d6909a2e4f300891924c7a5cd012d5`. If you have only the four reconstructed CSVs, you can verify signal generation. Mark raw quote reconstruction as unverified.

1. Write your interpretation of the protocol and an independent replay engine before opening the published implementation, report, or results. If you already know the results, disclose that. Timestamp and hash your rules, code and first output. Preserve that first run if a later correction is needed.
2. Rebuild each bid/ask feed in timestamp order, using only information available at that instant. Check instrument identity, price precision, duplicate or conflicting updates, side freshness, crossed quotes and gaps. Reproduce the specified two-hour windows on 5 November: 00:20–02:20 UTC for BTCUSD and JPN225, and 07:20–09:20 UTC for USDJPY and XAUUSD. Include losing, censored and zero-signal cases.
3. Implement both entry patterns in both directions. A continuation holds beyond a prior range edge. A reclaim breaches the edge and then holds back inside. Use the preceding 15 completed minutes, freeze the edge and spread buffer at the breach, confirm on distinct quotes over two seconds, and use a later executable quote for entry. A long pays the ask and exits at the bid. Reverse the sides for a short. Match the protocol's expiry, gap handling and five-minute exit. Document any rule that permits two reasonable interpretations.
4. Only after freezing your output, open the published ledger. Join events by instrument, edge, pattern, direction and breach time. Compare quote coverage, missing/extra events, confirmation and fill timestamps, observable bid/ask prices, exit status, returns and cost sensitivity. Set numerical tolerances before comparison. For any discrepancy, show the first divergent quote and its consequence. A matching pooled average can conceal errors on individual trades.

## 2. Test the specific overnight case and execution speed

The owner identified XAUUSD, BTCUSD, JPN225 and USDJPY between **25 November 23:00 and 26 November 01:00 SGT**. Obtain separate Live and Demo bid/ask exports for **25 November 14:44–17:06 UTC** to cover warm-up and exit pricing. Preserve account and recorder-session boundaries. The 65-minute screenshots identify the case. Use only levels knowable at the time of each historical quote.

For each instrument and direction, report the first eligible breach, confirmation, next executable quote, five-minute result, and any recorded production decision or broker fill. Give the denominator of usable minutes. Distinguish an instrument outside the deployed strategy universe, a signal that never qualified, and a qualifying signal refused at admission. For gold, establish whether the proposed buy **actually qualified during an active silver reservation**, when it qualified, and what it would have cost. The PR’s four-symbol export omits XAGUSD. For this comparison request silver quotes from the same feed and the timestamped silver position, stop, pending-order and reservation transitions. Match each signal to the state that existed at that instant. If the tape or book is missing, identify the smallest missing export, leave affected metrics null, and continue the independent sessions.

Measure breach-to-confirmation and confirmation-to-next-quote from the tape. Where telemetry permits, separately measure quote receipt to decision, decision to send, and send to broker acknowledgement or fill. Give sample counts, timing resolution, clock source, median and 95th percentile. Only subtract timestamps on compatible clocks. Clearly label simulated fills, observed broker fills and unmeasured delays.

## 3. Test whether the idea adds value

- **Freeze a new sample before looking at outcomes.** Specify the venue, instruments, dates, session hours, one primary outcome, cost assumptions and decision threshold. Use multiple disjoint days, including quiet periods and failed breaks. Keep the existing sealed interval of 19 August–5 September 2025 untouched. Treat the 5 November pilot and the chart-selected night as known cases. Reserve fresh, chronologically later sessions for validation of any tuned rule.
- **Make the comparison fair.** Run the existing S3 macro-pullback policy and each proposed policy over the same eligible quotes. Evaluate new symbol coverage separately. Start shadow detection for every qualifying signal, including while risk is reserved. Compare the one-leg policy with a predefined risk split under identical account and group risk budgets, using synchronized positions, margin, lot steps, stop distances, trading costs and the opportunity cost of the incumbent silver trade. If either portfolio cannot be reconstructed, report signal-level evidence separately and leave the portfolio verdict open.
- **Test the execution assumptions.** Report observed spread, commissions where available, the published sensitivity of one extra basis point per side, and at least one plausible implementation-delay scenario with entry at the next available quote. Show results by symbol, direction and session, then pooled. Include counts, median and mean net return, nonoverlapping events, and day-level uncertainty where sample size permits. For a sized portfolio include incremental net P&L and maximum drawdown. State whether the conclusion survives removing its best day.

## 4. Test a stop-close exit for a failed breakout

Run a paired exit experiment with the original entries, sides, entry prices and five-minute deadlines fixed. The owner wants to know whether exiting when a breakout fails preserves capital or cuts off trades that recover. Freeze the invalidation level and buffer at the signal's original breach. A long is invalidated below that level minus its buffer on the bid. A short is invalidated above that level plus its buffer on the ask. Use strict inequalities.

| Exit policy | How to simulate it |
|---|---|
| Five-minute control | Use the original executable-side five-minute exit. |
| First adverse quote | Check every quote from entry. On the first invalidation, close at the next distinct executable quote, capped at the control exit. |
| One-minute stop-close | Use completed UTC minutes. After entry, test the last observed bid or ask strictly before each minute boundary. If that closing quote invalidates the level, exit at the first quote at or after the boundary, capped at the control exit. Otherwise continue to the next boundary or the control exit. |

For the close-based test, the closing quote must be at or after entry. The first eligible boundary comes after entry and strictly before the control exit. Allow up to two seconds from the closing quote to the boundary and from the boundary to the executable quote. Skip and count a stale boundary. For the three-way comparison, exclude and count any entry with a quote gap over ten seconds anywhere between entry and the control exit. Recalculate the control on exactly those same entries.

Return paired changes in net return, early-exit counts, improvements versus deteriorations, the worst individual losses and gains, and a breakdown by pattern, direction and symbol. Distinguish a candle-close exit from a standing broker stop-loss and a stop-and-reverse order. For a deployable version, compare exits with the same broker-side protective stop, size, costs and risk budget in every arm. Model gaps and stop-fill slippage. An opposite position needs its own eligible entry and confirmed prior close. Test new sessions with the chosen rule frozen before recommending any production change.

## 5. Test how much of a multi-hour trend can be captured

The five-minute liquidation in the replication measures early follow-through. Test the separate hypothesis that the same entry can survive initial pullbacks and participate in a multi-hour reversal. The owner marked the following upward ranges on five-minute Pepperstone charts. Times below are read as Singapore time, spanning 25–26 November 2026. The NAS100 clock times are approximate. The marked starts and ends are retrospective annotations; only decision-time quotes and prior completed bars may trigger trades.

| Symbol | Marked interval SGT | Bars | Marked duration | Ruler gain |
|---|---|---:|---:|---:|
| BTCUSD | 22:45–03:15 | 54 | 4 h 30 min | +5.55% |
| HYPEUSD | 22:30–04:55 | 77 | 6 h 25 min | +10.84% |
| NAS100 | About 00:45–03:30 | 33 | 2 h 45 min | +4.27% |
| XAUUSD | 23:30–05:25 | 71 | 5 h 55 min | +4.57% |
| USDJPY | 01:00–04:15 | 39 | 3 h 15 min | +0.36% |

Request **25 November 22:00 through 26 November 07:40 SGT** (25 November **14:00–23:40 UTC**) when the full interval is available. This permits a 30-minute warm-up, entries from 22:30 through 01:30 SGT, and six hours of follow-through after the last entry. Keep the original PR replication windows as their own test. The earlier four-symbol SQL and fixed-window adapter must be adapted offline for this wider extract. Include the five pictured symbols; retain JPN225 for the earlier case. For the portfolio comparison obtain XAGUSD, US500 and any other peer quotes, session-opening reference data, recorded positions and admission state needed by the actual strategy. Verify HYPEUSD broker identity, tradability and coverage separately. If ticks are unavailable, five-minute OHLC can corroborate the move and support a separately labelled bar-close study; report broker fills and intrabar stop sequencing as unknown.

1. Freeze entries, direction, size and initial broker-side protection. First measure spread-inclusive returns at 5, 15, 30, 60, 120, 240 and 360 minutes. At each comparison give per-horizon coverage and the change on exactly the same entries, including losing and censored cases. Report failure to detect an eligible entry separately from failure to hold one. One overnight episode can affect all five instruments; validate on separate dates using the same rule.
2. Compare the five-minute exit against a predeclared trend exit at the same risk. One candidate for longs is a trailing level at the lowest executable bid of the prior three completed five-minute bars, updated only at bar boundaries and allowed only to rise. For shorts, mirror it using the highest ask and a level that can only fall. Set the trail from prior completed bars available at entry, check it on a new quote, and state whether reversal requires a touch or a completed close. Choose that convention before scoring. Keep the broker protective stop active in every deployable arm and account for spreads, slippage, session closures and costs.
3. For every case log first causal entry, entry lag, exit trigger, favorable and adverse excursion after entry, exit gain, and peak-to-exit giveback. Apply identical position and risk limits to overlapping signals. Treat ruler capture as descriptive context; do not choose an entry at the marked low or credit an exit at the marked high. Report net portfolio return, drawdown, and the share of initial losses before large winners alongside the fraction of favorable movement retained.
4. For the documented Live NAS100 short, reconstruct the actual exit. Determine separately when a defensible short exit existed, when a new long would first have qualified, and whether either preceded the marked upswing. Reversing requires its own eligible signal and a confirmed close. Record the opportunity cost of tying up risk in a multi-hour position.

## 6. Propose a code change the owner can review

Trace one qualifying case and one rejected case through the actual quote, strategy, admission and broker-writer paths. Cite the inspected commit, files and functions. Useful starting points in the pinned tree are `crates/jiaoyi-core/src/strategy3/macro_pullback.rs`, `crates/jiaoyi/src/strategy3/fast_entry.rs` and `crates/jiaoyi-ctrader/src/entry_guard.rs`. Confirm the callers and identify where detection, confirmation, reservation and dispatch occur.

| If the evidence shows | Proposal to return |
|---|---|
| A reproducible defect | Supply the shortest quote sequence or state transition that reproduces it, expected and actual behavior, the smallest patch sketch, and a regression test that fails before the fix and passes afterward. |
| A promising signal with uncertain execution or portfolio value | Specify a default-off, shadow-only detector. Define its inputs, signal expiry, deduplication key and fields for quoting costs and reservation reasons. Specify the evidence needed before Demo evaluation. |
| A robust improvement at equal risk | Propose one strategy addition or adjustment. Give entry, sizing, stop, exit, expiry, ownership checks, rollout stages, promotion criteria and rollback trigger. Identify which existing strategy or opportunity gives up risk budget. |
| Weak, inconsistent or unavailable evidence | Recommend retaining the current policy. Identify which result could change that recommendation and the data needed to obtain it. |

## Return to the owner

Deliver a Markdown report, your runnable independent code and commands, an input manifest with hashes and coverage, a timestamped event ledger, and the discrepancy and comparison tables. Open the report with four verdicts: **pilot reproducibility, overnight evidence, executable advantage, and recommended code action**. For each give the strongest supporting number, the principal limitation and your confidence. End with one prioritized change proposal or a reasoned decision to retain the existing strategy.
