-- The outcomes table (0001) now gets a row per verdict and horizon (1h | 6h | 24h), measured
-- live by the scout or backfilled from price candles. facts_json holds {"source": "live" | "ohlcv"}.
CREATE INDEX IF NOT EXISTS outcomes_horizon ON outcomes (horizon);

-- Latest price and liquidity of recent verdicts' pools (the report page's "now" column).
CREATE TABLE pool_now (
    pool_address TEXT PRIMARY KEY,
    base_token   TEXT,
    price_base   REAL,
    price_quote  REAL,
    reserve_usd  REAL,
    at           INTEGER NOT NULL
);
