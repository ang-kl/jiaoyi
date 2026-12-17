-- Keep the settings catalogue consistent with the account-specific default.
-- All account values, including an explicit opt-out, remain unchanged.
UPDATE setting_definitions
SET description = 'Account override. Zero keeps trailing only. Absent uses a full 1R TP on the designated Live and Demo accounts and trailing only elsewhere. Set 1-99 last for staged exits.'
WHERE key = 'trading.s1_tp1_close_pct' AND source = 'S1 staged exits';
