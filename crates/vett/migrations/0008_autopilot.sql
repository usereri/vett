-- Autopilot: one agent wallet per Telegram chat (private chats only).
CREATE TABLE agent_wallets (
    chat_id             INTEGER PRIMARY KEY,
    pubkey              TEXT NOT NULL,
    secret_enc          BLOB NOT NULL,        -- nonce(12) || AES-256-GCM(64-byte keypair), AAD = chat + pubkey
    created_at          INTEGER NOT NULL,
    enabled             INTEGER NOT NULL DEFAULT 0,
    trade_lamports      INTEGER NOT NULL DEFAULT 10000000,   -- 0.01 SOL per buy
    daily_cap_lamports  INTEGER NOT NULL DEFAULT 50000000,   -- 0.05 SOL per rolling 24 h
    max_positions       INTEGER NOT NULL DEFAULT 2
);

-- Every Autopilot buy, from the moment it is attempted. 'opening' rows count toward the daily
-- cap, so two alerts at once can't both slip under it.
CREATE TABLE positions (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id          INTEGER NOT NULL,
    mint             TEXT NOT NULL,
    symbol           TEXT,
    pool_address     TEXT,
    status           TEXT NOT NULL,          -- opening | open | closed | failed
    opened_at        INTEGER NOT NULL,
    sol_in_lamports  INTEGER NOT NULL,       -- swap input (fees and account rent not included)
    tokens_raw       TEXT,
    decimals         INTEGER,
    entry_price_usd  REAL,
    guard_json       TEXT,
    buy_sig          TEXT,
    closed_at        INTEGER,
    sol_out_lamports INTEGER,
    sell_sig         TEXT,
    exit_reason      TEXT,
    error            TEXT
);
CREATE INDEX positions_chat ON positions (chat_id, status);
