-- Chats allowed to use an invite-only instance (VETT_ACCESS_CODE). Chats that already exist keep access.
CREATE TABLE chat_access (
    chat_id    INTEGER PRIMARY KEY,
    granted_at INTEGER NOT NULL
);
INSERT INTO chat_access (chat_id, granted_at) SELECT chat_id, created_at FROM chats;

-- On-demand reports per chat, for the daily limit (VETT_DAILY_VETTS).
CREATE TABLE vett_requests (
    chat_id INTEGER NOT NULL,
    at      INTEGER NOT NULL
);
CREATE INDEX vett_requests_chat ON vett_requests (chat_id, at);
