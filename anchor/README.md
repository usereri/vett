# vett_registry (Anchor)

An append-only, onchain log of Vett's verdicts. Every few minutes the Vett agent commits the
Merkle root of its latest verdicts as a `Batch` account. Each root is written before the
outcomes are known, so anyone can later prove what Vett said about a token, and when.

- Program id (devnet): `8RCE1bZpvNC9jUa4aZra6c9SbjSuQxRac63SYvKYnpvz`
- Accounts: `Registry` PDA `["registry"]` (authority, batch count, verdict count);
  `Batch` PDA `["batch", registry, index_le_u64]` (root, count, time range, commit time, slot).
- Instructions: `initialize`, `commit_batch(root, count, from_ts, to_ts)` (authority only),
  `set_authority(new_authority)`.

## Merkle spec (shared with `crates/vett-core/src/merkle.rs` and `tests/merkle.ts`)

```
leaf_bytes = "vett:v1|<verdict_id>|<mint>|<action>|<score>|<vetted_at_unix>"
leaf       = sha256(0x00 || leaf_bytes)
node       = sha256(0x01 || min(a, b) || max(a, b))   // byte order; proofs need no direction bits
odd node at the end of a level is carried up unchanged
```

## Test (TypeScript, local validator)

```bash
pnpm install
anchor test
```

## Deploy to devnet

Devnet only accepts SBPF v3 programs, so deploy with platform-tools v1.58+ and an Agave 4.4+ CLI:

```bash
SOLANA_CLI=/path/to/agave-4.4/bin/solana ./scripts/deploy-devnet.sh
```
