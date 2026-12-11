-- Batches committed to the vett_registry program (one row per onchain Batch account).
CREATE TABLE batches (
    batch_index   INTEGER PRIMARY KEY,
    root_hex      TEXT NOT NULL,
    count         INTEGER NOT NULL,
    from_ts       INTEGER NOT NULL,
    to_ts         INTEGER NOT NULL,
    batch_pda     TEXT NOT NULL,
    tx_signature  TEXT NOT NULL,
    cluster       TEXT NOT NULL,
    committed_at  INTEGER NOT NULL
);
