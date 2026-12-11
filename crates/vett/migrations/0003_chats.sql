-- Telegram chats subscribed to alerts, with their rule preset and alert level.
CREATE TABLE chats (
    chat_id     INTEGER PRIMARY KEY,
    preset      TEXT NOT NULL DEFAULT 'balanced',   -- degen | balanced | strict
    min_action  TEXT NOT NULL DEFAULT 'buy',        -- buy (buy only) | watch (buy + watch)
    active      INTEGER NOT NULL DEFAULT 1,
    created_at  INTEGER NOT NULL
);
