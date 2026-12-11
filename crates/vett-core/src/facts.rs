//! Facts are the backbone of "every figure links to the data behind it".
//!
//! Every number Vett shows (memo, alert, brief, check) is a [`Fact`] with a
//! stable id (`f1`, `f2`, ...) and a [`Source`] saying where it came from and
//! linking a human to it. Text writers cite facts by id; renderers turn the ids
//! into links.

use std::collections::HashMap;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Coingecko,
    Rpc,
    Jupiter,
    Jev,
    Derived,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Source {
    pub kind: SourceKind,
    /// Short human label, e.g. "GeckoTerminal token info".
    pub label: String,
    /// Link a human can open to see the data (GeckoTerminal page, Solscan, ...).
    pub url: String,
    /// API endpoint (path + query, never a key) that produced the value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// RFC 3339 timestamp of the fetch.
    pub fetched_at: String,
}

impl Source {
    pub fn new(kind: SourceKind, label: impl Into<String>, url: impl Into<String>) -> Self {
        Self { kind, label: label.into(), url: url.into(), endpoint: None, fetched_at: now_iso() }
    }

    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    pub fn fetched_at(mut self, at: impl Into<String>) -> Self {
        self.fetched_at = at.into();
        self
    }

    /// Same source, different human link (e.g. point at the authority account).
    pub fn with_url(&self, url: impl Into<String>) -> Self {
        Self { url: url.into(), ..self.clone() }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    Usd,
    Pct,
    Count,
    Seconds,
    Sol,
    Score,
    Bool,
    Text,
    Address,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Fact {
    pub id: String,
    /// Semantic key, e.g. `pool.reserve_usd` or `mint.mint_authority`.
    pub key: String,
    pub value: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    pub source: Source,
}

/// Ordered set of facts. Serializes as a plain array.
#[derive(Debug, Default, Clone, Serialize)]
#[serde(transparent)]
pub struct FactSet {
    facts: Vec<Fact>,
    #[serde(skip)]
    by_key: HashMap<String, usize>,
}

impl FactSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a fact. Re-adding a key replaces the value and source but keeps the id.
    pub fn add(&mut self, key: impl Into<String>, value: impl Serialize, source: Source, unit: Option<Unit>) -> &Fact {
        let key = key.into();
        let value = serde_json::to_value(value).unwrap_or(serde_json::Value::Null);
        match self.by_key.get(&key) {
            Some(&i) => {
                let f = &mut self.facts[i];
                f.value = value;
                f.source = source;
                f.unit = unit;
                &self.facts[i]
            }
            None => {
                let id = format!("f{}", self.facts.len() + 1);
                self.by_key.insert(key.clone(), self.facts.len());
                self.facts.push(Fact { id, key, value, unit, source });
                self.facts.last().expect("just pushed")
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Fact> {
        self.by_key.get(key).map(|&i| &self.facts[i])
    }

    pub fn value<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.get(key).and_then(|f| serde_json::from_value(f.value.clone()).ok())
    }

    pub fn by_id(&self, id: &str) -> Option<&Fact> {
        self.facts.iter().find(|f| f.id == id)
    }

    pub fn all(&self) -> &[Fact] {
        &self.facts
    }

    pub fn len(&self) -> usize {
        self.facts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.facts.is_empty()
    }
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Human-facing links.
pub mod links {
    pub fn gt_pool(network: &str, pool: &str) -> String {
        format!("https://www.geckoterminal.com/{network}/pools/{pool}")
    }
    pub fn gt_token(network: &str, token: &str) -> String {
        format!("https://www.geckoterminal.com/{network}/tokens/{token}")
    }
    pub fn cg_coin(coin_id: &str) -> String {
        format!("https://www.coingecko.com/en/coins/{coin_id}")
    }
    pub fn solscan_token(mint: &str) -> String {
        format!("https://solscan.io/token/{mint}")
    }
    pub fn solscan_account(address: &str) -> String {
        format!("https://solscan.io/account/{address}")
    }
    pub fn solscan_tx(sig: &str, devnet: bool) -> String {
        if devnet { format!("https://solscan.io/tx/{sig}?cluster=devnet") } else { format!("https://solscan.io/tx/{sig}") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_per_key() {
        let mut fs = FactSet::new();
        let src = Source::new(SourceKind::Derived, "test", "https://example.com");
        assert_eq!(fs.add("a", 1, src.clone(), None).id, "f1");
        assert_eq!(fs.add("b", 2, src.clone(), None).id, "f2");
        assert_eq!(fs.add("a", 3, src, Some(Unit::Count)).id, "f1");
        assert_eq!(fs.value::<i64>("a"), Some(3));
        assert_eq!(fs.len(), 2);
        let json = serde_json::to_value(&fs).unwrap();
        assert!(json.is_array());
    }
}
