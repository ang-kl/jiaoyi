# Can the JPN225 opening fade average 30 net index points?

**Decision on 1 December 2026.** Retain the original fade as the benchmark for the broker-quote replay requested in [issue #271](https://github.com/ang-kl/jiaoyi/issues/271). Reject the proposed 0.20% minimum pre-open move. It reduced the average gross return from 51.48 to 26.96 index points per trade over April–September 2026. A sustained average of 30 net points remains unproven.

## Test design

The research target is the arithmetic mean of signed index points per filled trade after spread, commission and slippage. A single index point is a 1.0 price move. Individual trades close at the scheduled time. This study used neither a 30-point take-profit nor a discretionary exit.

On Tokyo cash sessions, measure the move from the 08:35 JST one-minute open to the 08:59 candle close. On a rise, sell the 09:00 open. On a fall, buy it. Skip a flat signal. Exit at the **09:30 candle open**. In Singapore the observation starts at 07:35 and the simulated position runs from 08:00 to 08:30. The tested refinement requires an absolute pre-open percentage change of at least **0.20%**. We fixed this threshold before reviewing either quarter. Both rules trade only Pepperstone JPN225 at one unit.

## TradingView Deep Backtesting results

| Period | Original trades | Original mean gross points | Filtered trades | Filtered mean gross points |
|---|---:|---:|---:|---:|
| April–June 2026 | 60 | +20.54 | 40 | −25.63 |
| July–September 2026 | 61 | +81.90 | 35 | +87.05 |
| Both quarters combined | 121 | +51.48 | 75 | +26.96 |

The original rule won 65 of 121 trades, with median +27.50 and total +6,228.6 gross points. The filtered rule won 37 of 75, with median −22.50 and total +2,021.8. Combined averages weight each trade equally. On April 7 the feed lacked the 08:35 opening price. All 121 benchmark fills had the expected entry and exit minute on the same Tokyo date, and all 75 filtered trades matched their benchmark fills. The JPX calendar contained 61 sessions in each quarter.

## What it would take to earn 30 net

The original rule could absorb **21.48 points** in mean all-in round-trip costs and still average 30 across these two quarters. It fell short before costs in April–June, and the earlier January–March price-only check averaged +5.9 on 54 observed sessions. For illustration, subtracting a constant 10 points per round trip gives **+41.48** for the original and **+16.96** for the filtered rule over April–September. Historical executable spread, slippage, latency and fees were unavailable in this run. The 10 points are a sensitivity assumption.

Measure realized or replayed net points independently on uninspected dates. Include skipped sessions and late or unfilled orders, month-by-month results and drawdown. Preserve the dated Tokyo cash calendar, check the bid and ask at both boundaries and apply spread once. Treat +30 as a research target; sizing up a trade changes its cash P&L while the index-point move stays the same.

## Reproduction

Use the [Pine strategy](../../research/tradingview/jpn225-tokyo-opening-fade.pine) on standard one-minute candles for **PEPPERSTONE:JPN225**. Run Deep Backtesting from 31 March to 1 October 2026 to cover the UTC boundaries of the fixed Tokyo dates. Run both settings of “Require a 0.20% pre-open move.” Leave simulated commission and slippage at zero to reproduce the gross table. Group closed trades by Tokyo entry date and calculate signed point differences between the simulated entry and exit prices. This is a historical price study. Jiaoyi’s bid/ask validation and account risk gates remain outstanding in #271.

[JPX market holidays](https://www.jpx.co.jp/english/corporate/about-jpx/calendar/index.html)
