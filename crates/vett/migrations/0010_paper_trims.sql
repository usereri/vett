-- Paper trading: the same rules and real quotes, a virtual SOL balance, nothing signed or sent.
ALTER TABLE agent_wallets ADD COLUMN mode TEXT NOT NULL DEFAULT 'live';            -- live | paper
ALTER TABLE agent_wallets ADD COLUMN paper_lamports INTEGER NOT NULL DEFAULT 1000000000;

ALTER TABLE positions ADD COLUMN paper INTEGER NOT NULL DEFAULT 0;
-- Profit taken in steps: tokens_raw is the original amount, tokens_left what's still held.
ALTER TABLE positions ADD COLUMN tokens_left TEXT;
ALTER TABLE positions ADD COLUMN trims_done INTEGER NOT NULL DEFAULT 0;
ALTER TABLE positions ADD COLUMN peak_price_usd REAL;

-- Every sell (trims and the final exit), for the history and P&L.
CREATE TABLE position_sells (
    position_id INTEGER NOT NULL REFERENCES positions (id),
    at          INTEGER NOT NULL,
    tokens_raw  TEXT NOT NULL,
    sol_out     INTEGER NOT NULL,
    sig         TEXT,
    reason      TEXT NOT NULL
);

-- Buys the price guard blocked, with the market price then and 1 h later: was the guard right?
CREATE TABLE blocked_buys (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id      INTEGER NOT NULL,
    mint         TEXT NOT NULL,
    symbol       TEXT,
    pool_address TEXT,
    blocked_at   INTEGER NOT NULL,
    price_usd    REAL,
    reserve_usd  REAL,
    reason       TEXT NOT NULL,
    paper        INTEGER NOT NULL DEFAULT 0,
    price_1h     REAL,
    reserve_1h   REAL
);
CREATE INDEX blocked_buys_chat ON blocked_buys (chat_id, blocked_at);
