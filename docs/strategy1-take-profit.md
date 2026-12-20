# Strategy 1 take-profit and protection audit

On the designated Pepperstone Live and Demo accounts, Strategy 1 includes a
relative stop and a broker take-profit (TP) in the **same opening order** by
default. The default TP closes the entire remaining volume at one initial
stop distance (1R) on the profitable side of the actual fill. The stop
continues to trail. The policy leaves entry signals, sizing, margin, daily
loss limits, manual positions and Strategy 3 exit rules unchanged.

| Account | cTrader ID | No account setting for the close percentage |
| --- | --- | --- |
| Pepperstone Live 1251442 | 43002148 | Full-size 1R broker TP |
| Pepperstone Demo 5203012 | 46130058 | Full-size 1R broker TP |
| Other account or environment | Any other combination | Existing trailing policy |

A new position in a previously reviewed symbol follows its own opening plan.
It never inherits an adaptive price or approval from a different position.
For a long filled at 1.27253 with an initial stop distance of 0.02301 the TP
is 1.29554. A short with the same fill and distance has a TP of 1.24952.
These are illustrative gross price levels. Slippage and costs affect net P&L.

## Account settings

Migration 28 added the settings and plan storage. Migration 30 updates only
the catalogue description. No account value or trading permission changes.
Deploying this service version changes the absent-setting behaviour above.
Use the existing reviewed account settings workflow in
`config/settings-changes.json` for each approved account separately.

| Key | Meaning |
| --- | --- |
| `trading.s1_tp1_pct_r` | Positive integer percent of the initial stop distance to the first target |
| `trading.s1_tp2_pct_r` | Larger positive integer percent of the same distance to the final target |
| `trading.s1_tp1_close_pct` | Integer percent of original volume to close at TP1, 1 through 99. Explicit 0 keeps trailing only and disables automatic repairs. Removing the override restores the account default |

Set the two distances before enabling the partial close. Set the close
percentage to zero first when changing an active configuration. Global target
settings are refused. An incomplete active configuration refuses new S1 entries
on that account and records `s1_target_refused`. Existing exits continue.

One R is the original price distance from the fill to the initial stop.
For example, the synthetic tests use 50 and 100 for half and one R. These are
test inputs only. No return or trading edge has been established for this policy.

## How one position exits

1. Jiaoyi freezes the distances and requested quantities with the unique opening
   intent before sending the order. It rounds distances outward to broker ticks
   and partial volume down to the broker step, reserving the minimum residual.
   A settings change or trailing stop cannot move the frozen targets.
2. With an explicit split, if two legal pieces fit, the opening order carries the stop and **TP2**.
   **TP1 runs in Jiaoyi**. cTrader shows only the broker target. A disconnected
   service cannot perform TP1 or catch up on a price touch missed while offline.
3. When the position cannot be split into two legal pieces, the entire position
   has broker **TP1** instead. Jiaoyi never increases size to enable a split.
   If a split is possible but the requested fraction is below minimum, or the
   two distances round to one tick level, Jiaoyi declines that entry.
4. Jiaoyi uses a fresh two-sided quote. A long closes against the bid, a short
   against the ask. The executable side must reach TP1 and remain short of TP2.
   The gate rechecks broker ownership, volume, existing protection, competing
   closes and the quote before dispatch. An actual fill can slip.
5. The partial close has one durable key per opening. A timeout, rejected send
   after persistence or restart cannot lead to a second request. Review uncertain
   outcomes against broker deals. Trailing continues on later observations and
   preserves the broker target.

## Broker reconciliation and missing targets

While connected, the designated account loop reads the full cTrader position
inventory at startup, on reconnect, after fills and relevant execution events,
and on a 30-second timer or the existing faster reconciliation interval.
This is a polling target. A blocked RPC or offline service can delay observation.
The `cTrader protection snapshot` log includes the broker query time, account,
count and each position ID, instrument ID, actual TP, stop presence and status.
An empty successful snapshot differs from a failed read. Check its timestamp.

1. For an owned S1 position with no TP, use the immutable opening plan.
   Older S1 entries without a plan can use 1R from the original recorded stop
   distance and the current broker opening price. A tighter stop never moves
   the reference. The reviewed batches below retain their special rules.
2. Recheck account, login, permission, contract, minimum TP distance, volume,
   direction, exact opening identity, executable quote and all linked orders.
   A stale quote, changed stop, uncertain close, unexplained volume change, crossed target,
   missing evidence or existing TP prevents an automatic amendment.
3. The shared cTrader writer carries forward the exact current stop and stop
   options. A trailing-stop change also checks linked orders before replacing
   the SL/TP pair. A split plan can restore only the final target in cTrader.
4. Record one amendment intent per opening under `s1-native-tp:<opening key>`.
   Confirm the actual TP and an equal or tighter stop from a fresh broker read.
   A timeout, refusal after persistence or subsequent removal requires review.
   Reconnects continue to audit these positions without resending the request.
5. S1 and S3 each manage only their own verified positions. Manual and
   unproven positions remain observation only.

### Strategy 3 and owner readback

On the two designated accounts, S3 checks the broker on its regular
interval or every 30 seconds, whichever is faster. A missing terminal
on an intact current pullback or opening-range trade can be restored
once, before the original exit deadline. The actor uses the recorded
fill and the registered opening distance. It requires a single full
fill with matching quantity, side and symbol, clear close history,
an existing stop and a current, unambiguous broker book. Contract
preparation runs outside the quote loop. Both the worker and the
protected writer check the original evidence. No blind retry follows a
persisted `s3-native-tp:<opening key>` intent. The S3 order uses the
protection amendment kind `trail` with action `restore_missing_tp`.

Confirm `repair_verified` from cTrader before treating the repair as
successful. A replacement must preserve the exact stop and stop options.
Readback accepts a subsequent tighter stop. A missing, weaker or changed
protection stays visible for owner review. Neither strategy reconstructs
a missing stop from current market prices.

The authenticated owner views match account, opening key, position,
symbol, side, price, remaining volume and both broker fields. They show
the planned TP1 and any planned TP2 separately from the broker TP.
The `protection` object in `/owner/setup-assessments` includes the
observation timestamp, status, remaining broker volume in hundredths of
a unit, alerts and available recovery evidence. Unmatched or stale
observations cannot confirm a plan. Empty dashboards check for new
positions every 30 seconds while visible and focused. This reads the
observer cache. Live protection warnings use the existing configured
owner notification channel, deduplicated by strategy, position and
field. Both environments display warnings in the authenticated view.

### Adaptive comparison for new S1 splits

For new, legally splittable S1 entries on these accounts, the opening
intent also records a comparison when the last completed daily EMA
separation exceeds the observed spread. In price units, the extension
is the smallest of the sign-aligned EMA separation less spread, ATR(20)
and the configured gap between TP1 and TP2. Round down to whole ticks.
Apply that extension to TP2 and scale TP1's extension by the original
TP1/TP2 distance ratio. Both legs must gain at least one tick. The
calculation reuses S1's completed daily bars and has no extra broker
requests. This is an experimental comparison with no established
performance advantage.

By default the owner-configured split still trades at its original
distances. The optional `JIAOYI_S1_ADAPTIVE_SPLIT_ACCOUNTS` list of
comma-separated cTrader account IDs selects adjusted distances at
session start. Only the two designated account and environment pairs
are eligible. A missing input or an invalid extension retains the
configured plan. The selected prices freeze at entry. The full-size 1R
default, trailing-only option, historical tickets, existing positions,
initial risk, volume and entry rules remain unchanged.

### Missing terminal after a planned partial exit (18811)

For a split frozen at entry, Jiaoyi can restore TP2 after the planned TP1
quantity has filled. The position must match the original size less that
exact quantity. Both the preparation worker and the writer require one
matching TP1 intent, its filled receipt and matching broker events. They
check message, opening, account, position, instrument, side, unique deal
IDs, volume and weighted fill price. A second close, an incomplete fill
or a conflicting receipt holds the repair.

The original fill and frozen TP2 distance set the price. A new setting,
the current trailing stop or the TP1 fill cannot change it. A repair
never repeats TP1. The one-amendment limit per opening still applies,
including an amendment made before TP1. Existing broker TPs stay in place.

## What to verify

Check `trading_decisions` for `s1_protection` by account and position.
Inspect `detail.stop_loss`, `detail.broker_tp`, `detail.target_status`,
`detail.expected_broker_tp` and any `detail.repair` or `detail.native_status`.
These decisions suppress repeats. Use the timestamped inventory to verify
the latest observed state. Reconcile any disputed position in cTrader.

- `trailing_only_no_target_plan` indicates a position without a target plan or a broker TP.
- `single_tp1_verified` indicates a full-volume broker TP1.
- `tp2_verified_tp1_armed` indicates a matching TP2 and an eligible software partial close.
- `broker_target_missing` can queue a guarded repair. `s1_tp_repair_held` and `s1_native_tp_refused` explain failed checks. A mismatch leaves the existing broker TP intact.
- `s1_native_tp_sent` means a request was made. Check for `native_full_tp_verified` or `native_final_tp_verified`. Review `native_tp_missing_after_intent`, `native_target_mismatch`, `native_stop_mismatch` and `native_stop_and_target_mismatch` against broker history before any further action. An equal or tighter stop passes independently of the TP.
- A missing stop, changed volume or unverified terminal disarms software TP1.
- `tp2_verified_tp1_intent_recorded` means a close intent exists. Confirm outcomes in `strategy1_fills` under `tp1` and reconcile any uncertainty with broker deals.

## Reviewed Demo positions (18798)

The trading service can monitor **one private batch of eight existing S1
positions**. This batch alone never places entries or changes broker stop
or target fields. Jiaoyi must be online for the software exit. cTrader
can show a blank TP unless the separate native option below is active.

- Activation is separate from merging. The service reads the private single-line
  JSON from `JIAOYI_DEMO_S1_TP1_18798` at session start. Keep the file out of
  Git and logs. The trimmed bytes must match the compiled SHA-256. Removing
  the variable and restarting the session disables the review. This cannot
  undo a sent close or clear a recorded intent.
- Eligibility requires the designated USD Demo account, its login and trading
  grant, an owned S1 opening without a target plan, exact position, instrument,
  entry, direction and size, an equal or tighter stop and no existing TP or
  prior close intent. Existing opening plans take precedence. A mismatch
  leaves the position on its usual management path.
- Each five-minute window needs fresh broker-timestamped quotes, current volume
  rules, observed commission and enough M5 bars to compute a 20-period
  Wilder ATR from completed M15 bars. The worker requests the last 72 M5
  trading slots within seven days. It can omit an entire slot only when
  the instrument calendar confirms it was closed. Without this evidence
  the slots must be continuous. The review needs at least 63 consecutive
  scheduled bars through the latest completed slot and enough complete
  M15 groups. A gap during trading or an incomplete latest slot suspends
  the review. No price is carried forward.
- After a scheduled break such as SpotCrude maintenance, the first complete
  M5 can resume a review. The ATR captures the price gap between complete
  groups. The trend stays mixed until the directional comparisons fit
  within uninterrupted trading hours.
- Strength requires favourable M5, M15, 30-minute and hourly moves with
  retracement at most half an ATR from the last four M15 bars' extreme.
  A full ATR retracement, adverse M15 and 30-minute moves together, or
  adverse M5 and hourly moves together indicate weakness. Other cases are mixed.

| Trend | FX distance in M15 ATR | Energy distance | Initial fraction to close |
| --- | ---: | ---: | ---: |
| Strong | 1 | 2 | 1/3 |
| Mixed | 0.5 | 1 | 1/2 |
| Weak | 0.25 | 0.5 | 2/3 |

On first observation, restart or a missed review, use the farther of the
reviewed level and a fresh move from the executable exit quote. Round outward.
A stable trend keeps the same level. A weaker trend may bring it closer.
A stronger trend may extend an unreached level. A reached level stays fixed
during continuous monitoring. The bid must reach a long target and the ask
must reach a short target. Each review expires at the next M5 boundary.

The initial fraction rounds to the nearest broker step within the private
cap. Increase the slice only as needed to leave a legal residual and a
positive estimated position result if the rest hits its stop. Two rows
permit a full close if required. Otherwise skip when no legal size fits.
The estimate stresses both fills by 3.74 basis points each, reserves negative
swap and twice the larger of recorded position commission and the observed
per-unit rate times size. Use the highest observed rate for the account and
symbol across the last 30 days and this position's own older opening fills.
Older fills must match the position and direction and have filled or partially
filled status. The review logs `fee_source=recent_30d` or
`fee_source=position_open`. Missing fee evidence suspends the review.
This estimate cannot guarantee profit or cover gaps, future carry or
unexpected execution costs.

Inspect `s1_protection`, `s1_tp1_review`, `tp1` and `tp1_refused` in
`trading_decisions`. A review or submission alone does not prove a fill.
Reconcile `strategy1_fills` against broker deals. The existing unique
`s1-tp1:<opening key>` prevents a second attempt after persistence.

## Reviewed Live positions (18801)

The separate `JIAOYI_LIVE_S1_TP1_18801` variable selects just the reviewed
EURUSD and ETHUSD shorts. The trimmed JSON must match the Live SHA-256.
Keep it private. Apply or remove it at session startup independently of
the Demo setting. The Live review checks the designated account ID, login,
Live trade grant, broker, USD currency and hedged full-access account. It
also checks the exact instrument name and ID, position, side, fill, volume,
stop and contract grid. A new position in either symbol cannot inherit a
reviewed target.

The five-minute review above uses the FX distance column for both symbols,
including ETHUSD. It uses fee evidence from the position's own account.
Each position must be exactly one broker minimum. At the target a fresh
ask at or below TP1 can trigger a full exit. There is no size left for
TP2. A changed minimum, existing broker target or uncertain close prevents
another close request. The broker stop and normal trailing remain in place.

### Cancelled ETHUSD close (18804)

The dashboard distinguishes cancelled, rejected, unsent, partly filled,
filled and unresolved requests. The audit exposes the underlying status
in `close_receipt`. A submitted request remains uncertain until reconciled.

Only the originally reviewed Live ETHUSD short can receive one replacement.
A single deal reference on the cancellation can qualify for a separate
history lookup when the raw broker message identifies a rejected market
close with zero executed volume, no execution price and no closing fill.
The complete broker histories must independently confirm that exact
rejected deal and cancelled order. Multiple references, conflicting
identities, truncated histories, any execution or a subsequent close
intent keep recovery on hold.
The original close must be the only close intent for that position. A
correlated cancellation event, matching receipt with no fill and complete
broker history must identify the same order with explicit zero executed
volume. The opening deals must match the filled opening order and original
size. Missing or conflicting evidence leaves the close on hold.

Reconciliation starts a fresh five-minute review with the usual price,
cost, size, stop and ownership checks. Recheck the original cancellation
before the writer runs. A single durable `s1-tp1-recovery:<opening key>`
limits this to one replacement across restarts, even if that request is
cancelled. No other position inherits this exception.

For a cancelled request, check `close_receipt` and `recovery_hold` in
`s1_protection` and the protection snapshot. A hold identifies a local
receipt, size, event or order mismatch. A matching local receipt permits
the separate broker history check. A review failure such as missing
zero-fill proof appears in `s1_tp1_review`.

When `recovery_hold` is `conflicting_close_events`, the optional
`close_conflicts` field lists the failed checks. It distinguishes a message
or position mismatch, an unexpected event, a deal reference and nonzero
volume. A deal reference can be present even when the event shows zero
volume. Neither field establishes execution. Reconcile the order and deals
with cTrader before considering another exit.

## Adaptive TP2 for reviewed Demo remainders (18803, 18811)

This optional software exit covers the previously reviewed AUDUSD, EURUSD,
GBPUSD, NZDUSD and USDCAD Demo positions. An optional second sealed file
adds the exact USDJPY TP1 receipt to the original five. The original file
still enables only five. Both use `JIAOYI_DEMO_S1_TP2_18803`. The six-row
file requires matching USDJPY deal evidence as well as the recorded fill.
The selection cannot transfer to another position
in those instruments. The remaining positions in the TP1 batch, new openings,
Live accounts and manual positions keep their existing management.

- Migration 29 adds the TP2 fill type. The feature is off by default. The
  original Demo TP1 file and the separately sealed `JIAOYI_DEMO_S1_TP2_18803`
  receipt file must both match at session startup. Keep both private.
  The startup count reports configured targets. Confirm each individual
  review and broker remainder separately before calling an exit armed.
- Require the exact owned opening, one completed TP1 fill at the reviewed
  price and size, and the exact broker remainder. Any extra close intent
  blocks another exit. Missing proof, changed protection or an existing broker
  target prevents arming. Existing stops and trailing stay in place.
- On a new watch take the more favourable of the TP1 fill and the fresh
  executable quote. Add the FX distance above for a long or subtract it
  for a short. Round outward to a broker tick. Use the same five-minute
  reviews and trend transitions as TP1. A reached target cannot be extended
  on the next consecutive review. After an interruption require a new move.
- Require a positive estimate on the remainder after the existing commission,
  adverse slippage and negative swap allowances. Exclude profits already
  taken. Actual fills can slip. A fresh bid triggers a long exit and a fresh
  ask triggers a short exit. Request the full verified remainder once.
- Check `s1_protection`, `s1_tp2_review`, `tp2` and `tp2_refused` against
  fills and actual deals. The durable key `s1-tp2:<opening key>` is separate
  from TP1. An uncertain or cancelled attempt after persistence requires
  reconciliation. Reconnecting cannot repeat the close.
- Removing the TP2 variable and restarting the session disables this watch.
  The prior TP1 intent still blocks repeating TP1. Removing a variable
  cannot reverse an executed close.

## Native targets for reviewed positions (18807)

Loading the existing TP1 or TP2 files alone leaves broker targets unchanged.
A separate private selection can add a single cTrader TP to a reviewed S1
position. The broker can execute it during a Jiaoyi outage. The TP closes
**all volume left on that position**, including a partial tranche that
Jiaoyi missed while offline. A gap can change the execution price.

| Selection | Eligible exit | What cTrader holds |
| --- | --- | --- |
| `reviewed_full` | A fresh review that permits the entire current size | The first qualifying TP1 or TP2 price, frozen on attachment |
| `partial_then_final` | A Demo TP1 review for a legal partial size | A separately specified terminal price strictly beyond TP1 |
| `partial_then_adaptive_final` | Only the reviewed Demo SpotCrude TP1 partial | One additional review distance beyond TP1, frozen on attachment |

The last option requires a separate selection. It uses the same completed
M15 ATR(20) and trend as the energy review. Add 2 ATR for strong, 1 ATR
for mixed or 0.5 ATR for weak in the direction of profit, rounding the
distance up to whole ticks. The first review after a scheduled break still
needs a completed trading M5 bar. The software partial retains its size cap.
An offline service can miss that partial, in which case the broker terminal
can close the whole open size. No price from a simulation is used.

With a split, Jiaoyi continues to adjust the partial TP1 inside the fixed
broker TP. A price gap through the broker level suppresses the partial
close. If a new review would put TP1 at or beyond the broker TP, the
broker target stays in place and that partial review stands down.
A full native target replaces active software management of that exit
after verification. Normal stop trailing continues in both cases.

### Private selection

Use `JIAOYI_DEMO_S1_NATIVE_TP_18807` or `JIAOYI_LIVE_S1_NATIVE_TP_18807`
at session start only for the positions and exit mode approved for that
account. Both are off by default. The following synthetic example shows
the JSON format. Its identifiers and prices are test values.

```json
[
  {"position":77,"symbol":"EURUSD","stage":"tp1","target":{"mode":"partial_then_final","final_e5":120000}},
  {"position":88,"symbol":"USDCAD","stage":"tp2","target":{"mode":"reviewed_full"}}
]
```

### Add the two reviewed Demo targets (18812)

The optional `JIAOYI_DEMO_S1_TP_EXTENSION_18812` keeps the original
private files unchanged. It requires the original eight Demo tickets,
the five verified TP1 receipts and the five matching full-remainder
selections. Its private JSON contains the additional USDJPY receipt
(`usd_jpy_tp2`) and the exact SpotCrude position
(`spot_crude_partial_then_adaptive_final`). Only the approved digest
is accepted. Never copy the file or its contents into Git.

Both additions are validated together at startup. Each position still
needs its own valid book, ownership, contract, cost and price checks.
USDJPY requires the actual TP1 deals and exact remaining size. SpotCrude
keeps its partial TP1 and uses the farther final price on cTrader. Live
never reads the extension. An absent, malformed or conflicting extension
leaves the base selections intact.

On this configuration expect six Demo TP2 tickets and seven native
selections. Check actual prices and stops in `cTrader protection snapshot`.
Removing the extension at the next restart cannot undo a broker TP or
an executed close.

### Broker checks

- `final_e5` is an absolute price multiplied by 100,000. For example,
  120000 means 1.20000. Only `partial_then_final` takes this field. An adaptive partial
  price can never become a full-size TP through this selection.
- Every row must match a position, symbol and stage in the account's
  existing sealed batch. An unknown or duplicate row disables the selection.
  Live accepts only full exits. A Demo TP2 still requires the separate
  sealed TP2 batch and a verified TP1 receipt. The cancelled ETHUSD close still
  requires the complete zero-fill proof. A new trade in the same symbol,
  an owner-managed position or another login cannot inherit a selection.
- The review needs the broker's minimum TP distance in points or an explicit
  zero. Missing or unsupported units, an invalid price grid, or an
  incompatible reviewed size leave the normal software review in control.
- The gate checks current authority, trade direction, entry, size, costs,
  login, competing orders and stop. It refuses an existing TP or a linked
  protection order with an unknown or conflicting stop price or conflicting
  stop options. It carries
  the exact stop and its broker options into the SLTP request. The writer
  checks the current account revision and fresh broker-dated bid and ask
  again. A crossed stop or reached first target disqualifies the amendment.

### Verify and recover

The append-only `amend_stop` intent uses one `s1-native-tp:<opening key>`
across sessions. An acknowledgement or `s1_native_tp_sent` only shows
that a request was made. Check `s1_protection.detail.native_status`,
`broker_tp` and `stop_loss` against cTrader after reconciliation.

- `native_full_tp_verified` and `native_final_tp_verified` require the exact
  broker target and a stop at least as protective as the one sent.
- `native_tp_declined` requires a definitive local refusal or broker rejection
  with no contradictory response and an empty TP field. The original
  software exit can continue. The amendment cannot repeat.
- Missing or inconsistent protection after an uncertain request holds the
  software exit for reconciliation. Inspect the broker book and request
  history. Never delete the intent to retry.

Removing the selection prevents new attachments. Existing broker targets
persist, and the original sealed review is still required to manage an
eligible partial exit. The selection never moves or removes a broker TP.

## Read the owner dashboard

On the authenticated **Open trades** cards, **Jiaoyi TP1** or **Jiaoyi TP2** shows the
executable side and level, trend, lots to close, full or partial close,
and the review deadline in Singapore time. **Broker TP** shows the
broker field separately. Both levels appear together for a partial only
when the owner book matches the reviewed final price. A pending or held
review has no active software level.
A recorded close requires checking execution history. A target expires
even when the next refresh stalls.

Where the private machine profile disables HTML, the authenticated
`/owner/setup-assessments` and `/owner/live-positions` responses carry
`adaptive_tp1` or `adaptive_tp2` for matched positions. The dashboard reads the same in-memory
plan as the strategy. It cannot place orders or refresh the broker book.
The public summary omits the plan.

## Reproduce locally

Use a disposable PostgreSQL test instance for `DATABASE_URL`. The tests use a
scripted cTrader server with synthetic quotes and accounts.

```sh
cargo test --locked -p jiaoyi --test trading s1_targets
cargo test --locked -p jiaoyi --test trading targets::automatic_
cargo test --locked -p jiaoyi --lib trading::targets
cargo test --locked -p jiaoyi-ctrader --lib s1_partial
cargo test --locked -p jiaoyi-ctrader --lib trading::reviewed
```
