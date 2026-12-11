//! Verdict Merkle tree committed to the `vett_registry` program.
//!
//! Spec (identical in `anchor/tests/merkle.ts`):
//! - `leaf_bytes = "vett:v1|<verdict_id>|<mint>|<action>|<score>|<vetted_at_unix>"`
//! - `leaf = sha256(0x00 || leaf_bytes)`
//! - `node = sha256(0x01 || min(a, b) || max(a, b))` (byte order, so proofs carry no direction bits)
//! - an odd node at the end of a level is carried up unchanged

use sha2::{Digest, Sha256};

pub type Hash = [u8; 32];

pub fn leaf_bytes(verdict_id: i64, mint: &str, action: &str, score: i64, vetted_at: i64) -> String {
    format!("vett:v1|{verdict_id}|{mint}|{action}|{score}|{vetted_at}")
}

pub fn leaf_hash(leaf_bytes: &str) -> Hash {
    let mut h = Sha256::new();
    h.update([0u8]);
    h.update(leaf_bytes.as_bytes());
    h.finalize().into()
}

pub fn node_hash(a: &Hash, b: &Hash) -> Hash {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let mut h = Sha256::new();
    h.update([1u8]);
    h.update(lo);
    h.update(hi);
    h.finalize().into()
}

fn next_level(level: &[Hash]) -> Vec<Hash> {
    level.chunks(2).map(|c| if c.len() == 2 { node_hash(&c[0], &c[1]) } else { c[0] }).collect()
}

pub fn root(leaves: &[Hash]) -> Option<Hash> {
    if leaves.is_empty() {
        return None;
    }
    let mut level = leaves.to_vec();
    while level.len() > 1 {
        level = next_level(&level);
    }
    Some(level[0])
}

pub fn proof(leaves: &[Hash], index: usize) -> Vec<Hash> {
    let mut out = Vec::new();
    let mut level = leaves.to_vec();
    let mut i = index;
    while level.len() > 1 {
        let sibling = if i.is_multiple_of(2) { i + 1 } else { i - 1 };
        if sibling < level.len() {
            out.push(level[sibling]);
        }
        level = next_level(&level);
        i /= 2;
    }
    out
}

pub fn verify(leaf: &Hash, path: &[Hash], expected_root: &Hash) -> bool {
    path.iter().fold(*leaf, |h, s| node_hash(&h, s)) == *expected_root
}

pub fn to_hex(h: &Hash) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(s: &str) -> Option<Hash> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaves() -> Vec<Hash> {
        [(1, "MintA", "skip", 39, 1796900000), (2, "MintB", "watch", 89, 1796900060), (3, "MintC", "buy", 100, 1796900120)]
            .iter()
            .map(|&(id, m, a, s, t)| leaf_hash(&leaf_bytes(id, m, a, s, t)))
            .collect()
    }

    #[test]
    fn matches_typescript_vector() {
        // Computed by anchor/tests/merkle.ts for the same three verdicts.
        let l = leaves();
        assert_eq!(to_hex(&l[0]), "e2dc3bbcb4239ce4d1ec9ce0ea79cb2ea3a55f6029af47279e5952c92e9e770f");
        assert_eq!(to_hex(&root(&l).unwrap()), "92b583b1eef45a3dee0213775cdf300e3f2afa44a91ece4d9dc88929f5cb800e");
        assert_eq!(
            proof(&l, 2).iter().map(to_hex).collect::<Vec<_>>(),
            vec!["60a6edf57afe2f3e31850d9cf9141c93d6386ee5994f71143fa86e00cc6cbe48"]
        );
    }

    #[test]
    fn every_leaf_proves_and_forgeries_fail() {
        for n in 1..=9 {
            let l: Vec<Hash> = (0..n).map(|i| leaf_hash(&leaf_bytes(i, "M", "watch", 50, 1))).collect();
            let r = root(&l).unwrap();
            for i in 0..n as usize {
                assert!(verify(&l[i], &proof(&l, i), &r), "n={n} i={i}");
            }
            let forged = leaf_hash(&leaf_bytes(0, "M", "buy", 50, 1));
            assert!(!verify(&forged, &proof(&l, 0), &r));
        }
    }

    #[test]
    fn hex_roundtrip() {
        let h = leaves()[1];
        assert_eq!(from_hex(&to_hex(&h)), Some(h));
    }
}
