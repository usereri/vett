//! Autopilot logic that needs no wallet: the price guard and the exit rules.

pub mod exits;
pub mod price_guard;

pub use exits::{ExitAction, ExitProfile, ExitTrigger, Snapshot, next_exit, check_profit, ProfitCheck};
pub use price_guard::{GuardInput, GuardLimits, GuardResult, check_price_guard};
