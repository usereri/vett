pub const REGISTRY_SEED: &[u8] = b"registry";
pub const BATCH_SEED: &[u8] = b"batch";

/// A batch may not claim verdicts from the future (allowing for clock drift).
pub const MAX_FUTURE_DRIFT_SECS: i64 = 120;
