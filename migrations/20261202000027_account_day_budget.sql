-- Shared by ordinary and prepared intent inserts. Exits never consume entry budget.
CREATE TABLE day_budget_policy (
    account_id bigint PRIMARY KEY,
    enabled boolean NOT NULL DEFAULT false,
    activated_at timestamptz,
    admission_seq bigint NOT NULL DEFAULT 0
);
INSERT INTO day_budget_policy(account_id) VALUES (43002148),(46130058);

CREATE TABLE day_budget_opening (
    account_id bigint NOT NULL REFERENCES day_budget_policy,
    sgt_day date NOT NULL,
    equity_usd numeric NOT NULL CHECK(equity_usd > 0 AND equity_usd < 'Infinity'),
    source text NOT NULL,
    PRIMARY KEY(account_id,sgt_day)
);
CREATE TRIGGER day_budget_opening_immutable BEFORE UPDATE OR DELETE ON day_budget_opening
    FOR EACH ROW EXECUTE FUNCTION jiaoyi_refuse_change();

CREATE TABLE day_budget_observations (
    account_id bigint PRIMARY KEY REFERENCES day_budget_policy,
    sgt_day date NOT NULL,
    observed_at timestamptz NOT NULL,
    balance_version bigint NOT NULL,
    net_external_flow numeric NOT NULL,
    costs_per_unit jsonb NOT NULL,
    FOREIGN KEY(account_id,sgt_day) REFERENCES day_budget_opening
);
-- Activation records the real start time and requires a current broker funding
-- observation for this account. Disabling affects new entries only.
CREATE FUNCTION activate_account_day_budget() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.enabled AND NOT OLD.enabled THEN
        IF NOT EXISTS(SELECT 1 FROM day_budget_observations
            WHERE account_id=NEW.account_id
              AND sgt_day=(clock_timestamp() AT TIME ZONE 'Asia/Singapore')::date
              AND observed_at BETWEEN clock_timestamp()-interval '2 minutes' AND clock_timestamp()
              AND costs_per_unit <> '{}'::jsonb) THEN
            RAISE EXCEPTION 'DAY_BUDGET_UNVERIFIED: no current broker observation for activation';
        END IF;
        NEW.activated_at := clock_timestamp();
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER record_day_budget_activation BEFORE UPDATE OF enabled ON day_budget_policy
    FOR EACH ROW EXECUTE FUNCTION activate_account_day_budget();

ALTER TABLE trading_intents ADD COLUMN day_budget_proof jsonb;
CREATE TABLE day_budget_reservations (
    entry_key text PRIMARY KEY REFERENCES trading_intents(entry_key),
    planned_usd numeric NOT NULL CHECK (planned_usd > 0 AND planned_usd < 'Infinity')
);
CREATE INDEX trading_open_intents_by_account ON trading_intents(account_id,id) WHERE kind='open';

CREATE FUNCTION check_account_day_budget() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    active boolean;
    d date := (clock_timestamp() AT TIME ZONE 'Asia/Singapore')::date;
    p jsonb := NEW.day_budget_proof;
    mark day_budget_observations%ROWTYPE;
    baseline numeric;
    loss_limit numeric;
    current_cash numeric;
    equity numeric;
    stop_loss numeric;
    expenses numeric;
    candidate numeric;
    outstanding numeric;
    started timestamptz;
BEGIN
    -- Updating the row serializes contenders even at repeatable-read isolation.
    UPDATE day_budget_policy SET admission_seq=admission_seq+1
      WHERE account_id=NEW.account_id AND enabled RETURNING true INTO active;
    IF active IS DISTINCT FROM true THEN RETURN NEW; END IF;

    SELECT * INTO mark FROM day_budget_observations WHERE account_id=NEW.account_id AND sgt_day=d;
    SELECT equity_usd INTO baseline FROM day_budget_opening WHERE account_id=NEW.account_id AND sgt_day=d;
    started := (p->>'started')::timestamptz;
    IF baseline IS NULL OR mark.observed_at IS NULL OR started IS NULL
        OR (started AT TIME ZONE 'Asia/Singapore')::date <> d
        OR started NOT BETWEEN clock_timestamp()-interval '15 seconds' AND clock_timestamp()
        OR mark.observed_at NOT BETWEEN clock_timestamp()-interval '2 minutes' AND clock_timestamp()
        OR (p->>'balance_version')::bigint IS DISTINCT FROM mark.balance_version THEN
        RAISE EXCEPTION 'DAY_BUDGET_UNVERIFIED: opening equity, funding or broker receipt missing or stale';
    END IF;

    current_cash := (p->>'balance')::numeric;
    equity := (p->>'equity')::numeric;
    stop_loss := (p->>'stop_loss')::numeric;
    IF (p->>'access_rights')::integer IS DISTINCT FROM 0 OR equity IS NULL OR equity <= 0 OR current_cash IS NULL OR current_cash <= 0 OR
       stop_loss IS NULL OR stop_loss < 0 OR NEW.risk IS NULL OR NEW.risk <= 0 OR
       NEW.volume IS NULL OR NEW.volume <= 0 OR
       jsonb_typeof(p->'gross_volume') IS DISTINCT FROM 'object' OR
       NOT ((p->'gross_volume') ? NEW.symbol_id::text) THEN
        RAISE EXCEPTION 'DAY_BUDGET_UNVERIFIED: incomplete stop-risk proof';
    END IF;
    SELECT CASE WHEN bool_and((mark.costs_per_unit->>v.key)::numeric >= 0
                  AND mark.costs_per_unit ? v.key AND v.value::numeric > 0)
           THEN sum(v.value::numeric * (mark.costs_per_unit->>v.key)::numeric / 100) END
        INTO expenses FROM jsonb_each_text(p->'gross_volume') v;
    candidate := ceil(100*(NEW.risk::numeric +
           NEW.volume * (mark.costs_per_unit->>NEW.symbol_id::text)::numeric / 100))/100;
    IF expenses IS NULL OR candidate IS NULL THEN
        RAISE EXCEPTION 'DAY_BUDGET_UNVERIFIED: missing fee or slippage estimate';
    END IF;

    -- A previous send only leaves this reserve once its definitive outcome
    -- predates the new book read. Pending, partial and ambiguous sends stay reserved.
    SELECT CASE WHEN count(*)=count(r.planned_usd) THEN coalesce(sum(r.planned_usd),0) END
      INTO outstanding FROM trading_intents i
      LEFT JOIN day_budget_reservations r USING(entry_key)
      WHERE i.account_id=NEW.account_id AND i.kind='open' AND i.id<>NEW.id
      AND NOT EXISTS (SELECT 1 FROM trading_events e WHERE e.account_id=i.account_id
        AND e.entry_key=i.entry_key AND e.received_at < started
        AND (e.kind IN ('ORDER_FILLED','RECONCILED_FILL','ORDER_REJECTED','ORDER_CANCELLED','ORDER_EXPIRED','ORDER_ERROR','ERROR_RES','RECONCILED_ABSENT')
          OR (e.kind='REFUSED_BEFORE_SEND' AND NOT EXISTS
              (SELECT 1 FROM trading_events other WHERE other.entry_key=i.entry_key AND other.kind<>e.kind))));
    IF outstanding IS NULL THEN RAISE EXCEPTION 'DAY_BUDGET_UNVERIFIED: unresolved prior intent'; END IF;
    loss_limit := floor(baseline * CASE WHEN NEW.account_id=43002148 THEN 4 ELSE 2 END)/100;
    IF (NEW.account_id=43002148 AND candidate > baseline*0.08) OR
       greatest(0,baseline - (least(current_cash,equity)-mark.net_external_flow))
           + greatest(stop_loss,NEW.risk::numeric) + expenses + outstanding > loss_limit THEN
        RAISE EXCEPTION 'DAY_LOSS_BUDGET: stop exposure and costs exceed remaining Singapore-day allowance';
    END IF;
    INSERT INTO day_budget_reservations VALUES(NEW.entry_key,candidate);
    RETURN NEW;
END $$;
CREATE TRIGGER enforce_account_day_budget AFTER INSERT ON trading_intents
    FOR EACH ROW WHEN (NEW.kind='open') EXECUTE FUNCTION check_account_day_budget();
