# 18691 paired cash opening-range replay

Both entry rules start from the same raw two-sided range and crossing. First cross and retest each compute their own order geometry and execution. The retest requires a later full one-minute bar that touches the edge and closes beyond it. The first quote in the next minute confirms that close and supplies the entry bound, spread and quote-side timestamps. Execution starts with a subsequent eligible quote. A missing exit path has unknown P&L. Each row of the input manifest produces one comparison, even when the archive lacks prices. This is a cash-session replay. Rolling crypto uses a separate signal.

From the repository root run

    git show HEAD:docs/research/breakout-reclaim-2026-11-26/follow-up/01_blind_inputs.zip > /tmp/quotes.zip
    python3 ops/research/paired_cash_orb.py /tmp/quotes.zip ops/research/fixtures/18691_cash_sessions.csv --fee-e5 0 --slip-bps 3.74 --delay-ms 250
    python3 ops/research/paired_cash_orb.py /tmp/quotes.zip ops/research/fixtures/18691_cash_sessions.csv --fee-e5 0 --slip-bps 7.48 --delay-ms 750 --spread 1.5

The manifest covers 11 nominal windows on the 5 November 2026 Singapore trading day. Six lack opening feed coverage. With observed spreads neither rule closed a trade. The Tokyo afternoon JPN225 retest was refused at execution. The previously reported +0.8695R is withdrawn because the earlier replay used a pre-confirmation quote. No retest trade closed under either scenario. With wider spreads, rounded outward to instrument ticks throughout the replay, the first crossing and its direction can change. Only the Tokyo morning JPN225 first-cross trade closed (-1.7607R). Commission is assumed zero in both sensitivities. One previously examined day cannot establish expectancy, worst day, or account drawdown. Collect fresh bid/ask sessions and verified account costs.

Engineering records one private checkpoint per account and cash ORB window after the 95-minute window and one minute of ingestion time. After restart it catches up openings within the past day. To read a timestamped account-specific checkpoint use

    python3 ops/engineering/worker.py direction-report --account demo --session-open 2026-12-02T22:30:00+08:00

The daily report also includes these observations within its own reporting bounds. Nominal weekday windows include potential market holidays. A null stage means no matching evidence. Bid/ask ages belong to the timestamped readiness sample. A read-only database operator can run ops/engineering/monitoring/day_budget_audit.sql for the same Singapore day. Current policy alone cannot establish historical enforcement or remaining headroom.
