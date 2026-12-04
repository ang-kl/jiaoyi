-- A qualifying broker observation consumes the owner's one-time activation
-- request independently for each account. The original policy trigger records
-- the activation time and verifies the persisted observation again.
CREATE FUNCTION enable_session_budget_on_observation() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    starts_at timestamptz := TG_ARGV[0]::timestamptz;
    ends_at timestamptz := TG_ARGV[1]::timestamptz;
    at_time timestamptz := clock_timestamp();
BEGIN
    IF at_time >= starts_at AND at_time < ends_at
       AND NEW.observed_at >= starts_at
       AND NEW.observed_at BETWEEN at_time - interval '2 minutes' AND at_time
       AND NEW.sgt_day = (at_time AT TIME ZONE 'Asia/Singapore')::date
       AND NEW.costs_per_unit <> '{}'::jsonb THEN
        PERFORM 1 FROM day_budget_policy
        WHERE account_id = NEW.account_id AND NOT enabled AND activated_at IS NULL
        FOR UPDATE SKIP LOCKED;
        IF FOUND AND clock_timestamp() < ends_at THEN
            UPDATE day_budget_policy SET enabled = true WHERE account_id = NEW.account_id;
        END IF;
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER enable_december_2_session_budget
    AFTER INSERT OR UPDATE ON day_budget_observations
    FOR EACH ROW WHEN (NEW.account_id IN (43002148,46130058))
    EXECUTE FUNCTION enable_session_budget_on_observation(
        '2026-12-02 13:00:00+08', '2026-12-02 20:00:00+08');
