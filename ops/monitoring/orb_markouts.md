# Opening-range signal follow-up

The production opening-range quote reader records the bid and ask at each directional crossing and looks again 5, 30 and 60 seconds later. Use these observations to compare submitted and refused signals at the same elapsed time. They describe quoted opportunities. Broker fills, trading costs and realized P&L must be reconciled separately.

## Scope

The recorder follows the existing opening-range feed for each enabled account. It covers cash openings and any enabled rolling crypto crossings, including detector rejections such as `spread_over_quarter_r` and later refusals such as `cost_ge_r`. A window expiring without a directional cross creates no hypothetical entry. Disabled instruments, S1, macro pullbacks and the separate 15/45/120-minute simulated observer do not create these records.

No new market subscription, settings, migration or order writer is required. The reader uses the existing bounded evidence queue with a nonblocking send. The existing evidence writer logs the crossing and follow-up payloads as `opening range quote evidence` and appends them to `trading_decisions`. The actor logs `opening range decision` independently. Delivery order can differ from observation order.

## Interpret the evidence

Match by account, symbol and `detail.signal_id`. The identifier incorporates account, broker instrument ID, session open and crossing time in milliseconds. Do not match the nearest fill by timestamp.

| Kind | Fields and meaning |
| --- | --- |
| `opening_range_crossing` | `trigger_at`, `session_open`, `side`, `symbol_id`, `has_setup`, `quote`. A setup still requires admission. |
| `opening_range_decision` | The original decision reason. A `sent` decision links to `entry_key` and includes the original broker outcome. A broker rejection or unconfirmed submission is distinct from a pre-send refusal. Reconcile partial or late fills against trading events. |
| `opening_range_markout` | `horizon_s`, `due_ms`, `delay_ms`, `status`, `quote`, `signed_mid_move_bps`, `executable_move_bps`. Positive movement favours the signal. |

All quote timestamps use the reader's receipt clock in epoch milliseconds, with the same offset as the detector. Each snapshot gives the last bid and ask, their ages relative to that snapshot, and the spread. Divide `bid_e5`, `ask_e5` and `spread_e5` by 100,000 for price units. Spread in basis points uses the midpoint denominator.

Take the first valid update received at or after the deadline, allowing at most two seconds of lateness. Both sides must be positive, uncrossed and no older than two seconds at evaluation. An unchanged side may come from before the deadline if still fresh.

- Signed midpoint movement is 10,000 times the fractional midpoint change, negated for a sell.
- A buy compares the initial ask to the later bid. A sell compares the initial bid to the later ask. Divide the favourable price difference by the initial executable price and multiply by 10,000. This crosses the spread once over the round trip. There is no additional deduction for spread.
- `no_fresh_quote`, `quote_stream_lagged`, `symbol_changed` and `superseded` leave quote and movement null. A restart can interrupt pending observations. A missing receipt stays null. Look for evidence queue warnings and write failures before inferring coverage.
- The counterfactual calculation assumes immediate execution at the quoted touch. It does not simulate slippage, fees, protection, margin, latency or path-dependent exits. Do not credit it as trading profit.

## Read a bounded window

[orb_markouts.sql](orb_markouts.sql) is a parameterized SELECT. Bind one account and a half-open trigger interval with explicit time zones. It returns three horizon rows per identified signal, including missing samples. It looks up to two minutes beyond the ending boundary for late evidence. Use a completed window and check late broker events separately. A signal with no surviving receipt of any kind cannot be recovered by this query.

Example from the repository root using an already configured read-only PostgreSQL connection and shell variables `ACCOUNT`, `SINCE` and `UNTIL`. Supply timestamps such as `2026-12-14T08:00:00+08:00`.

```sh
{
  echo 'BEGIN READ ONLY;'
  echo "SET LOCAL statement_timeout = '5s';"
  echo 'PREPARE orb_review(bigint, timestamptz, timestamptz) AS'
  cat ops/monitoring/orb_markouts.sql
  echo "EXECUTE orb_review(:'account', :'since', :'until');"
  echo 'ROLLBACK;'
} | psql -X -v ON_ERROR_STOP=1 -v account="$ACCOUNT" -v since="$SINCE" -v until="$UNTIL"
```

Compare like sessions by account, symbol, direction, decision reason and horizon. The query collapses identical receipts. Exclude signals with `conflicting_receipts` from comparisons and reconcile them separately. Report the number of eligible signals, valid observations and missing outcomes in each group. Exclude missing moves from averages. Keep overlapping signals and simultaneous Live and Demo observations together when assessing statistical uncertainty.

## Check an actual submission separately

For a `sent` decision, bind the same account and the exact `entry_key` from the report. Run this SELECT once per order, even though the report has three rows. The existing order ledger keeps execution evidence separate from the follow-up prices.

```sql
SELECT f.symbol, f.entry_key, f.outcome, f.position_id, f.sent_at AS ledger_at,
       f.detail#>>'{execution_timing,origin}' AS timing_origin,
       (f.detail#>>'{execution_timing,offsets_ms,frame_written}')::bigint AS frame_written_ms,
       (f.detail#>>'{execution_timing,broker_first_fill_unix_ms}')::bigint AS first_fill_epoch_ms,
       f.decision_price, f.fill_price, f.slippage AS adverse_slippage_price,
       (f.detail#>>'{execution_timing,adverse_slippage_bps}')::float8 AS adverse_slippage_bps
FROM strategy3_fills f
WHERE f.account_id = $1 AND f.entry_key = $2 AND f.kind = 'open'
  AND f.entry_key LIKE 's3:orb1:%'
ORDER BY f.id;
```

`ledger_at` is the recorded intent time. `frame_written_ms` is an elapsed offset from the recorded origin. Only use a quote-receipt offset with the corresponding trigger clock. A broker deal can supply an independent fill timestamp. Missing fields stay unknown. Positive slippage is adverse. For realized results, reconcile deal volumes and closing commissions, swap and conversion fees against broker history. Never subtract quoted spread or measured slippage again from actual fill-to-fill P&L.
