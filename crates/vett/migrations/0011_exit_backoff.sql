-- After a failed sale, the exit engine waits before retrying (20 s doubling, up to 10 min).
ALTER TABLE positions ADD COLUMN next_exit_at INTEGER;
