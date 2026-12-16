# No. 18675 - Opening-range expected-margin prewarming

**1. What changed.** The account preparation worker now includes the actual gross volumes of held positions and outstanding opening orders in cTrader expected-margin requests. A fresh stop-distance estimate also lets the worker warm the anticipated risk-sized volume of a Demo candidate when the contract is quoted in the account deposit currency. Live already sizes these entries at the broker minimum. A changed Demo size or an unsupported currency conversion falls back to the normal exact-price request. Per-admission diagnostics report cache hits, misses and their causes, margin RPC batches, batch durations and local book validation time.

**2. When the estimates can be used.** The worker uses at most three concurrent margin requests and nine symbols per refresh. It gives precedence to predicted candidates and occupied symbols over idle candidates. Estimates are broker-issued and keyed by symbol and exact volume. The dispatch path rechecks the account, book revision, generation, cache expiry and quote deadline. Fresh ownership, limits, risk, margin and sizing checks retain the final decision. The test below exercised both a changed volume and a fully cached refusal at the 250% margin floor. The existing signal thresholds and two-second freshness limit apply.

**3. Measured result.** The fixture modeled Demo with six open S1 positions, a risk-sized BTCUSD candidate and 800 ms per broker expected-margin request. Each observation began with a new disposable database and simulated account. The clock starts with the crossing quote after background preparation and stops when the simulated broker receives the order request. It excludes advance preparation and broker fill time.

| Case | Observations |
|---|---|
| Three-wide production prewarmer, final code | 20/20 below 1,000 ms. Median 138.5 ms, nearest-rank p95 290 ms, maximum 481 ms. All 20 had 7 exact cache hits and 0 dispatch-time margin requests. |
| Candidate size changed | The writer used the six existing estimates, requested the candidate's new volume and recorded a volume mismatch. The focused run measured an 804 ms RPC batch. |
| Account below its margin floor | All seven margin estimates were present. The simulated broker received zero orders. |
| Minimum-volume control in the original diagnostic | Seven misses, four dispatch-time batches, refusal after 3,363 ms. The separate control with slow mandatory account reads still expired even with exact margin estimates. |

The final 20 dispatch times in run order were 139, 128, 246, 119, 258, 212, 116, 106, 114, 138, 276, 147, 481, 154, 290, 180, 129, 95, 99 and 99 ms. An earlier 20-run series before adjusting request priority measured 148 ms at p95. Both are local results. Production cache-hit rate, quote-to-send p95, fills and P&L are unmeasured. [Original diagnostic](https://drive.google.com/file/d/12Lz6FBKOw0AMczWRdXqmVYwwek6lPkor/view)

**4. Reproduction.** Run the following on a disposable local PostgreSQL instance with its connection in `DATABASE_URL`. Use one measured crossing per test invocation. Cargo uses the lockfile and the test constructs all broker responses locally.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUST_TEST_THREADS=2 cargo test --workspace --locked
for run in $(seq 1 20); do
  cargo test -p jiaoyi --locked --test strategy3 -- \
    --exact opening_range::orb_book_prewarm_dispatches_six_s1 --nocapture --test-threads=1 || exit 1
done
```

## Follow-up 18804 - Rolling entries with seven existing positions

Three recorded BTCUSD attempts needed four sequential batches of margin
requests during dispatch. Each missed seven held-symbol estimates and one
candidate size. The original counters group absent and expired estimates
together for held symbols. They cannot identify the cause of each miss.
A later refusal also reported a stale bid on a conversion needed for the
existing book. That quote still has to pass the conversion checks.

The background worker starts at second 52 of the minute. Once a rolling
range qualifies as compressed, it can price a hypothetical one-tick
crossing for sizing, even while price remains inside. Only a real crossing
can generate a signal. The worker asks the broker for up to two adjacent
volume steps in either direction in the same request. A reused estimate
must last through the new five-second book. Its original 60-second expiry
never moves. The actor still sizes at the real crossing and needs the
exact volume. The three concurrent requests and nine-symbol budget apply.

For an occupied book the actor reads balance and unrealized P&L under
the account lock at the crossing. Only that attempt can reuse those
marks. The worker's original snapshot stays unchanged. The final broker
book and balance checks run alongside any independent conversion calendar
reads. An account change, expired quote, invalid conversion or failed
250% stressed margin check still prevents a send. Compare
`prepared_symbols` and `estimates_expired_at_crossing` with the per-symbol
miss reasons in `ORB margin diagnostics`.

### Simulated dispatch results

The fixture uses seven S1 holdings, a BTCUSD estimate one volume step away
from the final size, estimates with 1.5 seconds left before renewal, 440 ms
margin RPCs and 380 ms account reads during dispatch. Times start at quote
injection and end at arrival at the simulated broker. They exclude advance
preparation, acknowledgements and fills.

| Fixture | Samples | Median | Nearest-rank p95 | Maximum | Margin RPCs at dispatch |
| --- | ---: | ---: | ---: | ---: | ---: |
| Refreshed estimates, first run | 20 | 820.5 ms | 871 ms | 902 ms | 0 |
| Refreshed estimates, repeat | 20 | 808.5 ms | 868 ms | 893 ms | 0 |

All 40 runs used eight exact estimates. The minimum-size control missed
eight estimates and expired after 2,599 ms with no send. A separate
six-position control with cached margins and 1,200 ms account reads
also expired without sending. These observations do not establish a
production p95 or the profitability of any missed trade.

Use a disposable PostgreSQL instance with `DATABASE_URL` set for SQLx.
The two series above used separate invocations for each observation.

```sh
cargo test --locked -p jiaoyi --test strategy3 -- opening_range:: --test-threads=1
for run in $(seq 1 20); do
  cargo test --locked -p jiaoyi --test strategy3 -- \
    --exact opening_range::seven_held_refreshes_dying_receipts_and_handles_one_step_drift \
    --nocapture --test-threads=1 || exit 1
done
```

### Interpreting the Sydney cost check

For AUS200 and other opening ranges, the 90-day sample can now recover
missing execution prices from broker deal history for a matched opening
order, position, side, account and symbol. Count each deal once. Reject
conflicting prices, quantities or incomplete totals. The sample exposes
`orders_completed_from_deal_history`. Entry slippage uses the measured
adverse 95th percentile only after 30 distinct UTC trading dates in the
same account, instrument and session. Below that minimum the 3.74 bp
entry allowance remains in effect. The exit allowance stays at 3.74 bp.

Compare `pricing.entry_slippage_ceiling_bps` with `pricing.entry_bps`.
The ceiling is exclusive because total cost must stay below the initial
risk distance. A nonpositive ceiling means even a zero entry allowance
would fail. The first markout can include `entry_latency_proxy`, a signed
same-side quote move observed 1 to 2 seconds after the crossing. It
cannot establish a fill and never enters the reserve calculation.
