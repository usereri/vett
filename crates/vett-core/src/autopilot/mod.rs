//! Autopilot: price guard now; agent wallets, execution and exits land on days 5–7.

pub mod price_guard;

pub use price_guard::{GuardInput, GuardLimits, GuardResult, check_price_guard};
