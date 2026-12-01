# Pepperstone JPN225 Tokyo opening fade

**§1. Verdict on 1 December 2026 — collect more data.** The broker replay found zero sessions with both the pre-open signal and an executable, account-qualified round trip. The held-out mean, worst trade and drawdown against an approved account limit are all unavailable. The strategy does not qualify for forward paper trading on this evidence. This package runs entirely offline. [Research specification](https://github.com/ang-kl/jiaoyi/issues/271) · [Reference implementation](https://github.com/ang-kl/jiaoyi/pull/272)

## §2. What the reported edge represents

| Historical period | Observed / scheduled | Mean gross points per trade |
|---|---:|---:|
| Jan–Mar 2026 | 54 / 58 | +5.9 |
| Apr–Jun 2026 | 60 / 61 | +20.54 |
| Jul–Sep 2026 | 61 / 61 | +81.90 |
| Jan–Sep combined | 175 / 180 | approximately +37.42 |

The combined mean weights the published figures by filled trades. Across 175 trades the mean round-trip cost allowance for a +30 net result is approximately **7.42 index points**. Both of the first two quarters fell below +30 even before costs. The 0.20% minimum-move variant reduced the Apr–Sep mean from +51.48 on 121 trades to +26.96 on 75. The baseline therefore fades every non-flat move. December 2025 averaged +26.1 gross over 20 sessions with a different exit at the 09:29 candle close and is excluded from the calculation. All of these periods had already been inspected. This reconciliation uses the published summaries. Their individual broker fills and account costs were unavailable. [Reference report](../jpn225-opening-fade-30-point-target.md)

## §3. What the broker history covers

The inventory covers 26 October through 1 December 2026 inclusive, after the sealed research periods. The JPX calendar contains 25 scheduled sessions across those dates. The three accounts are independent and the two Demo accounts have distinct histories. [Coverage by date and account](coverage.csv) · [JPX calendar](https://www.jpx.co.jp/english/corporate/about-jpx/calendar/)

| Account | Scheduled | No quote export | Export missing both signal minutes | Eligible entries / scored exits | Wins / losses / flats |
|---|---:|---:|---:|---:|---:|
| Live 43002148 | 25 | 25 | 0 | 0 / 0 | 0 / 0 / 0 |
| Demo 46130058 | 25 | 25 | 0 | 0 / 0 | 0 / 0 / 0 |
| Research Demo 49236051 | 25 | 24 | 1 | 0 / 0 | 0 / 0 / 0 |

Per account, October had 5 scheduled sessions, November 19, and December 1. The unit-size and protected versions skipped all 25 in each account. Long and short each had zero filled trades in every month. Mean and median net points, realized maximum drawdown, worst trade, mean after excluding the best trade, and the matched long/short comparison are undefined. There were zero unresolved exits because no entries qualified. Every skip and the reason are in the ledger. The 1,800 ledger rows repeat the same 75 account-dates across 4 scenarios, 2 variants and 3 comparison rules. Blank CSV fields and JSON nulls mean unavailable. [Ledger, scorecards and checksums](broker-replay-results.zip)

## §4. One real execution-cost observation

The genuine 5 November archive for research Demo symbol ID 10006 contains 95,054 raw bid/ask side rows and 47,522 usable timestamp-coalesced executable quotes inside the request. The first quote was at 09:00:00.118 JST. Coverage of the required 08:35–08:59 bid minutes was **0/25**. The archive also lacks the dated fade preparation and entry risk snapshot. The following calculations describe what crossing the quoted market would have cost in each direction. The fade's actual direction and net result are unknown. [Original archive, member data/JPN225.json](../../Jiaoyi_Fresh_Market_Data_2026-11-05.zip)

| Scenario | Entry after 09:00 | Exit after 09:30 | Long points | Short points |
|---|---:|---:|---:|---:|
| Observed spread, baseline latency | 318 ms | 278 ms | −7.00 | −10.50 |
| Double spread, baseline latency | 318 ms | 278 ms | −15.75 | −19.25 |
| Observed spread, slower dispatch | 1,124 ms | 880 ms | −40.70 | +23.20 |
| Double spread, slowest dispatch | 3,126 ms | 2,608 ms | −36.50 | +8.50 |

The baseline crossed 62,627.6 bid / 62,634.6 ask at entry and 62,627.6 bid / 62,638.1 ask at exit. Half the 7.0 entry spread plus half the 10.5 exit spread is **8.75 points** of round-trip friction relative to the two midpoints. That exceeds the 7.42-point historical allowance on this one morning. All four table rows include the corresponding spread exactly once and exclude commission and slippage, whose applicable values were unavailable. This single observation cannot establish the distribution of costs.

## §5. Replay and assumptions

1. Build one-minute bid observations from time-stamped Pepperstone JPN225 broker updates per account. Resolve the first actual bid in the 08:35 JST minute and the final bid strictly before 09:00 in the 08:59 minute. A missing boundary or flat signal skips. A missing interior minute is counted separately. Compare buy-only, sell-only and cash on common eligible dates. Session and symbol identity, broker hours, as-of policy and quote age are checked separately.
2. At 09:00 JST, a rise qualifies a short, a fall a long. Accept the first fresh executable quote after decision plus dispatch latency and before 09:00:05. Both sides must be at most two seconds old. Buy at ask or sell at bid. Recheck the dated book and spread/cost caps at the quote. Scheduled exit is the first fresh opposite quote at or after 09:30 plus modeled dispatch. Track delay, data gaps and unfilled exits. The replay ends the morning at 11:30 JST. An unresolved position blocks subsequent simulated entries for that account and variant.
3. The unit baseline uses one normalized unit and a timed exit. The protected version consumes the registered, side-specific Jiaoyi sizing receipt and a supported attached stop/target policy with the timed exit. A missing or incompatible policy skips. An unobserved gap on a potentially triggered protected path leaves the position unresolved. Index points per trade are independent of position size. Dated commission in round-trip points is charged once and adverse slippage is charged on each market fill. Each experimental arm has its own isolated, persistent session intent in a local SQLite database.
4. Decision/dispatch assumptions are 50/200 ms, 200/800 ms in the slow case and 500/2,500 ms in the combined case. Spread stress doubles observed spreads symmetrically around the midpoint. Combined stress also doubles dated per-side slippage. These latencies are sensitivity assumptions. Neither the model nor the tests send broker orders. [Frozen protocol](protocol.json)

## §6. Qualification and next observation

The chronological evaluation window was fixed on 1 December for **2–30 December 2026**, containing 21 JPX sessions per account. Zero had elapsed at the research cutoff. Collect the two-sided tape from 08:35 JST (07:35 SGT), the 08:40 preparation, its 08:50 readiness decision, and the dated 09:00 admission evidence. Preserve the full through-exit tape, fee schedule, per-side slippage basis, registered position policy, approved drawdown limit and marked account-equity path. A single current equity reading or a per-trade risk cap cannot establish drawdown compliance. The frozen decision requires a mean of at least +30 net points and positive expectancy under spread and latency stress. [Scheduled UTC export windows](prospective-sessions.csv) · [Evidence contract and read-only export](inputs.md)

The research recorder now captures each account's T−20 preparation and T−10 readiness check for JPN225 independently of the legacy S3 macro peer map. It uses the account's stored Pepperstone contract, the existing seven-day spread query, and the local receipt time of each side when replaying the Tokyo morning. The recorder and replay run locally with a read-only database connection. The original 1 December archive and study decision retain their original provenance. [Running the recorder](inputs.md#7-prospective-read-only-capture)

## §7. Reproduction

Run with Python 3.11+ and an IANA timezone database from the repository root. The default replay reads the committed broker archive and requires no login, network or database. The cutoff refers to Tokyo date after the cash morning has ended.

```sh
python3 ops/research/jpn225_fade_study.py --as-of 2026-12-01 --out /tmp/jpn225-fade
unzip -p docs/research/jpn225-fade/broker-replay-results.zip SHA256SUMS | awk '$2 != "summary.json"' > /tmp/jpn225-fade/previous-tables.sha256
(cd /tmp/jpn225-fade && sha256sum -c previous-tables.sha256)
python3 -m unittest discover -s ops/research -p 'test_jpn225_fade*.py' -v
```

For the optional SQL integration test, supply a disposable local PostgreSQL 16 container. The test uses temporary fixtures and invokes the read-only export. The other tests exercise quote ordering, bid/ask fills, contracts and costs, historical versus future receipts, timed and protected exits, unresolved exposure and restart deduplication.

```sh
docker run --rm -d --network none --name jpn225-fade-test -e POSTGRES_HOST_AUTH_METHOD=trust postgres:16
until docker exec jpn225-fade-test pg_isready -U postgres >/dev/null; do sleep 1; done
JPN225_FADE_TEST_PG=jpn225-fade-test python3 -m unittest discover -s ops/research -p 'test_jpn225_fade*.py' -v
docker stop jpn225-fade-test
```

The original 1 December study passed all 16 replay tests including PostgreSQL, plus 8 existing broker-evidence and market-collection tests. All four original outputs matched their archived SHA-256 sums after restarting the same journal. The SQLite file is derived locally and is excluded from the results archive. [Replay engine](../../../ops/research/jpn225_fade.py) · [Study runner](../../../ops/research/jpn225_fade_study.py) · [Tests](../../../ops/research/test_jpn225_fade.py)

The new engine reproduces the original ledger, coverage and scheduled-session CSVs byte for byte. The new summary differs from the saved one only in the engine SHA-256. The protocol hash and every reported score are identical.

The capture revision passed 24 Tokyo replay and capture tests and one Rust integration test. The integration test sent a migrated PostgreSQL recorder export through the actual Python signal reader. It distinguished a print stamped just before 08:35 JST from the first bid stamped inside that minute, verified the permitted side from the broker calendar, and detected a delayed recorder-gap notice. All prices and positions used to verify the collector were synthetic. [Collector](../../../crates/jiaoyi/examples/jpn225_capture.rs) · [Capture and replay tests](../../../ops/research/test_jpn225_fade_capture.py)
