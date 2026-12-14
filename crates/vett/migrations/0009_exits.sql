-- Exit profile per wallet: tight | normal | loose (see vett_core::autopilot::exits).
ALTER TABLE agent_wallets ADD COLUMN exit_profile TEXT NOT NULL DEFAULT 'normal';

-- What the exit engine needs and last saw for each position.
ALTER TABLE positions ADD COLUMN entry_reserve_usd REAL;   -- pool liquidity at buy
ALTER TABLE positions ADD COLUMN last_price_usd REAL;
ALTER TABLE positions ADD COLUMN last_reserve_usd REAL;
ALTER TABLE positions ADD COLUMN last_checked INTEGER;
ALTER TABLE positions ADD COLUMN exit_attempts INTEGER NOT NULL DEFAULT 0;
