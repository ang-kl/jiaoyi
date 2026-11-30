# 30 November 2026 Pepperstone retest proposal

Run the calculator against a private, authenticated USD account snapshot. Supply the owner's requested login and full cTrader ID independently of the snapshot. The command reads standard input, prints a masked proposal, and has no network or broker order interface. Keep actual snapshots outside the repository.

```sh
python3 ops/monitoring/nov30_retest_preflight.py --login "$LIVE_LOGIN" --account-id "$LIVE_CTID" < "$PRIVATE_SNAPSHOT"
```

## 1. Broker inputs

A snapshot contains the following JSON fields. Use exact decimal strings for prices, money and volume. Missing evidence leaves the proposal unavailable.

| Field | Source and units |
|---|---|
| `as_of` | Timezone-aware timestamp of the current snapshot. The CLI accepts a snapshot up to one minute old to prepare a proposal. |
| `broker`, `login`, `account_id`, `is_live`, `deposit_currency` | Populate from the broker identity and authenticated account. Use the canonical broker name `Pepperstone` after verifying the entity, both account identifiers, a boolean Live flag, and the actual deposit currency. |
| `equity_usd` | Current broker equity including open P&L. |
| `aggregate_room_usd` | Remaining verified account risk capacity after existing positions and reserved risk. |
| `position_limit`, `occupied_and_reserved_slots` | Active slot limit and consumed slots, including in-flight entries. The calculator also applies Jiaoyi's two-slot Live S3 maximum. |
| `symbols` | An object with a `USDJPY` and a `BTCUSD` record, each with the fields below. |

| Per-symbol field | Source and units |
|---|---|
| `min_units`, `step_units`, `max_units`, `units_per_lot` | Verified Pepperstone contract settings in underlying units. Convert cTrader Open API volume in hundredths of a unit to units first. |
| `trade_room_usd` | Verified per-trade cash capacity under the account's stricter applicable limits. |
| `round_trip_fees_usd_at_min` | Estimated total USD fees for the broker minimum, including both sides, minimum commissions, and applicable conversion and financing charges. |
| `stop_slippage_price` | Positive adverse exit allowance in JPY per USD for USDJPY or USD per BTC for BTCUSD. Use broker evidence or a disclosed allowance when seeking approval. |
| `open_positions`, `working_entries` | Counts from the current broker book for this symbol, including manual exposure. |
| `session_attempt` | Reconcile orders and fills. Use `none`, `submitted`, `filled`, or `unconfirmed`. Anything other than confirmed absence of a prior attempt withholds a size. |
| `market` | Optional evidence object described below. Omit to calculate a conditional size while the trigger is pending. |

## 2. Sizing and approvals

The proposal uses 0.25% of equity per ticket and 0.50% combined, limited by the account's available risk capacity. Caps round down to cents. Planned losses round up. The candidate volume is the verified minimum allowed under Jiaoyi's Live S3 sizing policy. A ticket can fit by itself while the two tickets exceed available slots or combined risk.

USDJPY budgets the highest allowed ask of 159.760 and an adverse exit below 159.620. The calculator converts the JPY loss to USD at that stressed exit bid. BTCUSD budgets the lowest allowed bid of 59,170 and an adverse exit above 59,400. Both include the supplied fees. A gap through the stop can increase actual loss beyond the allowance.

## 3. Candle evidence and expiry

When available, supply `market.first_bar_open`, a complete ordered `market.bars` array, and a timestamped executable quote in `quote_at` and `ask` (USDJPY) or `bid` (BTCUSD). Each bar contains timezone-aware `open_at`, `low`, `high` and `close` from the Pepperstone 15-minute feed. Use 18:00 SGT as the earliest evening bar on 30 November and keep the actual observation start across repeated reads. Starting a new export after a missed retest can hide a prior opportunity.

USDJPY requires a full candle after the scheduled 22:45 SGT PMI to close above 159.750, then a different candle to touch 159.750-159.760 and close above 159.750. BTCUSD requires a close below 59,180, then a later touch of 59,170-59,180 and a close below 59,180. The evidence check compares the first retest with a subsequent executable quote no more than two seconds old at snapshot time. It reports what was observed and cannot establish continuous quote coverage between samples.

The entry window ends at 05:00 SGT on 1 December. Owner approval of the actual dollar caps and sizes precedes either submission. At entry, check the live broker book, remaining risk, margin, slots and executable quote again. Keep at most one submission per setup, reconcile any timeout with broker orders and fills, and verify exact broker-side stop and target against the fill.
