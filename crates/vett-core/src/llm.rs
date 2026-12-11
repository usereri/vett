//! Text model client (OpenRouter chat completions). Used only where a person reads prose:
//! DD memos and the daily brief. Alerts are templated from facts and Jev judgments.
//!
//! Default model: `deepseek/deepseek-v4.1-flash` (set `LLM_MODEL` to swap, e.g.
//! `anthropic/claude-haiku-5.5`). Reasoning is disabled: these are short grounded
//! write-ups, and reasoning tokens would eat the output budget.

use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

pub const DEFAULT_MODEL: &str = "deepseek/deepseek-v4.1-flash";
const URL: &str = "https://openrouter.ai/api/v1/chat/completions";

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("LLM HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("LLM request failed: {0}")]
    Network(#[from] reqwest::Error),
    #[error("LLM returned no text")]
    Empty,
}

#[derive(Debug, Clone)]
pub struct Completion {
    pub text: String,
    pub model: String,
    pub cost_usd: Option<f64>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub latency: Duration,
}

pub struct Llm {
    api_key: String,
    model: String,
    http: reqwest::Client,
}

impl Llm {
    pub fn new(api_key: String, model: Option<String>) -> Self {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(60)).build().expect("reqwest client");
        Self { api_key, model: model.unwrap_or_else(|| DEFAULT_MODEL.into()), http }
    }

    /// None when `OPENROUTER_API_KEY` is missing or `LLM_MODE=rules` (template fallback, free).
    pub fn from_env() -> Option<Self> {
        let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        if env("LLM_MODE").as_deref() == Some("rules") {
            return None;
        }
        Some(Self::new(env("OPENROUTER_API_KEY")?, env("LLM_MODEL")))
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub async fn complete(&self, system: &str, user: &str, max_tokens: u32) -> Result<Completion, LlmError> {
        let t0 = Instant::now();
        let res = self
            .http
            .post(URL)
            .bearer_auth(&self.api_key)
            .json(&json!({
                "model": self.model,
                "max_tokens": max_tokens,
                "temperature": 0.2,
                "reasoning": { "enabled": false },
                "messages": [ { "role": "system", "content": system }, { "role": "user", "content": user } ],
            }))
            .send()
            .await?;
        let latency = t0.elapsed();
        if !res.status().is_success() {
            let status = res.status().as_u16();
            let body = res.text().await.unwrap_or_default().chars().take(300).collect();
            return Err(LlmError::Http { status, body });
        }
        #[derive(Deserialize)]
        struct Msg {
            content: Option<String>,
        }
        #[derive(Deserialize)]
        struct Choice {
            message: Msg,
        }
        #[derive(Deserialize, Default)]
        struct Usage {
            cost: Option<f64>,
            prompt_tokens: Option<u64>,
            completion_tokens: Option<u64>,
        }
        #[derive(Deserialize)]
        struct Resp {
            model: Option<String>,
            choices: Vec<Choice>,
            #[serde(default)]
            usage: Option<Usage>,
        }
        let r: Resp = res.json().await?;
        let text = r.choices.into_iter().next().and_then(|c| c.message.content).map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        let usage = r.usage.unwrap_or_default();
        Ok(Completion {
            text: text.ok_or(LlmError::Empty)?,
            model: r.model.unwrap_or_else(|| self.model.clone()),
            cost_usd: usage.cost,
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            latency,
        })
    }
}
