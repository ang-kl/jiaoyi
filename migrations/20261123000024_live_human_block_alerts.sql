-- An episode stays active until a fresh broker observation clears the block.
-- Delivery is claimed before sending: interrupted or ambiguous sends are held.
CREATE TABLE live_human_block_alerts (
    id BIGSERIAL PRIMARY KEY,
    account_id BIGINT NOT NULL,
    strategy TEXT NOT NULL CHECK (strategy IN ('S1','S3')),
    symbol TEXT NOT NULL,
    reason TEXT NOT NULL,
    observed_at TIMESTAMPTZ NOT NULL,
    cleared_at TIMESTAMPTZ,
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending','sending','sent','retry','failed','uncertain')),
    attempts INTEGER NOT NULL DEFAULT 0,
    attempted_at TIMESTAMPTZ,
    message_id BIGINT,
    sent_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX live_human_block_active
    ON live_human_block_alerts (account_id, strategy, symbol) WHERE cleared_at IS NULL;
CREATE INDEX live_human_block_cleared
    ON live_human_block_alerts (account_id, strategy, symbol, cleared_at) WHERE cleared_at IS NOT NULL;
CREATE INDEX live_human_block_pending
    ON live_human_block_alerts (id) WHERE status IN ('pending','retry');
