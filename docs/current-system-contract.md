# Current system contract

**Document:** CONTRACT-20261030-CURRENT · **Prepared:** 30-10-2026, 20:35 SGT.
**Source:** owner “proceed to strengthen”, acknowledged № 17,919 §1 (20:30 SGT), following the C++ assessment № 17,918. By <Codex (GPT-6), effort: not exposed>.

[§CURRENT.1] This is the current-state entry point for engineering and handover. It corrects obsolete descriptions of a research-only, non-trading service. It creates no trading rule, registration, risk setting or new execution authority. Original documents remain preserved as dated evidence; later explicit owner decisions and active registrations govern their amended scope.

## Component responsibilities

| Component | Responsibility | What its health does not prove |
|---|---|---|
| Rust `jiaoyi` account actors | Broker subscriptions, S1/S3 decisions, owned-position exits and reconciliation; registered rules remain deterministic. | A running actor does not establish an edge or a bounded end-to-end broker response. |
| `jiaoyi_ctrader::trading::send` | Shared trading gate: account/ownership checks, permitted quantities/protection, intent before send, recorded execution outcome and unresolved-state handling. | A timeout does not prove that a frame was never accepted or authorise a duplicate send. |
| Independent three-second watchdog | Read-only progress observation, with received/processed quotes and actual exit-check completion distinguished. | Its tick is not an exit, broker-protection certificate or three-second execution guarantee. |
| Independent one-second setup assessment | Whole-account positions and pending entries, including manual trades, from the history read sessions; named setup/risk checks and bounded material changes. | Cached evidence is not fresh broker truth each second; an assessment is neither order authority nor a profitability prediction. |
| PostgreSQL | Durable settings, decisions, intents, fills, history, registration and report evidence. | Persisted observations are not necessarily current broker state. |
| Python `jiaoyi-engineering` | Observe material changes, retain incidents, coordinate permitted bounded model work, test/release and verify behaviour. | A healthy observer does not establish available model sessions, an open mutation window or completed repairs. |
| cTrader | Authoritative broker orders, fills, pending state and accepted broker-side protection. | Historical acknowledgements do not certify every current SL/TP or prevent gaps and slippage. |
| Dividend reporting aid | Draft calendar and evidence note under its [separate contract](dividend-reporting-contract.md). | A calendar entry is not a signal, stock-preparation completion or order permission. |

[§CURRENT.2] S1 follows its daily trend specification with later owner amendments and the [entry dispatch policy](entry-dispatch-policy-2026-11-01.md). Owner №18,380 authorises new S3 decisions under the [macro-pullback production registration](preregistration-2026-11-08-strategy3-macro-pullback-18380.md): eight core symbols, observed impulse ≥48 bp, causal 5/20-session trend alignment, optional fresh-peer veto, delayed 50% midpoint retracement, structural −1R stop, entry-price breakeven at +1R and full-position +1.38R gross TP. Production policy `s3_macro_pullback_owner_18380_v1` differs from the frozen research candidate; prior research outcomes do not qualify it. New admission uses the explicitly owner-selected 3.74 bp/side allowance plus current spread and existing commission inputs, not a claimed full round-trip calibration. Native session-end exits remain. Old peak-breakout entries are archived and require explicit owner approval to restore. Existing trades preserve their recorded risk and legacy exit policy, including TP1/TP2/Chandelier where applicable. Current-hash one-entry and cost-veto state are durable; old band-distance cost vetoes are not imported into the changed impulse-distance policy. Kelly remains registration/symbol scoped. Shared data resolution includes all core symbols; S3-only core data discovery does not grant new S1 entry authority; historical noncore behaviour is retained.

## Authority and financial acceptance

[§CURRENT.3] The [factory charter](factory-charter.md) records the owner's later instruction to run live. Original research gates and failed trials remain economic evidence; live permission is not a research PASS. Only the owner pauses a strategy or changes reserved risk policy. A paused strategy retains its existing exits. Engineering shutdown, quota exhaustion or a dividend-data failure does not create a trading pause.

[§CURRENT.4] The live rule remains one broker-minimum program position at a time across strategies, with the owner's minimum-contract risk cap. The [margin policy](margin-buffer-entry-policy.md) records the 250% floor and fresh whole-account capacity checks, including existing positions, pending entries and stops. External/manual positions are assessed and counted where required for capacity; they are not adopted or managed. A manual trade without an evidenced strategy may have measurable risk but unknown directional suitability. Strategy 2 and a live basket exception are not activated by this document. Database settings and their audit trail determine effective values; a historic default is not proof of today's configuration.

[§CURRENT.5] The invariant goal is risk:reward 1:1.38 and at least 73% net wins over the latest 20 fully closed owned positions, separately per strategy/account. Fifteen wins meet the count; fewer than 20 is insufficient. Registered geometry, realised net payoff and win rate are distinct. Retain losses, missing costs and failed windows; overlapping passing windows do not establish independent consistency. Builds, monitor heartbeats and dividends do not establish progress towards this goal. Every reported delta requires comparable, qualified source evidence.

## Preparation and release boundaries

[§CURRENT.6] [S3 preparation](s3-preopen-preparation.md) begins at T-20 with a T-10 deadline under the registered session clocks. The session opening price, current executable quote, entry cost/R, ownership and current margin cannot be certified before they exist. Stock preparation is a separate [cache-only candidate view](queued-us-europe-stock-preparation.md): AAPL/MSFT on NASDAQ and SAP/SIE ordinary shares on Xetra, excluding China. Broker identity and actual stock history/quote preparation remain unverified; a ticker match or dividend calendar does not complete them.

[§CURRENT.7] Engineering work follows the [worker contract](engineering-worker.md), protected paths, explicit owner scope, session ceiling, authentication route and mutation deadline. Check these independently. “Time is Money” requires minimal demonstrated repairs, not using every permit. Keep raw evidence bounded and claims qualified. The owner's active repair instruction does not silently rewrite the separate worker's global permissions or allowance.

[§CURRENT.8] Required CI covers formatting, denied Clippy warnings, Rust/PostgreSQL tests, Python coordinator tests and image builds. Exact code identity, integration base, deployment identity and affected behaviour are separate checks. One successful health read is insufficient. Account-entry locks within one process do not by themselves prove cross-process writer exclusion; do not run competing executors during a migration. Verify component release scope and safe handover rather than assuming that a repository SHA establishes every deployed image or dependency. The [30 October strengthening evidence matrix](strengthening-validation-2026-10-30.md) separates observed checks, pending release verification and future evidence gates.

[§CURRENT.9] Handover records retain chat `№`, paragraph `§`, SGT source/preparation times and `by <AI model, effort>`, with unknown model information explicit. Consult `log/CODEX_Log.txt`, `log/GROK_Log.txt`, the current chat and relevant PR receipts before allocating a serial. Journal actual failed/passed checks and unresolved matters. Public routes retain privacy limits; owner HTML reports may show authorised account figures through their existing delivery route. No individual stop-loss Telegram is authorised by this map.

[§CURRENT.10] The [31 October research and validation plan](research-validation-plan-2026-10-31.md), requested after №17,941 §6, defines the proposed source reconciliation, frozen-version comparison with bot-trade and prospective evidence gates. It records a research proposal, not an activated experiment, changed registration or financial PASS. Missing comparator evidence does not prevent qualified Jiaoyi accounting; existing live authority and exit management remain governed by the charter.

[§CURRENT.11] The [31 October statement/PR/edge inquiry](inquiry-findings-2026-10-31.md) supersedes the earlier limited statement inventory with 1,480 unique closing deals and a source-linked cash/goal cross-check. It preserves incomplete original-risk/terminal lineage, separates current and historical strategy versions, and records economic and engineering findings without changing trading authority. Private cash detail remains in the owner report; source fingerprints and the public handover allow another model to continue without inventing missing records.

[§CURRENT.12] The [checkpoint follow-through](checkpoint-progress-2026-10-31.md) records direct broker lifecycle/protection evidence and a reproduced stop-amendment control defect. The shared gate now refuses a command whose direction differs from the freshly reconciled broker position, preserving existing TP and tightening rules. A passed component release does not establish a financial edge; the specific pending-order disposition is now verified, while complete attribution and sealed evaluation remain separately tracked.

[§CURRENT.13] The checkpoint follow-through records the bounded PR142 qualification of mixed/reversed lifecycle risk; invalid quantities caught by that qualification remain unmeasured and cash records are retained. Its limit guard prevents recovery/clearance when the shared reader reports incomplete evidence. The subsequent [implementation audit](proposal-implementation-audit-2026-10-31.md) reproduces additional receipt/history contradictions that this reader can omit or misclassify: those omissions can evade the guard and affect S3 Kelly sample eligibility. Strict official goals reject the demonstrated cases. Thus neither universal lifecycle qualification nor universal prevention of false alert clearance is certified. The inspected 80-position cohort remains unchanged; the new shared-reader correction and broader financial acceptance are open. Kelly formula, activation threshold and owner-only pause authority are unchanged.

[§CURRENT.14] PR145 supersedes the shared-reader repair status in §CURRENT.13:
common completed-outcome qualification and current-lifecycle management gates
are implemented, with all required CI green (591 Rust / 178 coordinator tests).
Its first deployed readback passed 13 of 14 checks: one current S1 position was
not adopted because connection-local request IDs polluted its opening anchors.
The focused follow-up requires durable entry-key correlation and passes 132
local authority/S1/S3 tests. Actual three-position adoption and fresh broker
protection remain release gates; consult the follow-up PR's final closure.
Worker component verification passed 15 of 15 deployed checks. These are
engineering results, not financial acceptance or a reopened worker mutation
window. Trace №18,065 §§1–2, 31 October 2026, 15:53 SGT; by <Codex (GPT-6), effort: not exposed>.

[§CURRENT.15] The owner authorised execution of the [1 November assessment plan](all-trades-assessment-fix-plan-2026-11-01.md), following №18,092. Setup assessment now has independent stream ingestion and one-second evaluation, including external-symbol subscriptions, manual-change invalidation, source timestamps, current pending-margin estimates and explicit trigger-price uncertainty. It stores one bounded private snapshot per account and at most 64 material transitions. Public health contains aggregates; `/owner/assessments`, `/owner/setup-assessments` and bounded `/owner/quote-coverage` require the existing `JIAOYI_UI_PASSWORD` through HTTP Basic (username `owner`) or Bearer authentication and fail closed when unconfigured. No per-second AI calls, per-stop-loss messages, broker writer or new management permission is introduced. Consult [release evidence](all-trades-assessment-release-2026-11-01.md) and the implementation PR's final receipt for actual deployed verification.

[§CURRENT.16] The final entry guard runs after ledger/transport waits and preserves the original selected side and signal context. A proven zero-byte refusal is distinct from an uncertain transmission; only the former releases an unsent intent, without key reuse. The new dispatch deadline is explicit policy, not a reinterpretation of the old quote-eligibility window. No guard applies to existing stop/close commands. The [calibration evidence](assessment-calibration-evidence-2026-11-01.md) separately freezes a research-only exit comparison and records missing historical path coverage. It does not activate a reversal, new target or sizing rule, or establish financial progress. The exact №18,083 message remains unrecovered; do not claim that reference's complete scope has been implemented.

[§CURRENT.17] Assessment health incidents use three bounded, stable episode kinds per account: completion deadline, unavailable broker source and disconnect. They are consumed by the existing coordinator without per-tick model calls. The normal incident store remains capped at32; observer overflow has a separate maximum24 factual receipts, explicitly capacity-blocked and without analysis dispatch until a legitimate slot is available. Repeated clocks/counters do not create work, and fresh source recovery does not certify a repair. Existing unresolved incidents, worker permissions and session ceilings remain intact. [The dispatch benchmark](entry-dispatch-benchmark-2026-11-01.md) records controlled latency/expiry rates and selected historical timing limits; it is not a production rejection-rate or profitability claim.

[§CURRENT.18] Owner instruction and trace №18,150–18,152 §§1–2, 1 November 2026,
20:38–20:52 SGT: automatic browser updates are limited to the visible, focused
`/owner/assessments` page and existing open positions on all accounts whose broker
schedule currently proves the market open. A read starts five seconds after the
previous read completes; at most one request is in flight. Blur, hiding or leaving
the page cancels it, and late responses cannot repaint rows. Fresh, complete book
and two-sided quote evidence is required to repaint a position. Close-only
instruments can be observed without granting entry permission. Pending entries,
closed/unknown-market rows and account summaries retain their explicit snapshot
times; use **Recheck all snapshots** after a market opens or for fresh inventory.
An open-market row can wait for fresh quotes without presenting stale values as
live. Read failures stop automatic retries until reactivation or manual recheck.
The operations page is also a manual-refresh snapshot. The private script and
small position-row endpoint share the existing owner authentication and no-store
policy; browser refresh makes no database, broker or model call. Background
one-second account assessment, incident observation and trade protection remain
independent of browser activity. This changes display behaviour only; no worker
permission, strategy, risk limit or order authority changes. By <Codex (GPT-6),
effort: not exposed>.

[§CURRENT.19] The owner requested a card-based homepage and the first 20 rows
with scrolling and paging for **Distance to trigger** (№18,165–18,167, 2 November
2026, 05:15–05:19 SGT). The homepage has expandable section cards, an account-card
grid, individual S3 account cards and a visible SGT snapshot time. Each S1/S3
trigger table has independent 20-row Previous/Next controls, row/page counts,
sticky column headings and bounded horizontal/vertical scrolling. Collapsing a
card preserves its page; without JavaScript all rows remain scrollable. Paging
only navigates the displayed snapshot; it makes no requests, refreshes or trading
changes. Bot-trade reference: `Card.jsx`, `LiveMarketCard.jsx`, `StdTradeTable.jsx`
and `index.css` at `20bca9026a84d65c4d08f03b4f1674aa86222063`. The active-page
restrictions in §CURRENT.18 remain intact. By <Codex (GPT-6), effort: not exposed>.

[§CURRENT.20] Following the missing-live-trades report and card-placement request
(№18,178–18,183, 2 November 2026, 07:32–07:48 SGT), **Open trades** is the first
homepage card. It uses the independent whole-account broker inventory, including
S1, S3 and external/manual positions; S3's persisted reconciliation is labelled
as historical strategy evidence. Public visitors see aggregate counts and an
owner sign-in link. `/?owner=1` challenges with the existing owner credentials;
authenticated visits to `/` show private position cards with account identity,
ownership, quantity, entry, bid/ask, SL/TP and source times. Real-money accounts
with positions precede demo accounts. Both root variants use no-store and
Vary: Authorization; scripts are same-origin resources permitted by the CSP.

Initial position visibility is independent of live-refresh eligibility. Missing
or stale evidence is not a zero-position certificate. Live price direction
compares consecutive displayed, newer executable exit quotes (bid for buys, ask
for sells); it is not profit/loss, momentum or an entry signal. Active styling
and direction clear on blur, hiding, collapsed inventory, failure or expiry.
The browser retains one request at a time and five-second spacing after completion.

Display eligibility now evaluates IANA broker schedules and applicable holidays
in their own timezone. Irrelevant historical holidays cannot disable today's
display; applicable malformed data remain unknown. A cached offset boundary
stops a display lease at session/day/DST boundaries. This does not change the
existing execution calendar or new-entry checks. At most two active-page status
reads, five seconds apart after completion, may revalidate the same expired
previously known-open window. This covers a first read of the observer's previous
one-second snapshot at a boundary; only fresh evidence
of an open market permits repaint. Confirmed closed/unknown windows stop polling;
initially unknown schedules do not start a polling loop. Fresh complete books
can remove broker-confirmed closed positions. No ownership, risk, entry/exit,
worker permission or financial-goal change is authorised by this UI repair.
By <Codex (GPT-6), effort: not exposed>.


## Owner amendment — №18,403 human-trade protection

[§CURRENT.18403] 09-11-2026: the owner's Three Laws supersede earlier S1/S3 same-symbol coholding permission for S3. S3 management requires both historical S3 opening authority and current exact label `jiaoyi-s3`. Every other label, including S1, blank or absent labels, on an active position or pending order locks that account/symbol against S3 entry preparation, arming and dispatch. Ownership refresh cancels cached/durable arms; the lock releases when the external book clears. NatGas and JPN225 are permanently reserved from S3 entry and management. These compiled guards have no environment opt-out; existing account/risk/margin/owner-pause guards still apply. Market-data observation does not grant order authority. See [implementation and backup evidence](../doc/THREE_LAW_HUMAN_PROTECTION-18403-2026-11-09.md). By <Codex (GPT-6), effort: not exposed>.

## Demo crypto evaluation and Live ownership alerts

[§CURRENT.18603] 23-11-2026. Demo evaluates the registered BTCUSD and ETHUSD four-hour S3 setups. The crypto opt-in applies to Live entries. Demo uses fresh broker evidence at admission to enforce exposure, margin and order limits. The program manages only positions for which it can establish authority.

Manual trading takes place on Live. When broker evidence of external exposure blocks automation there, the Trading service queues a private Telegram message to the configured owner chat immediately. Each account, strategy and symbol gets one notice per continuous block. A fresh broker book can clear the block so a later occurrence can alert again. Telegram delivery runs independently of trading and of the scheduled reports.
