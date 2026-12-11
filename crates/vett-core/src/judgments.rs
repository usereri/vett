//! Every Jev question Vett asks, in one place.
//!
//! Jev makes *judgments* that need an understanding of language (is this description
//! scam-like? does this name impersonate a known project?). Code makes the *decision*
//! (buy / watch / skip) from those judgments plus numeric facts. Arithmetic, thresholds
//! and policy never go to Jev.
//!
//! The state contains only what a person would look at to answer: name, symbol,
//! description, links and categories. Numbers stay out so they can't sway the judgments.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::coingecko::types::TokenInfoAttributes;
use crate::jev::{Decision, Question};

/// Noul thresholds: above `YES` reads as yes, below `NO` as no, between is unsettled.
pub const YES: f64 = 0.7;
pub const NO: f64 = 0.3;

#[derive(Debug, Clone, Serialize)]
pub struct TokenProfileState {
    pub name: Option<String>,
    pub symbol: Option<String>,
    pub description: Option<String>,
    pub websites: Vec<String>,
    pub twitter: Option<String>,
    pub telegram: Option<String>,
    pub launchpad_categories: Vec<String>,
}

impl TokenProfileState {
    pub fn from_info(info: &TokenInfoAttributes) -> Self {
        let trim = |s: &Option<String>| s.as_ref().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Self {
            name: trim(&info.name),
            symbol: trim(&info.symbol),
            description: trim(&info.description).map(|d| d.chars().take(1_500).collect()),
            websites: info.websites.clone(),
            twitter: trim(&info.twitter_handle).map(|h| format!("https://x.com/{h}")),
            telegram: trim(&info.telegram_handle).map(|h| format!("https://t.me/{h}")),
            launchpad_categories: info.categories.clone(),
        }
    }

    /// Nothing for Jev to judge: skip the call and treat every judgment as unknown.
    pub fn is_empty(&self) -> bool {
        self.description.is_none() && self.websites.is_empty() && self.twitter.is_none() && self.telegram.is_none()
    }
}

pub fn token_questions() -> BTreeMap<String, Question> {
    BTreeMap::from([
        (
            "scam_language".to_string(),
            Question::noul(
                "Does `description` promise profits or pressure the reader to buy quickly?",
                "It promises gains (\"100x\", \"guaranteed\", \"next moon\") or urges buying now (\"before listing\", \"last chance\").",
                "It describes the token, its theme or its community without promising returns or urging a fast purchase.",
            ),
        ),
        (
            "impersonation".to_string(),
            Question::noul(
                "Do `name` and `symbol` present this token as an established crypto project, company or public figure's official token?",
                "It uses a known brand or person as if it were their official token, e.g. \"Official Trump\", \"Jupiter V2\", \"OpenAI Token\".",
                "The name is original, or it references a meme or person as an obvious joke without claiming to be official.",
            ),
        ),
        (
            "own_project_links".to_string(),
            Question::noul(
                "Do `websites`, `twitter` and `telegram` point to pages run by this token's own project?",
                "At least one link is the project's own site, X account or Telegram group.",
                "The links point to someone else's post, a news article, a forum thread or a generic page, or there are none.",
            ),
        ),
        (
            "narrative".to_string(),
            Question::choice(
                "Which theme does this token's `name`, `symbol` and `description` belong to?",
                [
                    ("meme_animal", "A meme token built around an animal or character, like a dog, cat or frog."),
                    ("meme_culture", "A meme token built around an internet joke, phrase or trend."),
                    ("ai_agent", "A token tied to an AI agent, bot or AI product."),
                    ("celebrity_political", "A token themed on a celebrity, politician or news event."),
                    ("utility_defi", "A token for a protocol, app, game or DeFi product."),
                ],
            ),
        ),
        (
            "has_theme".to_string(),
            Question::noul(
                "Does the token have an identifiable theme from its `name`, `symbol` or `description`?",
                "A reader can tell what the token is about.",
                "The name and description are random characters, empty or give no hint of a theme.",
            ),
        ),
    ])
}

/// Tri-state reading of a Noul.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict3 {
    Yes,
    No,
    Unsettled,
    Unknown,
}

fn read(p: Option<f64>) -> Verdict3 {
    match p {
        Some(p) if p > YES => Verdict3::Yes,
        Some(p) if p < NO => Verdict3::No,
        Some(_) => Verdict3::Unsettled,
        None => Verdict3::Unknown,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TokenJudgments {
    pub scam_language: Option<f64>,
    pub impersonation: Option<f64>,
    pub own_project_links: Option<f64>,
    pub has_theme: Option<f64>,
    /// Top narrative, only when `has_theme` reads yes (the Choice always picks something).
    pub narrative: Option<String>,
    pub narrative_probabilities: Option<std::collections::HashMap<String, f64>>,
    pub cost_usd: Option<f64>,
    pub latency_ms: u128,
}

impl TokenJudgments {
    pub fn from_decision(d: &Decision) -> Self {
        let noul = |k: &str| d.answers.get(k).and_then(|a| a.noul);
        let has_theme = noul("has_theme");
        let narrative = d.answers.get("narrative");
        Self {
            scam_language: noul("scam_language"),
            impersonation: noul("impersonation"),
            own_project_links: noul("own_project_links"),
            has_theme,
            narrative: if read(has_theme) == Verdict3::Yes { narrative.and_then(|a| a.choice.clone()) } else { None },
            narrative_probabilities: narrative.and_then(|a| a.probabilities.clone()),
            cost_usd: d.cost_usd,
            latency_ms: d.latency.as_millis(),
        }
    }

    pub fn scam_language(&self) -> Verdict3 {
        read(self.scam_language)
    }
    pub fn impersonation(&self) -> Verdict3 {
        read(self.impersonation)
    }
    pub fn own_project_links(&self) -> Verdict3 {
        read(self.own_project_links)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noul_reading_has_an_unsettled_band() {
        assert_eq!(read(Some(0.9)), Verdict3::Yes);
        assert_eq!(read(Some(0.1)), Verdict3::No);
        assert_eq!(read(Some(0.5)), Verdict3::Unsettled);
        assert_eq!(read(None), Verdict3::Unknown);
    }

    #[test]
    fn every_question_serializes() {
        let q = serde_json::to_value(token_questions()).unwrap();
        assert_eq!(q.as_object().unwrap().len(), 5);
        assert_eq!(q["narrative"]["type"], "choice");
        assert!(q["scam_language"]["criteria"]["true"].as_str().is_some());
    }
}
