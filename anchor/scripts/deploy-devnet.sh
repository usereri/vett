#!/usr/bin/env bash
# Build vett_registry for SBPF v3 and deploy it to devnet.
#
# Why not `anchor deploy`: devnet (Agave 4.5) only accepts SBPF v3 deployments.
# That needs platform-tools >= v1.58 to build, and an Agave >= 4.4 CLI to deploy
# (older CLIs can't parse v3 ELFs). Local `anchor test` keeps using the default
# build, which the local test validator runs fine.
#
# Usage: SOLANA_CLI=/path/to/agave-4.x/bin/solana ./scripts/deploy-devnet.sh
set -euo pipefail
cd "$(dirname "$0")/.."

SOLANA_CLI="${SOLANA_CLI:-solana}"
TOOLS="${PLATFORM_TOOLS:-v1.58}"

"$SOLANA_CLI" --version
anchor build # IDL + TypeScript types
cargo-build-sbf --manifest-path programs/vett-registry/Cargo.toml --sbf-out-dir target/deploy --arch v3 --tools-version "$TOOLS"
"$SOLANA_CLI" program deploy target/deploy/vett_registry.so --program-id target/deploy/vett_registry-keypair.json -u devnet
"$SOLANA_CLI" program show "$("$SOLANA_CLI" address -k target/deploy/vett_registry-keypair.json)" -u devnet
