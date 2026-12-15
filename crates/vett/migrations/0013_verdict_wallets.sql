-- Large holders and top traders seen with each verdict (deep stage only). With outcomes, this is
-- Vett's wallet memory: who profited early on tokens that later rugged.
CREATE TABLE verdict_wallets (
    verdict_id    INTEGER NOT NULL REFERENCES verdicts (id),
    address       TEXT NOT NULL,
    role          TEXT NOT NULL,        -- holder | trader
    pct           REAL,                 -- holder: share of supply, percent
    pnl_usd       REAL,                 -- trader: realized PnL on this token; holder: lifetime realized PnL
    tokens_traded INTEGER,              -- holder: distinct tokens ever traded (wallet PnL)
    PRIMARY KEY (verdict_id, address, role)
);
CREATE INDEX verdict_wallets_address ON verdict_wallets (address);
