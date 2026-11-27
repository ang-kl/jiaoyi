# No. 18617 · Intraday opening-range breakout

**§1. Status.** This model defaults on for the sole allowlisted Live account when Live execution is enabled. A broker simulator exercised its opening and closing orders. The 5 November 2026 quote replay produced zero modeled fills. Daily participation and profitability still require multi-session validation.

**§2. Scope.** The metals are XAUUSD and XAGUSD at 08:00 London and 09:30 New York local time. NAS100 uses 09:30 New York. Exchange-local clocks follow daylight saving. The first five minutes form the range. The replay also accepts 15 minutes for comparison. The entry window lasts a further 90 minutes. The cTrader writer checks the contract calendar for the actual account.

**§3. Entry.** Freeze the highest opening ask and lowest opening bid. A buy requires a fresh bid crossing strictly above the high. A sell requires a fresh ask crossing strictly below the low. Both legs must be at most two seconds old. An opening coverage gap longer than ten seconds invalidates the range. A first crossing after a gap longer than two seconds is missed. This version evaluates the first crossing per symbol and session. A refusal consumes that opportunity. Each eligible London or New York open starts a new range. A stable account, symbol and session key also prevents a second order on retry.

**§4. Protection.** Place the initial stop one quarter of the opening range behind the broken edge, rounded outward to the contract tick. Attach the stop and a full-volume 1.5R target as relative distances on the opening order. Here R is the distance from the triggering executable price to the initial stop. The broker anchors the distances to the fill. Request a full close 45 minutes after the signal or five minutes before session close, whichever comes first. The recorded exit deadline survives reconnects. Broker closures, gaps and slippage can delay a close or change the realized result.

**§5. Admission.** The spread must be at most one quarter of R. The estimated round-trip cost must be below R. The writer checks that the breakout still holds, that the executable quote is within the signal price bound, and that the original receipt deadline still holds. It reads the broker book and margin under the shared admission path. Live uses the broker minimum, the existing per-trade cap and two S3 execution slots, up to 5% aggregate S3 open risk (or the lower configured percentage), and at least 250% projected and stressed margin. Known manual activity on the same symbol, unresolved opening exposure, an owner pause, or insufficient margin can each prevent an entry. A protected external position in the other metal can coexist with a breakout. S1 sibling exposure and the US500 sibling reservation for NAS100 still block. Margin stress includes external exposure.

**§6. Identity and operation.** The broker uses the existing `jiaoyi-s3` execution label. The ledger distinguishes breakout entries by `s3:orb1:`, the policy `opening_range_breakout_18617_v1`, and its own policy fingerprint. Decisions are recorded under `opening_range_decision`. Closed and reconciled fills retain their opening profile. With `JIAOYI_ENABLE_LIVE_EXECUTION=true` and the account selector unset, Jiaoyi uses the only Live worker in its permitted account plan. When there are multiple Live workers, set `JIAOYI_LIVE_OPENING_RANGE_ACCOUNT_ID` to the intended account ID. An explicit `off`, blank, malformed, or unmatched selector disables breakout entries. Demo accounts are ineligible. Both actors read policy at session start. For that account the S1 actor continues managing existing positions and records `LIVE_INTRADAY_ONLY` on new S1 signals. S3 keeps its macro-pullback rule. Other accounts retain their normal rules.

## §7. Replay evidence

The shared CSV archive contains separate historical Demo bid and ask updates. The test verified each input against the archive manifest. USD metals covered the London open and NAS100 covered the New York open on 5 November. The two range lengths use the same three underlying tapes, so the six observations represent one market day. [Source archive](breakout-reclaim-2026-11-26/follow-up/01_blind_inputs.zip)

| Instrument | Five-minute range | Fifteen-minute range |
|---|---|---|
| XAUUSD | Estimated round-trip cost exceeded R | Next quote exceeded the entry price bound |
| XAGUSD | Spread exceeded one quarter of R | Spread exceeded one quarter of R |
| NAS100 | Next quote returned inside the range | Next quote exceeded the entry price bound |

**§7.1. Assumptions.** The replay used price digits 2 for gold, 3 for silver and 1 for NAS100. It evaluated a fill at the first later executable quote, used recorded spread, assumed zero commission as a favorable bound, and applied the production slippage reserve of 3.74 basis points per side. Broker fills, margin, and order latency are unobserved on these tapes. With zero modeled fills, average return per trade, worst trade and time in position are undefined. Neither daily participation nor profitability has been established.

**§7.2. Reproduction.** The following command reproduces gold's five-minute result from the repository root. The final argument is assumed round-trip commission per unit in instrument price units. Change the range argument to 15 for the comparison.

```sh
unzip -p docs/research/breakout-reclaim-2026-11-26/follow-up/01_blind_inputs.zip raw/XAUUSD.csv |
  cargo run --quiet --locked -p jiaoyi-core --example opening_range_replay -- XAUUSD 5 2 0
```

**§8. Forward test.** Freeze the parameters for a multi-session Demo-quote replay. Record all eligible days, dates with missing data, signals, refusal reasons, modeled fills and distinct days with a fill. For filled trades report net R after commission and measured slippage, worst day, holding time and overnight exposure. Compare five and fifteen minutes on matching dates. The current replay uses the next quote as a fill proxy. Broker-simulator tests independently exercise the real order writer and ownership ledger.

**§9. Software verification.** Formatting and workspace Clippy passed with warnings treated as errors. The workspace run passed 780 tests outside the Strategy 3 integration target. One new test in that target replayed four account scenarios into the same database and rewound its clock. After isolating those scenarios in separate databases, the entire target passed 117 tests. Across the final results, 897 tests passed and one manual dispatch benchmark was ignored. Tests used local PostgreSQL 16 and two Rust test threads. The simulated metal trade opened once, carried its broker stop and target, and closed only the owned gold position at the deadline. Separate cases verified the same-symbol manual guard, the margin floor, account selection, the Live execution pause, and continued management of existing S1 positions.
