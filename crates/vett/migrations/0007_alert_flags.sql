-- Whether the alert carried the "early holders cashed out" warning (NULL: no top-trader data),
-- so the report card can compare flagged and unflagged alerts.
ALTER TABLE alerts ADD COLUMN early_flag INTEGER;
