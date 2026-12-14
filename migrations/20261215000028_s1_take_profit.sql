-- Definitions only. No account is opted in by migrating, and historical
-- intents stay unplanned. All distances refer to the original stop, not equity.
INSERT INTO setting_definitions (key, kind, min_value, max_value, description, source) VALUES
 ('trading.s1_tp1_pct_r', 'integer', 1, NULL,
  'First target as a percentage of initial stop distance. Account override only.', 'S1 staged exits'),
 ('trading.s1_tp2_pct_r', 'integer', 1, NULL,
  'Final target as a percentage of initial stop distance, strictly above TP1. Account override only.', 'S1 staged exits'),
 ('trading.s1_tp1_close_pct', 'integer', 0, 99,
  'Account override. Zero or absent keeps trailing only. Set last to opt new entries into staged exits.', 'S1 staged exits');

-- Commit the frozen plan in the same unique, append-only row as the open.
ALTER TABLE trading_intents ADD COLUMN s1_take_profit JSONB;
ALTER TABLE strategy1_fills DROP CONSTRAINT strategy1_fills_kind_check;
ALTER TABLE strategy1_fills ADD CONSTRAINT strategy1_fills_kind_check
    CHECK (kind IN ('open', 'trail', 'broker_exit', 'tp1'));
