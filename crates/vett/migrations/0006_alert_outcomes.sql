-- What the token looked like when the chat was alerted, so outcomes can be measured against it.
ALTER TABLE alerts ADD COLUMN symbol TEXT;
ALTER TABLE alerts ADD COLUMN pool_address TEXT;
ALTER TABLE alerts ADD COLUMN price_usd REAL;
ALTER TABLE alerts ADD COLUMN reserve_usd REAL;
-- When a follow-up look found a BUY alert no longer eligible.
ALTER TABLE alerts ADD COLUMN dropped_at INTEGER;
ALTER TABLE alerts ADD COLUMN drop_reason TEXT;

-- Follow-up looks at tokens a chat was alerted about (BUY or WATCH), every 30 minutes.
ALTER TABLE tokens ADD COLUMN followups INTEGER NOT NULL DEFAULT 0;

-- Price and liquidity at +1h / +6h / +24h after each BUY alert: the report card.
CREATE TABLE alert_outcomes (
    chat_id     INTEGER NOT NULL,
    mint        TEXT NOT NULL,
    horizon     TEXT NOT NULL,   -- 1h | 6h | 24h
    checked_at  INTEGER NOT NULL,
    price_usd   REAL,
    reserve_usd REAL,
    PRIMARY KEY (chat_id, mint, horizon)
);
