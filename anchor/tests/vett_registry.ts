import * as anchor from "@anchor-lang/core";
import { Program } from "@anchor-lang/core";
import { expect } from "chai";
import { VettRegistry } from "../target/types/vett_registry";
import { VerdictLeaf, leafHash, proof, root, verify } from "./merkle";

const { PublicKey, Keypair, LAMPORTS_PER_SOL } = anchor.web3;
const BN = anchor.BN;

describe("vett_registry", () => {
  const provider = anchor.AnchorProvider.env();
  anchor.setProvider(provider);
  const program = anchor.workspace.vettRegistry as Program<VettRegistry>;
  const authority = provider.wallet.publicKey;

  const [registryPda] = PublicKey.findProgramAddressSync([Buffer.from("registry")], program.programId);
  const batchPda = (index: number) =>
    PublicKey.findProgramAddressSync(
      [Buffer.from("batch"), registryPda.toBuffer(), new BN(index).toArrayLike(Buffer, "le", 8)],
      program.programId
    )[0];

  const now = () => Math.floor(Date.now() / 1000);
  const verdicts: VerdictLeaf[] = [
    { id: 1, mint: "ARjzQgzTnX2K4MvBFpwDdgskJfSndXaF7VL2xmqPbVMY", action: "skip", score: 39, vettedAt: now() - 600 },
    { id: 2, mint: "3vqezjM6YwNXkVhJ3GuwoEtd6qvUv9R6MaqUzVVNYfTN", action: "watch", score: 89, vettedAt: now() - 540 },
    { id: 3, mint: "DHE2gPGR6EYTJyKVcsNHxX4SiAwki1ZwVT5g7kWhUNki", action: "buy", score: 100, vettedAt: now() - 480 },
    { id: 4, mint: "6j5CWcmbkZoewDHRdFESLitUguTwNU9teznx3E48pump", action: "skip", score: 77, vettedAt: now() - 420 },
    { id: 5, mint: "EKpQGSJtjMFqKZ9KQanSqYXRcF8fBopzLHYxdM65zcjm", action: "watch", score: 75, vettedAt: now() - 360 },
  ];
  const leaves = verdicts.map(leafHash);
  const batchRoot = root(leaves);

  const commit = (r: Buffer, count: number, fromTs: number, toTs: number, signer?: anchor.web3.Keypair) =>
    program.methods
      .commitBatch(Array.from(r), count, new BN(fromTs), new BN(toTs))
      .accountsPartial({ registry: registryPda, authority: signer ? signer.publicKey : authority })
      .signers(signer ? [signer] : [])
      .rpc();

  const fundedKeypair = async () => {
    const kp = Keypair.generate();
    const sig = await provider.connection.requestAirdrop(kp.publicKey, LAMPORTS_PER_SOL);
    await provider.connection.confirmTransaction(sig, "confirmed");
    return kp;
  };

  const expectError = async (p: Promise<unknown>, code: string) => {
    try {
      await p;
      expect.fail(`expected ${code}`);
    } catch (e: any) {
      const got = e?.error?.errorCode?.code ?? String(e);
      expect(got).to.contain(code);
    }
  };

  it("initializes the registry with the signer as authority", async () => {
    await program.methods.initialize().accountsPartial({ registry: registryPda }).rpc();
    const reg = await program.account.registry.fetch(registryPda);
    expect(reg.authority.toBase58()).to.equal(authority.toBase58());
    expect(reg.batchCount.toNumber()).to.equal(0);
    expect(reg.verdictCount.toNumber()).to.equal(0);
  });

  it("commits a batch root and stores it at index 0", async () => {
    await commit(batchRoot, verdicts.length, verdicts[0].vettedAt, verdicts[4].vettedAt);
    const batch = await program.account.batch.fetch(batchPda(0));
    expect(Buffer.from(batch.root).equals(batchRoot)).to.equal(true);
    expect(batch.index.toNumber()).to.equal(0);
    expect(batch.count).to.equal(5);
    expect(batch.slot.toNumber()).to.be.greaterThan(0);
    const reg = await program.account.registry.fetch(registryPda);
    expect(reg.batchCount.toNumber()).to.equal(1);
    expect(reg.verdictCount.toNumber()).to.equal(5);
  });

  it("proves a verdict against the onchain root, and rejects a tampered one", async () => {
    const batch = await program.account.batch.fetch(batchPda(0));
    const onchainRoot = Buffer.from(batch.root);
    for (let i = 0; i < leaves.length; i++) {
      expect(verify(leaves[i], proof(leaves, i), onchainRoot), `leaf ${i}`).to.equal(true);
    }
    // Claiming Vett said "buy" on a token it skipped must fail.
    const forged = leafHash({ ...verdicts[0], action: "buy" });
    expect(verify(forged, proof(leaves, 0), onchainRoot)).to.equal(false);
  });

  it("numbers the next batch 1", async () => {
    const r2 = root([leafHash({ id: 6, mint: verdicts[0].mint, action: "watch", score: 80, vettedAt: now() - 30 })]);
    await commit(r2, 1, now() - 30, now() - 30);
    const batch = await program.account.batch.fetch(batchPda(1));
    expect(batch.index.toNumber()).to.equal(1);
    expect((await program.account.registry.fetch(registryPda)).verdictCount.toNumber()).to.equal(6);
  });

  it("rejects commits from anyone but the authority", async () => {
    const intruder = await fundedKeypair();
    await expectError(commit(batchRoot, 1, now() - 10, now() - 10, intruder), "Unauthorized");
  });

  it("rejects empty, inverted and future batches", async () => {
    await expectError(commit(batchRoot, 0, now() - 10, now() - 10), "EmptyBatch");
    await expectError(commit(batchRoot, 1, now(), now() - 100), "BadRange");
    await expectError(commit(batchRoot, 1, now(), now() + 3600), "FutureBatch");
  });

  it("hands over authority, and the old key loses commit rights", async () => {
    const next = await fundedKeypair();
    await program.methods.setAuthority(next.publicKey).accountsPartial({ registry: registryPda }).rpc();
    await expectError(commit(batchRoot, 1, now() - 5, now() - 5), "Unauthorized");
    await commit(batchRoot, 1, now() - 5, now() - 5, next);
    // Hand it back so the provider wallet stays the authority.
    await program.methods
      .setAuthority(authority)
      .accountsPartial({ registry: registryPda, authority: next.publicKey })
      .signers([next])
      .rpc();
    expect((await program.account.registry.fetch(registryPda)).authority.toBase58()).to.equal(authority.toBase58());
  });
});
