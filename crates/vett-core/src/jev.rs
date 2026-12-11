//! Jev (TypeSafe AI "System One") decision model client.
//!
//! Request: `{ model, state, questions }`. Question types:
//! - `choice`: `criteria` = `{ option: description }`
//! - `score`: `criteria` = ordered list of 2..10 level descriptions
//! - `noul`: yes/no, answered with a probability
//!
//! The exact response field names for per-option probabilities get confirmed by
//! `vett spike jev`; until then the normalizer accepts the likely variants.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Question {
    Choice { instructions: String, criteria: BTreeMap<String, String> },
    Score { instructions: String, criteria: Vec<String> },
    Noul { instructions: String },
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

pub struct Jev {
    url: String,
    model: String,
    api_key: String,
    http: reqwest::Client,
}

impl Jev {
    pub fn new(api_key: String, url: Option<String>, model: Option<String>) -> Self {
        Self {
            url: url.unwrap_or_else(|| "https://api.typesafe.ai/v1/systemone".into()),
            model: model.unwrap_or_else(|| "jev-latest".into()),
            api_key,
            http: reqwest::Client::builder().timeout(Duration::from_secs(10)).build().expect("reqwest client"),
        }
    }

    /// `JEV_API_KEY` (required), `JEV_API_URL`, `JEV_MODEL`. None when no key is set.
    pub fn from_env() -> Option<Self> {
        let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Some(Self::new(env("JEV_API_KEY")?, env("JEV_API_URL"), env("JEV_MODEL")))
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
        }
        let raw: Value = res.json().await?;
        let parsed: Raw = serde_json::from_value(raw.clone()).unwrap_or(Raw { answers: HashMap::new(), usage: None });
        let answers = parsed.answers.into_iter().map(|(k, v)| (k, normalize(v))).collect();
        Ok(Decision { answers, usage: parsed.usage, latency, raw })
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
        let q = Question::Noul { instructions: "ok?".into() };
        assert_eq!(serde_json::to_value(&q).unwrap(), serde_json::json!({ "type": "noul", "instructions": "ok?" }));
    }

    #[test]
    fn normalizes_answer_variants() {
        let a = normalize(serde_json::json!({ "choice": "buy", "probabilities": { "buy": 0.9, "skip": 0.1 }, "confidence": 0.8 }));
        assert_eq!(a.choice.as_deref(), Some("buy"));
        assert_eq!(a.probabilities.unwrap()["buy"], 0.9);
        assert_eq!(a.confidence, Some(0.8));
    }
}
