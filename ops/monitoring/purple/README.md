# Purple List request accounting

This directory keeps the portable source and offline tests for the Purple List
reporting controller. The reporting host owns its single schedule, the verified
client deployment, the private sheet and report delivery. Merging this module
does not install or restart a job. Nothing in the trading service imports it.

## Host contract

Pass the host's permitted connector functions and a private spreadsheet ID to
`createController(tools, { spreadsheetId })`. Only the separate calendar task
should provide `calendarScriptId` for its own existing private indicator.
Use the same ledger across all clients. Calls outside this controller are invisible
unless reconciled independently. Never commit ledger contents or private IDs.

The dedicated tab must be named `Journal` with numeric sheet ID 0. Use these
columns in A:L, keep the header in row 1 and preserve newest-first insertion order.

```text
Recorded UTC | Session | Slot / run | Operation | Result | Attempts | Daily reset UTC | Retry after UTC | Ticket | Evidence | Request key | Meter left
```

1. Resolve the scheduled instant with an explicit offset using `slot(instant)`.
   An inactive daylight-saving alternative returns null. Claim a due report once
   with `await claim(ctx)`. For manual reviews reuse one stable request key.
2. Call `report(ctx.session)` to inspect the UTC day, rolling minute, holds,
   session usage and reserves. Local headroom counts attempts. A null provider
   balance is unknown. A temporary rate response expires independently of the
   daily reset. Respect any longer provider restriction.
3. Use `call(ctx, method, args)` for each permitted operation. Use `quotes` for
   compatible symbol batches. A pending row reserves one attempt. A receipt
   resolves that ticket without a second charge. A void releases a reservation
   lost to concurrent work. Reconcile uncertain outcomes before retrying.
4. Retain the final usage and reset information in every digest, including
   partial reports. Use `indexBars` only after verified delivery. The index
   points to prior analysis by completed bar and revision. Check the source
   before reusing a result and refresh current quotes separately.

The default budget is 500 attempts per UTC day with 50 in a rolling minute.
The planner protects 24 per remaining New York slot, 25 per Chicago slot,
60 for manual reviews and 10 for the calendar. Past windows release capacity.
For plan details see the [TradingView MCP guide](https://www.tradingview.com/mcp/docs/).

## Pepperstone coverage

Use exact `PEPPERSTONE:` identifiers for analysis. Screen the verified subset
with `quotes` in batches of up to 50. A screener needs an explicit Pepperstone
symbol set. Skip it when the backend cannot enforce that universe. Preserve
unmatched watchlist entries in the coverage totals. Never infer a broker
listing by changing an exchange prefix. A cash CFD and a dated future have
different specifications.

For Pine calculations pass reviewed inline source, a Pepperstone chart anchor
and literal Pepperstone symbols or `syminfo.tickerid` for secondary requests.
The source check is conservative and does not parse arbitrary Pine programs.
Check the returned identity, price basis, session and timestamps before using
any result. The controller withholds explicit venue conflicts. Incomplete
metadata still requires verification. Calendar and watchlist metadata have
no execution price.

## Offline verification

Run from the repository root with Node.js 20 or newer.

```sh
node --test ops/monitoring/purple/controller.test.cjs
```

The suite uses an in-memory sheet, synthetic provider responses and a controlled
clock. It needs no network, external packages, credentials or real market data.

## Decision evidence, policy 18786-v1

The single Purple session schedule keeps the existing Pepperstone roster checks,
shared quota, SAP definition and delivery cadence. Count original members,
verified identities, fresh quotes, complete bars and evaluated setups separately.
Track one symbol, session, side and confirmed range once. Record the eligibility,
discovery and review times, first failure and later confirmation separately.
A chart signal alone supplies no fill evidence.

- GREY means required evidence is missing. Report the exact gap.
- AMBER names the outstanding condition and expiry.
- RED requires an evaluated failure. Separate invalidation, cost and risk.
  Count closed sessions and expired ideas separately.
- BLUE requires the existing setup, executable evidence and net 2R to TP1.
- GREEN is a separate research observation. Never add it to BLUE counts.

Collect five eligible days of data quality observations before evaluating any
timing change. Run the following from the repository root on offline inputs.

    python3 ops/research/purple_confirmation.py < opportunities.jsonl
    python3 ops/research/orb_reserve_windows.py < terminal-receipts.json

The confirmation script compares a single verified opportunity at a time.
Upstream evidence must establish the Pepperstone identity, aligned trend and
opposite confirmed 4H pivots with two closed bars on each side. Supply -1 for
down, 1 for up, 0 for verified mixed and null for unknown direction. Use UTC
seconds, integer ticks and continuous completed 15-minute bars, each with the
actual exchange hour-end flag. Freeze the nearest two confirmed opposing
targets when the first test closes. The stop is one tick beyond its extreme.
Mark a quote intact only with continuous evidence of validity from the signal.
Use the first verified executable ask or bid and costs including slippage.
Exclude spread already paid through executable prices. Discovery after the
opportunity remains a miss even if the historical signal qualified.

A uses the hourly close and B the first 15-minute close. D holds the hourly
rule fixed when the daily trend is mixed and 12H and 4H agree. Keep D and
SAP outside A/B. Examples are in the matching Python tests. Treat incomplete
coverage as unknown. The comparisons are eligibility diagnostics. They do
not simulate exits or establish realized profit. For outcomes require at
least 50 matched opportunities over 20 days, including 20 differences.
Require positive net R, at least +0.10R mean improvement per opportunity
and no worse drawdown, then independent replication with 20 new differences.
Include costs, worst day, missed winners and avoided losses in that review.

The ORB query in ../orb_markouts.sql reports the first fresh same-side
recross during the existing 60-second observation after a detector spread
veto. Require a return inside, continuous fresh quotes and matched receipts.
The same observation can appear at several horizons. Deduplicate by account
and signal ID. Geometry alone establishes neither admission nor execution.
The reserve comparison uses verified, fully priced broker entries available
before cutoff and compares 90 versus 180 days offline. Keep a later validation
period separate. Neither study changes live admission or causes another order.
