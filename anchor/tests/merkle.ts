// Vett verdict Merkle tree, independent of the Rust implementation.
// Spec (shared with crates/vett-core/src/merkle.rs):
//   leaf  = sha256(0x00 || leaf_bytes)
//   node  = sha256(0x01 || min(a, b) || max(a, b))   (byte-wise order, so proofs need no left/right bits)
//   an odd node at the end of a level is carried up unchanged
//   leaf_bytes = "vett:v1|<verdict_id>|<mint>|<action>|<score>|<vetted_at_unix>"
import { createHash } from "crypto";

const sha256 = (...parts: Buffer[]) => createHash("sha256").update(Buffer.concat(parts)).digest();

export interface VerdictLeaf {
  id: number;
  mint: string;
  action: "buy" | "watch" | "skip";
  score: number;
  vettedAt: number;
}

export const leafBytes = (v: VerdictLeaf) => Buffer.from(`vett:v1|${v.id}|${v.mint}|${v.action}|${v.score}|${v.vettedAt}`, "utf8");

export const leafHash = (v: VerdictLeaf) => sha256(Buffer.from([0]), leafBytes(v));

export const nodeHash = (a: Buffer, b: Buffer) => (Buffer.compare(a, b) <= 0 ? sha256(Buffer.from([1]), a, b) : sha256(Buffer.from([1]), b, a));

export function root(leaves: Buffer[]): Buffer {
  if (leaves.length === 0) throw new Error("empty tree");
  let level = leaves;
  while (level.length > 1) {
    const next: Buffer[] = [];
    for (let i = 0; i < level.length; i += 2) next.push(i + 1 < level.length ? nodeHash(level[i], level[i + 1]) : level[i]);
    level = next;
  }
  return level[0];
}

export function proof(leaves: Buffer[], index: number): Buffer[] {
  const out: Buffer[] = [];
  let level = leaves;
  let i = index;
  while (level.length > 1) {
    const sibling = i % 2 === 0 ? i + 1 : i - 1;
    if (sibling < level.length) out.push(level[sibling]);
    const next: Buffer[] = [];
    for (let j = 0; j < level.length; j += 2) next.push(j + 1 < level.length ? nodeHash(level[j], level[j + 1]) : level[j]);
    level = next;
    i = Math.floor(i / 2);
  }
  return out;
}

export const verify = (leaf: Buffer, path: Buffer[], expectedRoot: Buffer) =>
  path.reduce((h, s) => nodeHash(h, s), leaf).equals(expectedRoot);
