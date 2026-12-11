-- Tokens the scout has seen, and when they become due for vetting.
CREATE TABLE tokens (
    mint          TEXT PRIMARY KEY,
    symbol        TEXT,
    name          TEXT,
    source        TEXT NOT NULL,          -- ws_graduated | ws_dex_new | ws_launchpad_new | megafilter | manual
    pool_address  TEXT,
    pool_created  INTEGER,                -- unix seconds
    first_seen    INTEGER NOT NULL,
    due_at        INTEGER NOT NULL,       -- vet no earlier than this (min token age)
    status        TEXT NOT NULL DEFAULT 'pending',  -- pending | vetted | failed
    attempts      INTEGER NOT NULL DEFAULT 0,
    last_error    TEXT
);
CREATE INDEX tokens_due ON tokens (status, due_at);

-- One row per vetting. JSON columns keep the full evidence so memos and proofs can be rebuilt.
CREATE TABLE verdicts (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    mint            TEXT NOT NULL,
    symbol          TEXT,
    name            TEXT,
    pool_address    TEXT,
    dex             TEXT,
    vetted_at       INTEGER NOT NULL,
    stage           TEXT NOT NULL,        -- screened | full
    action          TEXT NOT NULL,        -- buy | watch | skip
    decision_row    INTEGER NOT NULL,
    score           INTEGER NOT NULL,
    preset          TEXT NOT NULL,
    reserve_usd     REAL,
    price_usd       REAL,
    reasons_json    TEXT NOT NULL,
    checks_json     TEXT NOT NULL,
    facts_json      TEXT NOT NULL,
    judgments_json  TEXT,
    batch_index     INTEGER,              -- vett_registry batch this verdict was committed in
    leaf_hash       TEXT
);
CREATE INDEX verdicts_mint ON verdicts (mint);
CREATE INDEX verdicts_time ON verdicts (vetted_at);
CREATE INDEX verdicts_uncommitted ON verdicts (batch_index) WHERE batch_index IS NULL;

-- Follow-ups at +1h / +24h: what actually happened after the verdict (the report card).
CREATE TABLE outcomes (
    verdict_id      INTEGER NOT NULL REFERENCES verdicts (id),
    horizon         TEXT NOT NULL,        -- 1h | 24h
    checked_at      INTEGER NOT NULL,
    reserve_usd     REAL,
    price_usd       REAL,
    price_change_pct REAL,
    outcome         TEXT NOT NULL,        -- alive | lp_pulled | crashed | dead | unknown
    facts_json      TEXT,
    PRIMARY KEY (verdict_id, horizon)
);
