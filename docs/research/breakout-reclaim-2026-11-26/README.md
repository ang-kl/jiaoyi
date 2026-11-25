# Jiaoyi breakout and reclaim experiment

**26 November 2026, Singapore.** The fast reclaim deserves further testing. The current results do not support deploying it or changing the metals reservation. Conventional breakout continuation had negative average returns. Gold, the instrument where the actual overnight reservation is documented, also had negative average reclaim returns in the separate broker sample.

## The requested night

The case window was 25 November 23:00 to 26 November 01:00 SGT. Production recorded four S3 short fills. Live sold silver at 23:34:11 and NAS100 at 23:35:07. Demo sold US500 at 23:54:20 and silver at 00:11:30. Live logged gold skips after the silver fill. The BTCUSD Demo assessments included moves below the session impulse threshold and a broader-trend veto. USDJPY and JPN225 were outside the deployed S3 universe.

I could not obtain timestamped bid and ask updates for that night through the connected services. Production Postgres is private, the deployed HTTP interface exposes no raw tick range, and the searchable research archives contained no quote tape for that date. The 65-minute charts and decision logs do not establish the order of bid/ask changes or hypothetical fill prices. Overnight breakout counts, returns and the opportunity cost of holding silver therefore remain unknown. [Deployed S3 entry rules](https://github.com/ang-kl/jiaoyi/blob/9ebfa223d0b9446b90dde718175659c1bb6dd646/docs/preregistration-2026-11-09-strategy3-macro-pullback-18409.md#L7-L15)

## Broker quote replay on 5 November

I used archived cTrader Demo bid and ask updates on a different date. BTCUSD and JPN225 were tested from 08:20 to 10:20 SGT. USDJPY and XAUUSD were tested from 15:20 to 17:20 SGT. These sessions were taken from an existing research archive that had also been used for an earlier EMA study. The four feeds supplied 179,992 reconstructed two-sided quote timestamps across the full four-hour captures. The chosen two-hour windows contained 94,273 quotes, of which 86,556 had a valid 15-minute lookback. A roughly 14-second gap in each of the BTCUSD and JPN225 feeds forced a fresh warm-up. Every one of the 133 confirmed signals had a subsequent entry quote and a five-minute exit quote. [Archived broker data](https://github.com/ang-kl/jiaoyi/blob/20a5a7ebca963c82e6e0482b93f177feca341b96/docs/Jiaoyi_Fresh_Market_Data_2026-11-05.zip)

The level was the prior 15 completed one-minute bars' midpoint high or low. A continuation stayed beyond the broken level. A reclaim crossed the level back into the range. Both required a spread-sized buffer and two seconds of confirmation. The model entered on the next distinct quote and liquidated five minutes later. A buy paid the ask and sold at the bid. A short did the reverse. Each result below is an average signed price return in basis points (1 bp = 0.01%). These event returns include the quoted spread and give equal weight to each signal. Signals can overlap in time, so their returns are correlated and cannot be added up as an account return.

| Instrument | Reclaims | Mean after spread | Buy reclaims only | Buy reclaim mean | Continuations | Mean after spread |
|---|---:|---:|---:|---:|---:|---:|
| BTCUSD | 15 | +3.32 bp | 5 | +10.21 bp | 6 | −1.99 bp |
| JPN225 | 20 | +2.41 bp | 8 | −7.16 bp | 10 | −8.65 bp |
| USDJPY | 12 | +0.07 bp | 3 | +1.77 bp | 23 | +0.39 bp |
| XAUUSD | 26 | −1.77 bp | 15 | −2.95 bp | 21 | −0.01 bp |
| **All signals** | **73** | **+0.72 bp** | **31** | **−1.46 bp** | **60** | **−1.49 bp** |

All five BTCUSD buy reclaims had positive five-minute returns. For JPN225, two of eight buy reclaims were positive. Its positive result across both directions came from the sell reclaims. In gold only four of fifteen buy reclaims were positive. This directional split matters because the charts motivating the experiment showed sharp rebounds.

## Costs, repeated signals and speed

| Measurement | Reclaims | Continuations |
|---|---:|---:|
| Positive after spread | 37 / 73 | 28 / 60 |
| Median return after spread | +0.05 bp | −0.66 bp |
| Mean with an extra 1 bp per side | −1.28 bp | −3.49 bp |
| Positive after those extra costs | 28 / 73 | 17 / 60 |
| Nonoverlapping signals per symbol and pattern | 40 | 31 |
| Mean after spread, nonoverlapping subset | +1.75 bp | −2.78 bp |
| Mean with an extra 1 bp per side, nonoverlapping subset | −0.25 bp | −4.78 bp |
| Median first breach to confirmation | 14.54 s | 5.75 s |
| Median confirmation to next recorded quote | 0.234 s | 0.226 s |

I also attempted a second, cross-venue sample for 3–7 November 2025. The provider rate-limited the tick downloads. The results above use only the cTrader archive.

The extra 1 bp on each side is a sensitivity assumption for additional friction. Actual broker commissions, market slippage and order acknowledgement times were unavailable. The time to the next quote describes the feed. It cannot measure how quickly a broker would acknowledge a real order or how much size was available. When earlier events overlap, the nonoverlapping subset takes the first signal and waits for its five-minute exit before accepting another for that symbol and pattern.

## What this establishes for the reservation decision

The BTCUSD buy reclaim is the most promising direction to carry into a larger independent sample. Five entries on one morning cannot establish a live advantage. The gold results give no empirical reason to make room for every gold rebound at the expense of an open silver position. Instrument costs matter, and the same visual setup had different results by direction.

The five-minute study measures signal quality. Broker minimum lot sizes, account margin, stop distances, overlapping S3 positions, and exit fills would be needed to calculate an equal-risk portfolio return and drawdown. For the overnight metals comparison, reconstruct the actual silver position and its protection, the gold and silver quote feeds, and reservation/ownership transitions. Replay the existing one-leg rule and the proposed risk split with the same total risk, costs and executable sizes. Only then can one estimate the incremental return from giving gold access to capital during the silver trade.

The exact-window input is a separate timestamped bid/ask export per account for **25 Nov 22:44 to 26 Nov 01:06 SGT**. This allows warm-up before 23:00 and exit pricing after 01:00. The package includes a bounded read-only export query, the frozen protocol, individual events, the grouped returns, reproducible Python code and data checksums. No live orders or production configuration changes were made.

## Reproduce the 5 November pilot

From this directory, run the following with Python 3.11 or newer. The scripts use the standard library.

```sh
python3 -m unittest discover -s .
python3 run_pilot.py
```

The pilot verifies the four reconstructed CSVs against the input manifest and writes the per-symbol results, combined event ledger and return summary. The original cTrader archive is already in this repository. To verify the reconstruction independently, run the following from this directory.

```sh
python3 convert_archive.py ../../Jiaoyi_Fresh_Market_Data_2026-11-05.zip reconstructed-input
diff -rq input reconstructed-input
```

[Protocol](protocol.md) · [Input checksums and coverage](input/nov05-input-manifest.json) · [Event ledger](results/event-ledger.csv) · [Return summary](results/return-summary.csv)
