use anchor_lang::prelude::*;

#[error_code]
pub enum RegistryError {
    #[msg("Only the registry authority can do this")]
    Unauthorized,
    #[msg("A batch must contain at least one verdict")]
    EmptyBatch,
    #[msg("from_ts must not be after to_ts")]
    BadRange,
    #[msg("Batch claims verdicts from the future")]
    FutureBatch,
    #[msg("Counter overflow")]
    Overflow,
}
