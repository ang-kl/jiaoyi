# One-time DEMO order intake

The optional `JIAOYI_DEMO_BATCH` startup setting is restricted to report
`p20261214-2155` on the designated Pepperstone demo account. It expires
on 14 December 2026 at 15:30 UTC. Omit the setting for ordinary operation.
There is no new HTTP endpoint. This worker cannot refresh a shared credential.

The setting is a JSON object with `id`, `environment` (`DEMO`), `account`
(46130058), `expires_at` (RFC 3339), `volume_per_leg` (`BROKER_MIN`) and
an `orders` array. Each distinct symbol has a `side` of `LONG` or `SHORT`,
decimal strings for `entry`, `sl`, `tp1` and `tp2`, and an RFC 3339
`triggered_at` time. The original prices must be on the broker's grid.

The worker checks the cTrader DEMO host, database account, trading grant,
login, account type and current book. It rejects earlier stop or TP1 touches
using executable bid/ask history, and monitors both levels during evaluation.
Each leg is one broker minimum. A limit or stop preserves the approved
entry trigger. Actual execution of a stop can slip. Each order carries an
absolute stop loss, its own target and the original GTD expiration. Expiry
applies to pending orders. Filled positions retain their protections.

The gate checks aggregate risk, margin and durable account budget before
opening. A stable per-leg intent precedes each submission. The two sends
are sequential. If a pair fails, cancellation is limited to acknowledged,
unchanged, unfilled orders in that attempt. A filled position or uncertain
acknowledgement requires broker reconciliation. Never resend to compensate.
The ordinary strategy margin gate continues to treat unresolved opens on
the demo account as reservations. Live account trading rules are unchanged.

Inspect `demo batch decision` logs and `trading_decisions` for each symbol.
An accepted pair carries two distinct broker order IDs verified by a fresh
account read. Acceptance does not establish a fill. The ordinary reconciliation
loop releases absent demo orders after its grace period. It identifies a fill
only with a matching protected position and a correlated broker acknowledgement.
Remove the startup setting after processing without triggering a second deploy.
