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
