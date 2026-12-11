//! CoinGecko WebSocket: `OnchainNewToken` (G4) stream for Solana, with reconnects.
//!
//! Protocol: connect → `subscribe` to the channel → `message` with `set_filter`.
//! The server pings every 10 s; tungstenite answers pongs while we read.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const URL: &str = "wss://stream.coingecko.com/v1";
const CHANNEL: &str = r#"{"channel":"OnchainNewToken"}"#;

#[derive(Debug, Clone, Deserialize)]
pub struct NewTokenEvent {
    /// launchpad_new | launchpad_graduated | dex_new
    #[serde(rename = "ty")]
    pub event_type: String,
    #[serde(rename = "n")]
    pub network: String,
    #[serde(rename = "ta")]
    pub token: String,
    #[serde(rename = "tn")]
    pub name: Option<String>,
    #[serde(rename = "tsy")]
    pub symbol: Option<String>,
    #[serde(rename = "pa")]
    pub pool: Option<String>,
    #[serde(rename = "t")]
    pub timestamp: i64,
}

/// Runs forever: streams events into `tx`, reconnecting with exponential backoff.
pub async fn run_new_tokens(api_key: String, network: String, event_types: Vec<String>, tx: mpsc::Sender<NewTokenEvent>) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match stream_once(&api_key, &network, &event_types, &tx).await {
            Ok(()) => tracing::warn!("new-token stream closed, reconnecting"),
            Err(e) => tracing::warn!(error = %e, "new-token stream error, reconnecting in {:?}", backoff),
        }
        if tx.is_closed() {
            return;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

async fn stream_once(api_key: &str, network: &str, event_types: &[String], tx: &mpsc::Sender<NewTokenEvent>) -> Result<()> {
    let mut req = URL.into_client_request()?;
    req.headers_mut().insert("x-cg-pro-api-key", api_key.parse().context("bad api key header")?);
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.context("connecting")?;

    let subscribe = serde_json::json!({ "command": "subscribe", "identifier": CHANNEL });
    ws.send(Message::text(subscribe.to_string())).await?;
    let filter = serde_json::json!({ "network_ids": [network], "event_types": event_types, "action": "set_filter" });
    let set_filter = serde_json::json!({ "command": "message", "identifier": CHANNEL, "data": filter.to_string() });
    ws.send(Message::text(set_filter.to_string())).await?;
    tracing::info!(%network, ?event_types, "subscribed to OnchainNewToken");

    while let Some(msg) = ws.next().await {
        let text = match msg? {
            Message::Text(t) => t,
            Message::Close(f) => bail!("server closed: {f:?}"),
            _ => continue,
        };
        let v: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("c").and_then(|c| c.as_str()) == Some("G4") {
            match serde_json::from_value::<NewTokenEvent>(v) {
                Ok(ev) => {
                    if tx.send(ev).await.is_err() {
                        return Ok(());
                    }
                }
                Err(e) => tracing::debug!(error = %e, "unparsed G4 event"),
            }
        } else if let Some(code) = v.get("code").and_then(|c| c.as_i64()) {
            // 3000 connected, 2000 subscription ok; anything in the 4xxx range is an error.
            if code >= 4000 {
                bail!("stream error {code}: {}", v.get("message").and_then(|m| m.as_str()).unwrap_or(""));
            }
            tracing::debug!(code, msg = ?v.get("message"), "stream status");
        }
    }
    Ok(())
}
