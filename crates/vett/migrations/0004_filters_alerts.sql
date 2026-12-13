-- Per-chat pump.fun filter.
ALTER TABLE chats ADD COLUMN block_pumpfun INTEGER NOT NULL DEFAULT 0;

-- How many times the scout has vetted a token (a second pass waits for stricter presets' minimum age).
ALTER TABLE tokens ADD COLUMN passes INTEGER NOT NULL DEFAULT 0;

-- Alerts already sent, so a chat hears about a token at most once.
CREATE TABLE alerts (
    chat_id  INTEGER NOT NULL,
    mint     TEXT NOT NULL,
    action   TEXT NOT NULL,
    sent_at  INTEGER NOT NULL,
    PRIMARY KEY (chat_id, mint)
);
