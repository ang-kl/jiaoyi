# Strategy 1 take-profit and protection audit

Strategy 1 normally submits a relative stop and trails it. That explains why an
owned position can have a stop and an empty TP field. The optional policy below
applies to new Strategy 1 entries only. It leaves sizing, margin, daily loss
limits, manual positions and Strategy 3 unchanged.

## Account settings

Migration 28 adds definitions and storage. It enables neither account.
Use the existing reviewed account settings workflow in
`config/settings-changes.json` for each approved account separately.

| Key | Meaning |
| --- | --- |
| `trading.s1_tp1_pct_r` | Positive integer percent of the initial stop distance to the first target |
| `trading.s1_tp2_pct_r` | Larger positive integer percent of the same distance to the final target |
| `trading.s1_tp1_close_pct` | Integer percent of original volume to close at TP1, 1 through 99. Zero or absent keeps new entries on trailing stops alone |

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
2. If two legal pieces fit, the opening order carries the stop and **TP2**.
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

## What to verify

On reconciliation, including startup and after execution, check
`trading_decisions` for `s1_protection` by account and position. Inspect
`detail.stop_loss`, `detail.broker_tp`, `detail.target_status` and the expected
prices. Legacy positions have no frozen plan. The audit reports their observed
protection without assigning a target retroactively.

- `trailing_only_no_target_plan` indicates a position without a target plan or a broker TP.
- `single_tp1_verified` indicates a full-volume broker TP1.
- `tp2_verified_tp1_armed` indicates a matching TP2 and an eligible software partial close.
- `broker_target_missing` or `broker_target_mismatch` requires broker review. TP1 stays disarmed. A missing stop or changed volume also prevents TP1.
- `tp2_verified_tp1_intent_recorded` means a close intent exists. Confirm outcomes in `strategy1_fills` under `tp1` and reconcile any uncertainty with broker deals.

## Reproduce locally

Use a disposable PostgreSQL test instance for `DATABASE_URL`. The tests use a
scripted cTrader server with synthetic quotes and accounts.

```sh
cargo test --locked -p jiaoyi --test trading s1_targets
cargo test --locked -p jiaoyi --lib trading::targets
cargo test --locked -p jiaoyi-ctrader --lib s1_partial
```
