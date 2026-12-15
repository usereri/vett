-- Per-chat overrides of preset values (NULL = the preset's own value).
ALTER TABLE chats ADD COLUMN age_min INTEGER;       -- minimum token age, minutes
ALTER TABLE chats ADD COLUMN liq_min REAL;          -- minimum pool liquidity, USD
ALTER TABLE chats ADD COLUMN buy_score INTEGER;     -- BUY-eligible at this score
