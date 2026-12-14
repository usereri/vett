//! Exit rules for Autopilot positions. Pure: the watcher feeds the latest price and liquidity,
//! and gets back the first rule that fires, with the numbers that made it fire.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExitProfile {
    pub name: &'static str,
    /// Sell when the price is this fraction below entry (0.30 = −30%).
    pub stop_loss: f64,
    /// Sell when the price is this fraction above entry (0.60 = +60%).
    pub take_profit: f64,
    /// Sell after holding this long, whatever the price.
    pub max_hold_secs: i64,
    /// Sell when pool liquidity falls this fraction below its level at entry (0.5 = halved).
    pub lp_drop: f64,
}

pub const PROFILES: [ExitProfile; 3] = [
    ExitProfile { name: "tight", stop_loss: 0.20, take_profit: 0.30, max_hold_secs: 2 * 3600, lp_drop: 0.5 },
    ExitProfile { name: "normal", stop_loss: 0.30, take_profit: 0.60, max_hold_secs: 4 * 3600, lp_drop: 0.5 },
    ExitProfile { name: "loose", stop_loss: 0.50, take_profit: 1.50, max_hold_secs: 12 * 3600, lp_drop: 0.5 },
];

pub fn profile(name: &str) -> ExitProfile {
    PROFILES.iter().copied().find(|p| p.name == name).unwrap_or(PROFILES[1])
}

#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    pub entry_price: f64,
    pub entry_reserve: Option<f64>,
    pub price: Option<f64>,
    pub reserve: Option<f64>,
    pub held_secs: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum ExitTrigger {
    LiquidityPulled { from_usd: f64, to_usd: f64 },
    StopLoss { change: f64 },
    TakeProfit { change: f64 },
    MaxHold { hours: f64 },
}

impl std::fmt::Display for ExitTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LiquidityPulled { from_usd, to_usd } => {
                write!(f, "liquidity pulled: ${:.0} → ${:.0} ({:.0}%)", from_usd, to_usd, (to_usd / from_usd - 1.0) * 100.0)
            }
            Self::StopLoss { change } => write!(f, "stop-loss: price {:+.0}% vs entry", change * 100.0),
            Self::TakeProfit { change } => write!(f, "take-profit: price {:+.0}% vs entry", change * 100.0),
            Self::MaxHold { hours } => write!(f, "max hold: held {hours:.1} h"),
        }
    }
}

/// First rule that fires, in order of urgency: liquidity, stop-loss, take-profit, max hold.
pub fn exit_trigger(s: &Snapshot, p: &ExitProfile) -> Option<ExitTrigger> {
    if let (Some(from), Some(to)) = (s.entry_reserve, s.reserve)
        && from > 0.0
        && to < from * (1.0 - p.lp_drop)
    {
        return Some(ExitTrigger::LiquidityPulled { from_usd: from, to_usd: to });
    }
    if let Some(price) = s.price.filter(|_| s.entry_price > 0.0) {
        let change = price / s.entry_price - 1.0;
        if change <= -p.stop_loss {
            return Some(ExitTrigger::StopLoss { change });
        }
        if change >= p.take_profit {
            return Some(ExitTrigger::TakeProfit { change });
        }
    }
    (s.held_secs >= p.max_hold_secs).then(|| ExitTrigger::MaxHold { hours: s.held_secs as f64 / 3600.0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(price: f64, reserve: f64, held_min: i64) -> Snapshot {
        Snapshot { entry_price: 1.0, entry_reserve: Some(30_000.0), price: Some(price), reserve: Some(reserve), held_secs: held_min * 60 }
    }

    #[test]
    fn rules_fire_in_order() {
        let p = profile("normal");
        assert_eq!(exit_trigger(&snap(1.1, 29_000.0, 30), &p), None);
        // A rug: liquidity gone and price crashed. Liquidity is reported, it explains the crash.
        assert!(matches!(exit_trigger(&snap(0.1, 500.0, 30), &p), Some(ExitTrigger::LiquidityPulled { .. })));
        assert!(matches!(exit_trigger(&snap(0.69, 25_000.0, 30), &p), Some(ExitTrigger::StopLoss { .. })));
        assert!(matches!(exit_trigger(&snap(1.61, 40_000.0, 30), &p), Some(ExitTrigger::TakeProfit { .. })));
        assert!(matches!(exit_trigger(&snap(1.0, 30_000.0, 241), &p), Some(ExitTrigger::MaxHold { .. })));
    }

    #[test]
    fn missing_data_never_fires_price_rules() {
        let s = Snapshot { entry_price: 1.0, entry_reserve: None, price: None, reserve: None, held_secs: 60 };
        assert_eq!(exit_trigger(&s, &profile("tight")), None);
        assert_eq!(profile("nonsense"), profile("normal"));
        assert_eq!(ExitTrigger::StopLoss { change: -0.32 }.to_string(), "stop-loss: price -32% vs entry");
    }
}
