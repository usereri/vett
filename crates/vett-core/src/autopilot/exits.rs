//! Exit rules for Autopilot positions. Pure: the watcher feeds the latest price, liquidity and the
//! position's progress, and gets back what to sell now (all of it, or a slice), with the numbers
//! that made the rule fire.
//!
//! Each profile takes profit in steps ("trims") instead of all at once: memecoins often pump and
//! then rug at the top, so banking part of a rally beats waiting for one big target. After the
//! first trim the stop moves to breakeven; after the last trim, a trailing stop (if any) rides
//! the remainder.

use serde::Serialize;

/// Sell `sell` (a fraction of the original position) when the price is up `gain` from entry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trim {
    pub gain: f64,
    pub sell: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExitProfile {
    pub name: &'static str,
    /// Before any trim: sell everything this fraction below entry (0.30 = −30%).
    pub stop_loss: f64,
    pub trims: &'static [Trim],
    /// After the last trim: sell the rest this fraction below the peak (None: the last trim sells all).
    pub trailing: Option<f64>,
    /// Sell everything after holding this long.
    pub max_hold_secs: i64,
    /// Sell everything when pool liquidity falls this fraction below its level at entry.
    pub lp_drop: f64,
}

pub const PROFILES: [ExitProfile; 3] = [
    ExitProfile {
        name: "tight",
        stop_loss: 0.20,
        trims: &[Trim { gain: 0.25, sell: 0.50 }, Trim { gain: 0.50, sell: 0.50 }],
        trailing: None,
        max_hold_secs: 2 * 3600,
        lp_drop: 0.5,
    },
    ExitProfile {
        name: "normal",
        stop_loss: 0.30,
        trims: &[Trim { gain: 0.30, sell: 0.33 }, Trim { gain: 0.60, sell: 0.33 }],
        trailing: Some(0.25),
        max_hold_secs: 4 * 3600,
        lp_drop: 0.5,
    },
    ExitProfile {
        name: "loose",
        stop_loss: 0.50,
        trims: &[Trim { gain: 0.50, sell: 0.25 }, Trim { gain: 1.00, sell: 0.25 }, Trim { gain: 2.00, sell: 0.25 }],
        trailing: Some(0.35),
        max_hold_secs: 12 * 3600,
        lp_drop: 0.5,
    },
];

pub fn profile(name: &str) -> ExitProfile {
    PROFILES.iter().copied().find(|p| p.name == name).unwrap_or(PROFILES[1])
}

impl ExitProfile {
    /// One line for the panel, e.g. "stop −30%, +30% sell 33%, +60% sell 33%, rest trails 25% below peak, max 4 h".
    pub fn describe(&self) -> String {
        let mut parts = vec![format!("stop −{:.0}%", self.stop_loss * 100.0)];
        for (i, t) in self.trims.iter().enumerate() {
            let last = i + 1 == self.trims.len() && self.trailing.is_none();
            parts.push(if last {
                format!("+{:.0}% sell the rest", t.gain * 100.0)
            } else {
                format!("+{:.0}% sell {:.0}%", t.gain * 100.0, t.sell * 100.0)
            });
        }
        if let Some(t) = self.trailing {
            parts.push(format!("rest trails {:.0}% below peak", t * 100.0));
        }
        parts.push(format!("max {} h", self.max_hold_secs / 3600));
        parts.join(", ")
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    pub entry_price: f64,
    pub entry_reserve: Option<f64>,
    pub price: Option<f64>,
    pub reserve: Option<f64>,
    pub held_secs: i64,
    /// Trims already taken.
    pub trims_done: usize,
    /// Highest price seen since entry.
    pub peak_price: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum ExitTrigger {
    LiquidityPulled { from_usd: f64, to_usd: f64 },
    StopLoss { change: f64 },
    Breakeven { change: f64 },
    TakeProfit { change: f64, step: usize, of: usize },
    Trailing { from_peak: f64, change: f64 },
    MaxHold { hours: f64 },
    /// The pool's price shows a big gain a sale can't realise: one side of the pool was drained,
    /// which inflates the quoted price (and the USD liquidity valued at it).
    PriceUnreal { shown: f64, real: f64 },
}

impl std::fmt::Display for ExitTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LiquidityPulled { from_usd, to_usd } => {
                write!(f, "liquidity pulled: ${:.0} → ${:.0} ({:.0}%)", from_usd, to_usd, (to_usd / from_usd - 1.0) * 100.0)
            }
            Self::StopLoss { change } => write!(f, "stop-loss: price {:+.0}% vs entry", change * 100.0),
            Self::Breakeven { change } => write!(f, "breakeven stop: price {:+.0}% vs entry after taking profit", change * 100.0),
            Self::TakeProfit { change, step, of } => write!(f, "take-profit {step}/{of}: price {:+.0}% vs entry", change * 100.0),
            Self::Trailing { from_peak, change } => {
                write!(f, "trailing stop: {:.0}% below the peak, {:+.0}% vs entry", from_peak * 100.0, change * 100.0)
            }
            Self::MaxHold { hours } => write!(f, "max hold: held {hours:.1} h"),
            Self::PriceUnreal { shown, real } => write!(
                f,
                "liquidity drained: the pool shows {:+.0}% but a sale returns {:+.0}%, so the price isn't real",
                shown * 100.0,
                real * 100.0
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExitAction {
    /// Sell everything that's left.
    All(ExitTrigger),
    /// Sell this fraction of the *original* position (a trim).
    Part { fraction: f64, trigger: ExitTrigger },
}

impl ExitAction {
    pub fn trigger(&self) -> ExitTrigger {
        match self {
            Self::All(t) | Self::Part { trigger: t, .. } => *t,
        }
    }
}

/// What to sell now, in order of urgency: liquidity pulled, stop (or breakeven stop), the next
/// trim, the trailing stop, max hold. None: hold.
pub fn next_exit(s: &Snapshot, p: &ExitProfile) -> Option<ExitAction> {
    if let (Some(from), Some(to)) = (s.entry_reserve, s.reserve)
        && from > 0.0
        && to < from * (1.0 - p.lp_drop)
    {
        return Some(ExitAction::All(ExitTrigger::LiquidityPulled { from_usd: from, to_usd: to }));
    }
    if let Some(price) = s.price.filter(|_| s.entry_price > 0.0) {
        let change = price / s.entry_price - 1.0;
        if s.trims_done == 0 && change <= -p.stop_loss {
            return Some(ExitAction::All(ExitTrigger::StopLoss { change }));
        }
        if s.trims_done > 0 && change <= 0.0 {
            return Some(ExitAction::All(ExitTrigger::Breakeven { change }));
        }
        if let Some(t) = p.trims.get(s.trims_done)
            && change >= t.gain
        {
            let trigger = ExitTrigger::TakeProfit { change, step: s.trims_done + 1, of: p.trims.len() };
            let last = s.trims_done + 1 == p.trims.len();
            return Some(if last && p.trailing.is_none() { ExitAction::All(trigger) } else { ExitAction::Part { fraction: t.sell, trigger } });
        }
        if s.trims_done >= p.trims.len()
            && let (Some(trail), Some(peak)) = (p.trailing, s.peak_price)
            && peak > 0.0
            && price <= peak * (1.0 - trail)
        {
            return Some(ExitAction::All(ExitTrigger::Trailing { from_peak: 1.0 - price / peak, change }));
        }
    }
    (s.held_secs >= p.max_hold_secs).then(|| ExitAction::All(ExitTrigger::MaxHold { hours: s.held_secs as f64 / 3600.0 }))
}

/// What to do with a take-profit once a quote says what selling actually returns. `shown` is the
/// pool price's gain, `real` the quote's gain on the tokens being sold, `target` the trim's gain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProfitCheck {
    /// The gain is real: take the profit.
    Take,
    /// The gain isn't there yet (a stale or thin price): wait for the next check.
    Wait,
    /// A sale loses money while the pool shows a profit: the pool was drained. Sell everything.
    Unreal,
}

pub fn check_profit(real: f64, target: f64) -> ProfitCheck {
    if real >= target * 0.5 {
        ProfitCheck::Take
    } else if real < 0.0 {
        ProfitCheck::Unreal
    } else {
        ProfitCheck::Wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(price: f64, reserve: f64, held_min: i64, trims_done: usize, peak: f64) -> Snapshot {
        Snapshot {
            entry_price: 1.0,
            entry_reserve: Some(30_000.0),
            price: Some(price),
            reserve: Some(reserve),
            held_secs: held_min * 60,
            trims_done,
            peak_price: Some(peak),
        }
    }

    #[test]
    fn normal_profile_walks_the_ladder() {
        let p = profile("normal");
        assert_eq!(next_exit(&snap(1.1, 29_000.0, 30, 0, 1.1), &p), None);
        assert!(matches!(next_exit(&snap(0.69, 25_000.0, 30, 0, 1.0), &p), Some(ExitAction::All(ExitTrigger::StopLoss { .. }))));
        // +30%: trim 1 sells a third.
        assert!(matches!(next_exit(&snap(1.31, 30_000.0, 30, 0, 1.31), &p), Some(ExitAction::Part { fraction, .. }) if (fraction - 0.33).abs() < 1e-9));
        // After a trim, back to entry: breakeven stop sells the rest.
        assert!(matches!(next_exit(&snap(0.99, 30_000.0, 30, 1, 1.4), &p), Some(ExitAction::All(ExitTrigger::Breakeven { .. }))));
        // +60%: trim 2.
        assert!(matches!(next_exit(&snap(1.61, 30_000.0, 30, 1, 1.61), &p), Some(ExitAction::Part { .. })));
        // All trims done: ride until 25% below the peak.
        assert_eq!(next_exit(&snap(2.6, 30_000.0, 30, 2, 3.0), &p), None);
        assert!(matches!(next_exit(&snap(2.2, 30_000.0, 30, 2, 3.0), &p), Some(ExitAction::All(ExitTrigger::Trailing { .. }))));
    }

    #[test]
    fn tight_profile_sells_the_rest_at_its_last_trim() {
        let p = profile("tight");
        assert!(matches!(next_exit(&snap(1.26, 30_000.0, 10, 0, 1.26), &p), Some(ExitAction::Part { .. })));
        assert!(matches!(next_exit(&snap(1.51, 30_000.0, 10, 1, 1.51), &p), Some(ExitAction::All(ExitTrigger::TakeProfit { step: 2, .. }))));
    }

    #[test]
    fn liquidity_and_max_hold_sell_everything() {
        let p = profile("normal");
        // A rug on the way up still exits fully, even mid-ladder.
        assert!(matches!(next_exit(&snap(2.0, 500.0, 30, 1, 2.0), &p), Some(ExitAction::All(ExitTrigger::LiquidityPulled { .. }))));
        assert!(matches!(next_exit(&snap(1.0, 30_000.0, 241, 0, 1.0), &p), Some(ExitAction::All(ExitTrigger::MaxHold { .. }))));
    }

    #[test]
    fn missing_data_never_fires_price_rules() {
        let s = Snapshot { entry_price: 1.0, entry_reserve: None, price: None, reserve: None, held_secs: 60, trims_done: 0, peak_price: None };
        assert_eq!(next_exit(&s, &profile("tight")), None);
        assert_eq!(profile("nonsense"), profile("normal"));
        assert_eq!(ExitTrigger::StopLoss { change: -0.32 }.to_string(), "stop-loss: price -32% vs entry");
        assert_eq!(profile("normal").describe(), "stop −30%, +30% sell 33%, +60% sell 33%, rest trails 25% below peak, max 4 h");
        assert_eq!(profile("tight").describe(), "stop −20%, +25% sell 50%, +50% sell the rest, max 2 h");
    }

    #[test]
    fn take_profit_needs_a_real_gain() {
        assert_eq!(check_profit(0.45, 0.5), ProfitCheck::Take);
        assert_eq!(check_profit(0.10, 0.5), ProfitCheck::Wait);
        // DEFIB: the pool showed +1,219,767% while a sale returned -99%.
        assert_eq!(check_profit(-0.99, 0.5), ProfitCheck::Unreal);
        let t = ExitTrigger::PriceUnreal { shown: 12197.67, real: -0.99 };
        assert!(t.to_string().starts_with("liquidity drained"));
    }
}
