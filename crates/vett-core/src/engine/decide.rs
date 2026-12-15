//! The decision truth table: checks + score + Jev judgments → buy | watch | skip.
//!
//! | # | Condition (first match wins)                               | Action |
//! |---|------------------------------------------------------------|--------|
//! | 1 | any hard check failed                                      | skip   |
//! | 2 | Jev: scam-style wording = yes                              | skip   |
//! | 3 | Jev: impersonation = yes                                   | skip   |
//! | 4 | score < buy threshold − 20                                 | skip   |
//! | 5 | score < buy threshold                                      | watch  |
//! | 6 | sellability, holders or LP removal unknown                 | watch  |
//! | 7 | Jev: scam wording or impersonation unsettled               | watch  |
//! | 8 | otherwise (warnings allowed, counted in the reason)        | buy    |
//!
//! "buy" means buy-eligible: Autopilot still applies the user's caps and the price guard.

use serde::Serialize;

use super::checks::{CheckResult, Status};
use super::rules::Rules;
use crate::judgments::{TokenJudgments, Verdict3};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Buy,
    Watch,
    Skip,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Buy => "buy",
            Action::Watch => "watch",
            Action::Skip => "skip",
        }
    }

    /// The verdict as shown to people. A research call, not a trade instruction.
    pub fn label(self) -> &'static str {
        match self {
            Action::Buy => "CLEARED",
            Action::Watch => "MONITOR",
            Action::Skip => "REJECTED",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Decision {
    pub action: Action,
    /// Which table row decided (1..=8).
    pub row: u8,
    pub reasons: Vec<String>,
}

const CRITICAL: &[&str] = &["sellable", "top10", "lp_removal"];

pub fn decide(checks: &[CheckResult], score: i32, judgments: Option<&TokenJudgments>, rules: &Rules) -> Decision {
    let d = |action, row, reasons: Vec<String>| Decision { action, row, reasons };

    let hard: Vec<String> = checks.iter().filter(|c| c.hard).map(|c| format!("{}: {}", c.label, c.detail)).collect();
    if !hard.is_empty() {
        return d(Action::Skip, 1, hard);
    }
    let scam = judgments.map(|j| j.scam_language()).unwrap_or(Verdict3::Unknown);
    let imp = judgments.map(|j| j.impersonation()).unwrap_or(Verdict3::Unknown);
    if scam == Verdict3::Yes {
        return d(Action::Skip, 2, vec!["Description promises profits or urges fast buying.".into()]);
    }
    if imp == Verdict3::Yes {
        return d(Action::Skip, 3, vec!["Poses as an established brand's or person's official token.".into()]);
    }
    let warn_reasons = || {
        checks
            .iter()
            .filter(|c| matches!(c.status, Status::Warn | Status::Fail))
            .map(|c| format!("{}: {}", c.label, c.detail))
            .collect::<Vec<_>>()
    };
    if score < rules.min_buy_score - 20 {
        let mut r = vec![format!("Score {score} is far below your {} clearance threshold.", rules.min_buy_score)];
        r.extend(warn_reasons());
        return d(Action::Skip, 4, r);
    }
    if score < rules.min_buy_score {
        let mut r = vec![format!("Score {score} is below your {} clearance threshold.", rules.min_buy_score)];
        r.extend(warn_reasons());
        return d(Action::Watch, 5, r);
    }
    let unknown: Vec<String> = checks
        .iter()
        .filter(|c| CRITICAL.contains(&c.id.as_str()) && c.status == Status::Unknown)
        .map(|c| format!("{}: {}", c.label, c.detail))
        .collect();
    if !unknown.is_empty() {
        return d(Action::Watch, 6, unknown);
    }
    if scam == Verdict3::Unsettled || imp == Verdict3::Unsettled {
        return d(Action::Watch, 7, vec!["The description or name is ambiguous; waiting for more signal.".into()]);
    }
    let warnings = checks.iter().filter(|c| matches!(c.status, Status::Warn | Status::Fail)).count();
    let head = if warnings == 0 {
        format!("All checks clear, score {score}.")
    } else {
        format!("No dealbreakers and score {score} meets your {} clearance threshold; {warnings} warning(s) below.", rules.min_buy_score)
    };
    d(Action::Buy, 8, vec![head])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(id: &str, status: Status, hard: bool) -> CheckResult {
        CheckResult { id: id.into(), label: id.into(), status, points: 0, hard, detail: String::new(), evidence: vec![] }
    }

    fn clean() -> Vec<CheckResult> {
        vec![check("sellable", Status::Pass, false), check("top10", Status::Pass, false), check("lp_removal", Status::Pass, false)]
    }

    fn judged(scam: f64, imp: f64) -> TokenJudgments {
        TokenJudgments {
            scam_language: Some(scam),
            impersonation: Some(imp),
            own_project_links: Some(0.9),
            has_theme: Some(0.9),
            narrative: None,
            narrative_probabilities: None,
            cost_usd: None,
            latency_ms: 0,
        }
    }

    fn rules() -> Rules {
        Rules::default() // Balanced: buy at 75
    }

    #[test]
    fn row1_hard_fail_skips_even_with_perfect_score() {
        let mut c = clean();
        c.push(check("mint_authority", Status::Fail, true));
        let d = decide(&c, 100, Some(&judged(0.0, 0.0)), &rules());
        assert_eq!((d.action, d.row), (Action::Skip, 1));
    }

    #[test]
    fn row2_and_row3_language_skips() {
        assert_eq!(decide(&clean(), 100, Some(&judged(0.9, 0.0)), &rules()).row, 2);
        assert_eq!(decide(&clean(), 100, Some(&judged(0.1, 0.95)), &rules()).row, 3);
    }

    #[test]
    fn rows_4_and_5_score_bands() {
        assert_eq!(decide(&clean(), 40, None, &rules()).action, Action::Skip);
        let d = decide(&clean(), 70, None, &rules());
        assert_eq!((d.action, d.row), (Action::Watch, 5));
    }

    #[test]
    fn row6_missing_critical_evidence_watches() {
        let c = vec![check("sellable", Status::Unknown, false), check("top10", Status::Pass, false)];
        assert_eq!(decide(&c, 95, Some(&judged(0.0, 0.0)), &rules()).row, 6);
    }

    #[test]
    fn row7_unsettled_language_watches() {
        assert_eq!(decide(&clean(), 95, Some(&judged(0.5, 0.0)), &rules()).row, 7);
    }

    #[test]
    fn row8_all_clear_buys_and_unjudged_text_does_not_block() {
        assert_eq!(decide(&clean(), 90, Some(&judged(0.05, 0.05)), &rules()).action, Action::Buy);
        assert_eq!(decide(&clean(), 90, None, &rules()).action, Action::Buy);
    }
}
