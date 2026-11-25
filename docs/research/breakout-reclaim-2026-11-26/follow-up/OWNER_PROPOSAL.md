# Jiaoyi breakout proposal for the owner

**Decision.** Add a shadow breakout and reclaim detector to the market-data path. Continue using the current production entry and reservation rules. The missing evidence is what qualifying opportunities arose on an actionable quote, what the account could have done at that instant, and how the trade would have survived an hours-long move. A blanket exception to the metals reservation would address only the second question and could increase exposure.

## Change to make first

- Have the market-data service evaluate each fresh quote for the research detector independently of order admission. Carry the existing symbol/session eligibility and quote-quality checks into the observation. Mark separately the instruments that have data and those eligible for actual execution.
- Give each breach a stable identifier from the feed, symbol, recorder session, frozen level and breach sequence. Include direction and pattern in each resulting signal. Log a single record per transition. A later breach can be a new opportunity even if its entry timestamp coincides with another.
- Record the time and executable bid/ask at detection and confirmation. Associate the contemporaneous account decision when available: admitted, pair already occupied, stale ownership state, symbol outside the strategy, or unknown. Correlate an actual order, broker acknowledgement and fill only when they exist. Mark counterfactual fills as simulations.
- Consume these events asynchronously for engineering analysis. Keep database/network I/O outside the time-sensitive quote handler, bound the observation queue, and count dropped observations. Keep the research detector independent of order submission.
- Acceptance test: with an existing silver reservation, a qualifying gold signal creates one observable research event and zero dispatches. Repeated quotes or a restart must not produce a second hypothetical entry for that breach. Test a fresh breach after expiry, missing/stale quotes, replayable timestamps, and an occupied or uncertain account book.

## Strategy to test

Use the fast bid/ask trigger for entry. Freeze its level at the first breach. Compare continuation with reclaim in both directions. On the same eligible entries compare the five-minute exit and the one-minute failed-level exit with a slower trend exit: on each new five-minute bar, set a long's trailing level from the lowest bid in the prior three completed bars, ratcheting upward. Mirror for shorts. A completed close through the previously frozen level triggers a next-executable-quote exit. Retain an identically sized initial broker-side protective stop in the deployable comparisons. Record how much gain the trail retains and how often it exits a trade that recovers.

## Evidence required for a strategy or reservation change

The four-market 5 November pilot found 73 reclaims averaging +0.72 bp after spread and −1.28 bp under an extra 1 bp per side. In the subset with two hours of follow-through, buy reclaims averaged −4.94 bp and sell reclaims +12.44 bp. These are overlapping observations from one date. The screen-marked rallies lasted 2 h 45 min to 6 h 25 min. The short pilot cannot establish capture of those rallies or a defect in live execution.

Preregister an equal-risk comparison on new sessions, including quiet days, failed breaks and large losses. Set the date range, cost stress, acceptable drawdown and primary net return measure before scoring. Test the incumbent against a fixed, shared risk allocation only when the synchronized book, peer prices, margin, lot limits, fills and protection can be reconstructed. Require a positive incremental result after costs across disjoint sessions and check whether one exceptional day explains it. If coverage is inadequate or the result changes sign under plausible costs, continue observing. A profitable screen-marked bounce alone cannot justify adding risk. Demo evaluation is a separate owner decision after that evidence.
