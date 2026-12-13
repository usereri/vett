//! Agent wallet keys at rest: AES-256-GCM under a master key from `VETT_MASTER_KEY`.
//!
//! Stored as `nonce (12 bytes) || ciphertext`. The associated data binds each ciphertext to its
//! chat and public key, so a row copied onto another chat or wallet fails to decrypt.
//! The plaintext secret only exists in memory while a transaction is being signed.

use aes_gcm::aead::{Aead, KeyInit, OsRng, Payload, rand_core::RngCore};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use solana_sdk::signature::{Keypair, Signer};

pub struct MasterKey(Aes256Gcm);

impl MasterKey {
    /// `VETT_MASTER_KEY`: 32 random bytes, base64. Generate with `vett autopilot keygen`.
    pub fn from_env() -> Result<Self> {
        let b64 = std::env::var("VETT_MASTER_KEY").context("VETT_MASTER_KEY is not set (run `vett autopilot keygen`)")?;
        Self::from_base64(b64.trim())
    }

    pub fn from_base64(b64: &str) -> Result<Self> {
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64).context("VETT_MASTER_KEY is not valid base64")?;
        if bytes.len() != 32 {
            bail!("VETT_MASTER_KEY must be 32 bytes, got {}", bytes.len());
        }
        Ok(Self(Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&bytes))))
    }

    pub fn generate_base64() -> String {
        let mut k = [0u8; 32];
        OsRng.fill_bytes(&mut k);
        base64::engine::general_purpose::STANDARD.encode(k)
    }

    pub fn seal(&self, chat_id: i64, kp: &Keypair) -> Result<Vec<u8>> {
        let mut nonce = [0u8; 12];
        OsRng.fill_bytes(&mut nonce);
        let aad = aad(chat_id, &kp.pubkey().to_string());
        let secret = kp.to_bytes();
        let ct = self
            .0
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: &secret, aad: aad.as_bytes() })
            .map_err(|_| anyhow!("encrypting agent key"))?;
        Ok([nonce.as_slice(), &ct].concat())
    }

    pub fn open(&self, chat_id: i64, pubkey: &str, sealed: &[u8]) -> Result<Keypair> {
        if sealed.len() < 12 + 16 {
            bail!("sealed agent key too short");
        }
        let (nonce, ct) = sealed.split_at(12);
        let aad = aad(chat_id, pubkey);
        let secret = self
            .0
            .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad: aad.as_bytes() })
            .map_err(|_| anyhow!("agent key does not decrypt (wrong VETT_MASTER_KEY or tampered row)"))?;
        let kp = Keypair::try_from(secret.as_slice()).map_err(|e| anyhow!("agent key bytes: {e}"))?;
        if kp.pubkey().to_string() != pubkey {
            bail!("agent key does not match its public key");
        }
        Ok(kp)
    }
}

fn aad(chat_id: i64, pubkey: &str) -> String {
    format!("vett-agent-wallet:{chat_id}:{pubkey}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_binding() {
        let mk = MasterKey::from_base64(&MasterKey::generate_base64()).unwrap();
        let kp = Keypair::new();
        let pk = kp.pubkey().to_string();
        let sealed = mk.seal(7, &kp).unwrap();
        assert!(!sealed.windows(32).any(|w| w == &kp.to_bytes()[..32]), "secret must not appear in plaintext");
        assert_eq!(mk.open(7, &pk, &sealed).unwrap().pubkey(), kp.pubkey());
        assert!(mk.open(8, &pk, &sealed).is_err(), "bound to its chat");
        let other = MasterKey::from_base64(&MasterKey::generate_base64()).unwrap();
        assert!(other.open(7, &pk, &sealed).is_err(), "bound to the master key");
        let mut bad = sealed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(mk.open(7, &pk, &bad).is_err(), "tamper-evident");
    }
}
