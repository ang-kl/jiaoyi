# Superluminal breakout research follow-up

**Subsequent exit test.** On 104 matched entries, the three-bar trailing exit averaged -4.85 bp against -0.74 bp at five minutes. The follow-up decision is to observe breakouts and retain deployed stop management. [Paired results and verification instructions](trailing-exit/README.md)

**26 November 2026 · Singapore.** Retain the current Live reservation. The 5 November broker replay provides evidence for testing whether a position can survive a pullback and capture a longer move. Across the original four markets, two-hour sell reclaims gained 12.44 basis points (bp) on average while buy reclaims lost 4.94 bp. Both results came from a single date. The overnight gold opportunity and its cost relative to holding silver remain unmeasured.

## The 5 November baseline

The original pilot used separate cTrader Demo bid and ask updates for BTCUSD, JPN225, USDJPY and XAUUSD. It froze a range defined by the preceding 15 completed minutes and required two seconds of confirmation. A continuation held beyond the breached edge. A reclaim reversed back inside the range. A buy entered at the next ask and exited at the bid, with the sides reversed for a short. Returns below are signed price changes after the observed spread. Trades can overlap, commissions and fill slippage are unknown, and a broker may fill differently from the simulated next quote.

All 133 original entries had five-minute exit prices. The 73 reclaims averaged **+0.72 bp** and the 60 continuations averaged **−1.49 bp**. An assumed additional 1 bp per side reduced those means to −1.28 and −3.49 bp respectively. [Original pilot and full methodology](../README.md)

## Would an earlier exit protect against a failed breakout?

Keep entries and the five-minute deadline fixed. Exit a long when the bid drops below the original frozen level minus its buffer, or a short when the ask rises above the level plus its buffer. Compare the first adverse quote with the last quote of a completed one-minute candle. The tick rule executes on the next distinct quote. The candle rule executes on the first quote at or after the minute boundary, with the closing observation and execution quote each within two seconds of that boundary.

| Matched entries | Count | Five-minute exit | First adverse quote | One-minute stop-close |
|---|---:|---:|---:|---:|
| Continuation | 60 | −1.49 bp | −1.87 bp | −1.49 bp |
| Reclaim | 71 | +1.41 bp | −1.41 bp | −0.65 bp |
| **All** | **131** | **+0.08 bp** | **−1.62 bp** | **−1.04 bp** |

The three-way comparison excludes two JPN225 buy reclaims whose five-minute paths contained quote gaps over ten seconds. All three columns use the remaining 131 entries. The candle rule exited 80 early. Relative to the five-minute exit, it improved 35 results, worsened 45 and left 51 unchanged. The worst individual return improved from −27.90 to −19.64 bp. These are individual trade losses. Measuring portfolio drawdown requires position sizes, concurrent exposures and a time-ordered equity curve.

## Did the same entries improve with more time?

All 133 entries could be marked through 60 minutes, 118 through 120 minutes, and 58 through 180 minutes. Zero had sufficient follow-through at 240 or 360 minutes. The table uses the **same 118 entries in every column**. Long-horizon marks require an observable exit quote at the relevant deadline. They do not establish that a real stop or margin rule would have allowed the position to remain open.

| Original four-market sample | Entries | 5 min | 15 min | 30 min | 60 min | 120 min |
|---|---:|---:|---:|---:|---:|---:|
| Buy reclaim | 30 | −2.02 | −24.22 | −15.00 | −9.21 | −4.94 |
| Sell reclaim | 35 | +3.34 | +2.69 | +8.71 | +11.21 | +12.44 |
| Continuation, both directions | 53 | −1.68 | +6.15 | +3.91 | +1.54 | −0.71 |

**NAS100 extension.** The same signal rules produced 63 entries on the separate NAS100 capture, with 56 observable at every horizon through two hours. On those 56 entries, the 33 continuations averaged +8.84 bp at five minutes and +13.75 bp at two hours. The 23 reclaims averaged −19.06 bp and −26.92 bp respectively. Across both setups, two-hour buys averaged −105.35 bp and sells +85.78 bp. The direction of the market on this one date materially influenced the result. HYPEUSD has no archived 5 November tape in this collection.

## What the 25–26 November charts establish

| Symbol | Highlighted interval (SGT) | Duration | Marked rise |
|---|---|---:|---:|
| BTCUSD | 22:45–03:15 | 4 h 30 min | 5.55% |
| HYPEUSD | 22:30–04:55 | 6 h 25 min | 10.84% |
| NAS100 | About 00:45–03:30 | 2 h 45 min | 4.27% |
| XAUUSD | 23:30–05:25 | 5 h 55 min | 4.57% |
| USDJPY | 01:00–04:15 | 3 h 15 min | 0.36% |

The retrospective chart measurements describe five rises during one overnight episode. Every highlighted endpoint falls after the original 01:06 SGT export cutoff. The extended case needs broker quotes **25 November 22:00 through 26 November 07:40 SGT** plus synchronized position and reservation records. That interval allows warm-up, entries through 01:30 and six hours of follow-through. For gold, the reviewer also needs silver's quotes and reservation transitions. The available production observations establish that gold was skipped while silver held the reservation. They cannot establish when an actionable gold buy would have occurred or its attainable return. The wider overnight test remains pending.

## Proposal and status

A proposed shadow detector would record a qualifying signal, an executable quote and the contemporaneous admission reason even when another position occupies the pair. The acceptance case is one qualifying gold breach during a silver reservation, one recorded event, and zero orders. Measure dropped observations and keep storage I/O outside the quote handler.

For independent testing, retain the initial protective stop and size, then compare the fast exit against a slower exit that trails the previous three completed five-minute bars. Predeclare costs, the acceptable drawdown and the primary equal-risk portfolio outcome before scoring new sessions. This publication delivers the research and the proposal. Implementation and a Live rollout require subsequent decisions. [Owner proposal](OWNER_PROPOSAL.md)

## How to use the review package

1. Give the reviewer the prompt and blind ZIP first. Its 722,524 timestamped side updates cover the original four markets, NAS100, and the ETHUSD, XAGUSD and US500 peer markets. It also contains input checksums and chart labels. [Reviewer prompt](PROMPT.md) · [Blind inputs](01_blind_inputs.zip)
2. Ask the reviewer to save their code, assumptions and first event ledger before opening the answer key or the reproduction scripts. Reconcile discrepancies at the first differing quote. [Independent review brief](INDEPENDENT_REVIEW.md)
3. Use the second archive for the four-market baseline, stop-close events, holding horizons, NAS100 extension and coverage. Its index documents denominators, censoring and file checksums. [After-run reference](02_after_run_reference.zip) · [Reproduction scripts](scripts/)

After the reviewer's independent run, reproduce the follow-up results with this command from the repository root. Replace the output argument with a new local directory. The CSV paths in that directory correspond to members of the after-run ZIP.

```sh
python3 docs/research/breakout-reclaim-2026-11-26/follow-up/scripts/reproduce.py /tmp/superluminal-results
```
