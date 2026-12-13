-- The Telegram message an alert was sent as, so a WATCH alert can be removed once the token is upgraded or dropped.
ALTER TABLE alerts ADD COLUMN message_id INTEGER;
