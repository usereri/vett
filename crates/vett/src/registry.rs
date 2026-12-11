//! Client for the `vett_registry` Anchor program (devnet): commit verdict batches and
//! verify a verdict's Merkle proof against its onchain root.
//!
//! Instructions are built from the IDL discriminators (anchor/target/idl/vett_registry.json),
//! signed with the agent keypair, and sent through our JSON-RPC client.

use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::Serialize;
use serde_json::json;
use solana_sdk::hash::Hash;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signer, read_keypair_file};
use solana_sdk::transaction::Transaction;
use sqlx::Row;
use vett_core::merkle;
use vett_core::solana::SolanaRpc;
use vett_core::solana::rpc::CallOpts;

use crate::store::{Store, now};

pub const DEFAULT_PROGRAM_ID: &str = "8RCE1bZpvNC9jUa4aZra6c9SbjSuQxRac63SYvKYnpvz";
const SYSTEM_PROGRAM: &str = "11111111111111111111111111111111";

// Discriminators from the IDL.
const IX_INITIALIZE: [u8; 8] = [175, 175, 109, 31, 13, 152, 155, 237];
const IX_COMMIT_BATCH: [u8; 8] = [27, 234, 100, 224, 134, 31, 168, 142];
const ACC_REGISTRY: [u8; 8] = [47, 174, 110, 246, 184, 182, 252, 218];
const ACC_BATCH: [u8; 8] = [156, 194, 70, 44, 22, 88, 137, 44];

/// Max verdicts per batch (one leaf each; the root is fixed size, so this only bounds proof length).
const MAX_BATCH: i64 = 1_000;

pub struct Registry {
    pub program_id: Pubkey,
    pub agent: Keypair,
    pub rpc: SolanaRpc,
    pub cluster: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegistryState {
    pub authority: String,
    pub batch_count: u64,
    pub verdict_count: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchState {
    pub index: u64,
    pub root_hex: String,
    pub count: u32,
    pub from_ts: i64,
    pub to_ts: i64,
    pub committed_at: i64,
    pub slot: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Committed {
    pub batch_index: u64,
    pub count: usize,
    pub root_hex: String,
    pub batch_pda: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Proof {
    pub verdict_id: i64,
    pub mint: String,
    pub action: String,
    pub score: i64,
    pub vetted_at: i64,
    pub leaf_bytes: String,
    pub leaf_hex: String,
    pub proof_hex: Vec<String>,
    pub batch_index: i64,
    pub batch_pda: String,
    pub onchain_root_hex: String,
    pub committed_at: i64,
    pub tx_signature: Option<String>,
    pub explorer: String,
    pub valid: bool,
    /// The verdict was committed before it could be judged by its +1h outcome.
    pub committed_before_outcome_window: bool,
}

fn read_u64(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().expect("8 bytes"))
}
fn read_i64(d: &[u8], o: usize) -> i64 {
    i64::from_le_bytes(d[o..o + 8].try_into().expect("8 bytes"))
}

impl Registry {
    /// `VETT_AGENT_KEYPAIR` (default ~/.config/solana/id.json), `VETT_REGISTRY_PROGRAM_ID`,
    /// `SOLANA_DEVNET_RPC_URL`.
    pub fn from_env() -> Result<Self> {
        let path = std::env::var("VETT_AGENT_KEYPAIR").unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_default();
            format!("{home}/.config/solana/id.json")
        });
        let agent = read_keypair_file(&path).map_err(|e| anyhow!("reading agent keypair {path}: {e}"))?;
        let program_id = Pubkey::from_str(&std::env::var("VETT_REGISTRY_PROGRAM_ID").unwrap_or_else(|_| DEFAULT_PROGRAM_ID.into()))?;
        let url = std::env::var("SOLANA_DEVNET_RPC_URL").unwrap_or_else(|_| "https://api.devnet.solana.com".into());
        Ok(Self { program_id, agent, rpc: SolanaRpc::new(vec![url]), cluster: "devnet" })
    }

    pub fn registry_pda(&self) -> Pubkey {
        Pubkey::find_program_address(&[b"registry"], &self.program_id).0
    }

    pub fn batch_pda(&self, index: u64) -> Pubkey {
        Pubkey::find_program_address(&[b"batch", self.registry_pda().as_ref(), &index.to_le_bytes()], &self.program_id).0
    }

    pub fn explorer_account(&self, a: &str) -> String {
        format!("https://solscan.io/account/{a}?cluster={}", self.cluster)
    }

    pub fn explorer_tx(&self, sig: &str) -> String {
        format!("https://solscan.io/tx/{sig}?cluster={}", self.cluster)
    }

    async fn account_data(&self, address: &Pubkey) -> Result<Option<Vec<u8>>> {
        Ok(self.rpc.get_account_info(&address.to_string()).await?.map(|a| a.data))
    }

    pub async fn state(&self) -> Result<Option<RegistryState>> {
        let Some(d) = self.account_data(&self.registry_pda()).await? else { return Ok(None) };
        if d.len() < 8 + 32 + 8 + 8 || d[..8] != ACC_REGISTRY {
            bail!("registry account has unexpected data");
        }
        Ok(Some(RegistryState {
            authority: Pubkey::try_from(&d[8..40]).map_err(|_| anyhow!("bad authority"))?.to_string(),
            batch_count: read_u64(&d, 40),
            verdict_count: read_u64(&d, 48),
        }))
    }

    pub async fn batch(&self, index: u64) -> Result<Option<BatchState>> {
        let Some(d) = self.account_data(&self.batch_pda(index)).await? else { return Ok(None) };
        if d.len() < 8 + 32 + 8 + 32 + 4 + 8 * 4 || d[..8] != ACC_BATCH {
            bail!("batch account has unexpected data");
        }
        let root: [u8; 32] = d[48..80].try_into().expect("32 bytes");
        Ok(Some(BatchState {
            index: read_u64(&d, 40),
            root_hex: merkle::to_hex(&root),
            count: u32::from_le_bytes(d[80..84].try_into().expect("4 bytes")),
            from_ts: read_i64(&d, 84),
            to_ts: read_i64(&d, 92),
            committed_at: read_i64(&d, 100),
            slot: read_u64(&d, 108),
        }))
    }

    async fn send(&self, ix: Instruction) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct Bh {
            value: BhValue,
        }
        #[derive(serde::Deserialize)]
        struct BhValue {
            blockhash: String,
        }
        let no_cache = CallOpts { cache_ttl: None, ..CallOpts::default() };
        let bh: Bh = self.rpc.call("getLatestBlockhash", json!([{ "commitment": "confirmed" }]), no_cache).await?;
        let blockhash = Hash::from_str(&bh.value.blockhash).map_err(|e| anyhow!("blockhash: {e}"))?;
        let tx = Transaction::new_signed_with_payer(&[ix], Some(&self.agent.pubkey()), &[&self.agent], blockhash);
        let wire = base64::engine::general_purpose::STANDARD.encode(bincode::serialize(&tx)?);
        let sig: String = self
            .rpc
            .call(
                "sendTransaction",
                json!([wire, { "encoding": "base64", "preflightCommitment": "confirmed" }]),
                CallOpts { max_attempts: Some(1), ..no_cache },
            )
            .await
            .context("sendTransaction")?;

        // Wait for confirmation (~30 s max).
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let st: serde_json::Value = self.rpc.call("getSignatureStatuses", json!([[sig]]), no_cache).await?;
            let s = &st["value"][0];
            if !s.is_null() {
                if !s["err"].is_null() {
                    bail!("transaction {sig} failed: {}", s["err"]);
                }
                if matches!(s["confirmationStatus"].as_str(), Some("confirmed" | "finalized")) {
                    return Ok(sig);
                }
            }
        }
        bail!("transaction {sig} not confirmed in time")
    }

    pub async fn initialize(&self) -> Result<String> {
        let system = Pubkey::from_str(SYSTEM_PROGRAM)?;
        let ix = Instruction {
            program_id: self.program_id,
            accounts: vec![
                AccountMeta::new(self.agent.pubkey(), true),
                AccountMeta::new(self.registry_pda(), false),
                AccountMeta::new_readonly(system, false),
            ],
            data: IX_INITIALIZE.to_vec(),
        };
        self.send(ix).await
    }

    fn commit_ix(&self, index: u64, root: &merkle::Hash, count: u32, from_ts: i64, to_ts: i64) -> Result<Instruction> {
        let mut data = IX_COMMIT_BATCH.to_vec();
        data.extend_from_slice(root);
        data.extend_from_slice(&count.to_le_bytes());
        data.extend_from_slice(&from_ts.to_le_bytes());
        data.extend_from_slice(&to_ts.to_le_bytes());
        Ok(Instruction {
            program_id: self.program_id,
            accounts: vec![
                AccountMeta::new(self.registry_pda(), false),
                AccountMeta::new(self.batch_pda(index), false),
                AccountMeta::new(self.agent.pubkey(), true),
                AccountMeta::new_readonly(Pubkey::from_str(SYSTEM_PROGRAM)?, false),
            ],
            data,
        })
    }

    /// Commits all uncommitted verdicts (up to MAX_BATCH) as the next batch. None if nothing is pending.
    pub async fn commit_pending(&self, store: &Store) -> Result<Option<Committed>> {
        let rows = sqlx::query("SELECT id, mint, action, score, vetted_at FROM verdicts WHERE batch_index IS NULL ORDER BY id LIMIT ?")
            .bind(MAX_BATCH)
            .fetch_all(&store.pool)
            .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let state = self.state().await?.context("registry not initialized: run `vett registry init`")?;
        if state.authority != self.agent.pubkey().to_string() {
            bail!("agent key {} is not the registry authority ({})", self.agent.pubkey(), state.authority);
        }
        let index = state.batch_count;

        let mut ids = Vec::with_capacity(rows.len());
        let mut leaves = Vec::with_capacity(rows.len());
        let (mut from_ts, mut to_ts) = (i64::MAX, i64::MIN);
        for r in &rows {
            let (id, mint, action, score, at): (i64, String, String, i64, i64) =
                (r.get("id"), r.get("mint"), r.get("action"), r.get("score"), r.get("vetted_at"));
            leaves.push(merkle::leaf_hash(&merkle::leaf_bytes(id, &mint, &action, score, at)));
            ids.push(id);
            from_ts = from_ts.min(at);
            to_ts = to_ts.max(at);
        }
        let root = merkle::root(&leaves).expect("non-empty");
        let sig = self.send(self.commit_ix(index, &root, leaves.len() as u32, from_ts, to_ts)?).await?;
        let pda = self.batch_pda(index).to_string();

        let mut tx = store.pool.begin().await?;
        sqlx::query("INSERT INTO batches (batch_index, root_hex, count, from_ts, to_ts, batch_pda, tx_signature, cluster, committed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(index as i64)
            .bind(merkle::to_hex(&root))
            .bind(leaves.len() as i64)
            .bind(from_ts)
            .bind(to_ts)
            .bind(&pda)
            .bind(&sig)
            .bind(self.cluster)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        for (id, leaf) in ids.iter().zip(&leaves) {
            sqlx::query("UPDATE verdicts SET batch_index = ?, leaf_hash = ? WHERE id = ?")
                .bind(index as i64)
                .bind(merkle::to_hex(leaf))
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Some(Committed { batch_index: index, count: leaves.len(), root_hex: merkle::to_hex(&root), batch_pda: pda, signature: sig }))
    }

    /// Rebuilds a verdict's proof from the local store and checks it against the onchain root.
    pub async fn prove(&self, store: &Store, verdict_id: i64) -> Result<Proof> {
        let r = sqlx::query("SELECT mint, action, score, vetted_at, batch_index FROM verdicts WHERE id = ?")
            .bind(verdict_id)
            .fetch_optional(&store.pool)
            .await?
            .with_context(|| format!("no verdict {verdict_id}"))?;
        let (mint, action, score, vetted_at): (String, String, i64, i64) =
            (r.get("mint"), r.get("action"), r.get("score"), r.get("vetted_at"));
        let batch_index: i64 = r.get::<Option<i64>, _>("batch_index").context("verdict not committed yet")?;

        let rows = sqlx::query("SELECT id, mint, action, score, vetted_at FROM verdicts WHERE batch_index = ? ORDER BY id")
            .bind(batch_index)
            .fetch_all(&store.pool)
            .await?;
        let mut leaves = Vec::new();
        let mut pos = None;
        for (i, row) in rows.iter().enumerate() {
            let id: i64 = row.get("id");
            if id == verdict_id {
                pos = Some(i);
            }
            leaves.push(merkle::leaf_hash(&merkle::leaf_bytes(
                id,
                &row.get::<String, _>("mint"),
                &row.get::<String, _>("action"),
                row.get("score"),
                row.get("vetted_at"),
            )));
        }
        let pos = pos.expect("verdict is in its own batch");
        let path = merkle::proof(&leaves, pos);
        let leaf_bytes = merkle::leaf_bytes(verdict_id, &mint, &action, score, vetted_at);
        let leaf = merkle::leaf_hash(&leaf_bytes);

        let onchain = self.batch(batch_index as u64).await?.context("batch account not found onchain")?;
        let onchain_root = merkle::from_hex(&onchain.root_hex).expect("hex");
        let tx_signature: Option<String> = sqlx::query_scalar("SELECT tx_signature FROM batches WHERE batch_index = ?")
            .bind(batch_index)
            .fetch_optional(&store.pool)
            .await?;
        let pda = self.batch_pda(batch_index as u64).to_string();
        Ok(Proof {
            verdict_id,
            mint,
            action,
            score,
            vetted_at,
            leaf_bytes,
            leaf_hex: merkle::to_hex(&leaf),
            proof_hex: path.iter().map(merkle::to_hex).collect(),
            batch_index,
            explorer: self.explorer_account(&pda),
            batch_pda: pda,
            onchain_root_hex: onchain.root_hex,
            committed_at: onchain.committed_at,
            tx_signature,
            valid: merkle::verify(&leaf, &path, &onchain_root),
            committed_before_outcome_window: onchain.committed_at < vetted_at + 3600,
        })
    }
}
