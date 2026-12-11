//! Jev (TypeSafe AI "System One") decision model client.
//!
//! Request: `{ model, state, questions }`. Question types:
//! - `choice`: `criteria` = `{ option: description }`
//! - `score`: `criteria` = ordered list of 2..10 level descriptions
//! - `noul`: yes/no, answered with a probability
//!
//! Reached through OpenRouter (`OPENROUTER_API_KEY`, model `typesafe/jev-1.13`) or
//! TypeSafe directly (`JEV_API_KEY`). Both serve the same `/systemone` request shape.
//! Live response (verified 11 Dec 2026): `answers.<id>` = `{ type, noul }` or
//! `{ type, choice, probabilities, confidence }`, plus `usage.cost` in USD.
//!
//! Jev makes judgments; code makes decisions. Question wording lives in [`crate::judgments`].

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Question {
    Choice {
        instructions: String,
        criteria: BTreeMap<String, String>,
    },
    Score {
        instructions: String,
        criteria: Vec<String>,
    },
    Noul {
        instructions: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        criteria: Option<NoulCriteria>,
    },
}

/// What a yes and a no mean, each as a concrete situation.
#[derive(Debug, Clone, Serialize)]
pub struct NoulCriteria {
    #[serde(rename = "true")]
    pub yes: String,
    #[serde(rename = "false")]
    pub no: String,
}

impl Question {
    pub fn noul(instructions: impl Into<String>, yes: impl Into<String>, no: impl Into<String>) -> Self {
        Question::Noul { instructions: instructions.into(), criteria: Some(NoulCriteria { yes: yes.into(), no: no.into() }) }
    }
    pub fn choice<const N: usize>(instructions: impl Into<String>, options: [(&str, &str); N]) -> Self {
        Question::Choice {
            instructions: instructions.into(),
            criteria: options.into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Answer {
    /// choice: picked option.
    pub choice: Option<String>,
    /// score: fractional level index.
    pub score: Option<f64>,
    /// noul: probability of yes.
    pub noul: Option<f64>,
    pub probabilities: Option<HashMap<String, f64>>,
    pub confidence: Option<f64>,
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub answers: HashMap<String, Answer>,
    pub usage: Option<Value>,
    /// USD cost reported by OpenRouter, when present.
    pub cost_usd: Option<f64>,
    pub model: Option<String>,
    pub latency: Duration,
    pub raw: Value,
}

#[derive(Debug, thiserror::Error)]
pub enum JevError {
    #[error("Jev HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("Jev request failed: {0}")]
    Network(#[from] reqwest::Error),
}

pub const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1/systemone";
pub const OPENROUTER_MODEL: &str = "typesafe/jev-1.13";
pub const TYPESAFE_URL: &str = "https://api.typesafe.ai/v1/systemone";
pub const TYPESAFE_MODEL: &str = "jev-latest";

pub struct Jev {
    url: String,
    model: String,
    api_key: String,
    http: reqwest::Client,
}

impl Jev {
    pub fn new(api_key: String, url: Option<String>, model: Option<String>) -> Self {
        Self {
            url: url.unwrap_or_else(|| TYPESAFE_URL.into()),
            model: model.unwrap_or_else(|| TYPESAFE_MODEL.into()),
            api_key,
            http: reqwest::Client::builder().timeout(Duration::from_secs(10)).build().expect("reqwest client"),
        }
    }

    /// Prefers OpenRouter (`OPENROUTER_API_KEY`; `JEV_OPENROUTER_MODEL` overrides the model),
    /// else TypeSafe direct (`JEV_API_KEY`; `JEV_API_URL` / `JEV_MODEL` override).
    /// None when neither key is set.
    pub fn from_env() -> Option<Self> {
        let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        if let Some(key) = env("OPENROUTER_API_KEY") {
            let model = env("JEV_OPENROUTER_MODEL").unwrap_or(OPENROUTER_MODEL.into());
            return Some(Self::new(key, Some(OPENROUTER_URL.into()), Some(model)));
        }
        Some(Self::new(env("JEV_API_KEY")?, env("JEV_API_URL"), env("JEV_MODEL")))
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub async fn decide(&self, state: &impl Serialize, questions: &BTreeMap<String, Question>) -> Result<Decision, JevError> {
        let t0 = Instant::now();
        let res = self
            .http
            .post(&self.url)
            .bearer_auth(&self.api_key)
            .json(&serde_json::json!({ "model": self.model, "state": state, "questions": questions }))
            .send()
            .await?;
        let latency = t0.elapsed();
        if !res.status().is_success() {
            let status = res.status().as_u16();
            let body = res.text().await.unwrap_or_default().chars().take(300).collect();
            return Err(JevError::Http { status, body });
        }
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            answers: HashMap<String, Value>,
            usage: Option<Value>,
            model: Option<String>,
        }
        let raw: Value = res.json().await?;
        let parsed: Raw = serde_json::from_value(raw.clone()).unwrap_or(Raw { answers: HashMap::new(), usage: None, model: None });
        let cost_usd = parsed.usage.as_ref().and_then(|u| u.get("cost")).and_then(Value::as_f64);
        let answers = parsed.answers.into_iter().map(|(k, v)| (k, normalize(v))).collect();
        Ok(Decision { answers, usage: parsed.usage, cost_usd, model: parsed.model, latency, raw })
    }
}

fn normalize(v: Value) -> Answer {
    let probs = ["probabilities", "probs", "distribution"]
        .iter()
        .find_map(|k| v.get(*k))
        .and_then(|p| serde_json::from_value::<HashMap<String, f64>>(p.clone()).ok());
    Answer {
        choice: v.get("choice").and_then(Value::as_str).map(str::to_string),
        score: v.get("score").and_then(Value::as_f64),
        noul: v.get("noul").and_then(Value::as_f64),
        probabilities: probs,
        confidence: v.get("confidence").and_then(Value::as_f64),
        raw: v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_serialize_with_type_tag() {
        let q = Question::Noul { instructions: "ok?".into(), criteria: None };
        assert_eq!(serde_json::to_value(&q).unwrap(), serde_json::json!({ "type": "noul", "instructions": "ok?" }));
    }

    #[test]
    fn noul_criteria_use_true_false_keys() {
        let q = Question::noul("ok?", "yes case", "no case");
        assert_eq!(serde_json::to_value(&q).unwrap()["criteria"], serde_json::json!({ "true": "yes case", "false": "no case" }));
    }

    #[test]
    fn normalizes_live_openrouter_shape() {
        // Shape returned by OpenRouter /api/v1/systemone on 11 Dec 2026.
        let a = normalize(
            serde_json::json!({ "type": "choice", "choice": "meme_coin", "probabilities": { "meme_coin": 0.77, "utility_token": 0, "unclear": 0.23 }, "confidence": 0.66 }),
        );
        assert_eq!(a.choice.as_deref(), Some("meme_coin"));
        let n = normalize(serde_json::json!({ "type": "noul", "noul": 0.99 }));
        assert_eq!(n.noul, Some(0.99));
    }

    #[test]
    fn normalizes_answer_variants() {
        let a = normalize(serde_json::json!({ "choice": "buy", "probabilities": { "buy": 0.9, "skip": 0.1 }, "confidence": 0.8 }));
        assert_eq!(a.choice.as_deref(), Some("buy"));
        assert_eq!(a.probabilities.unwrap()["buy"], 0.9);
        assert_eq!(a.confidence, Some(0.8));
    }
}
