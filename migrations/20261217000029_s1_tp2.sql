-- A terminal software close has its own durable intent and fill.
ALTER TABLE strategy1_fills DROP CONSTRAINT strategy1_fills_kind_check;
ALTER TABLE strategy1_fills ADD CONSTRAINT strategy1_fills_kind_check
    CHECK (kind IN ('open', 'trail', 'broker_exit', 'tp1', 'tp2'));
