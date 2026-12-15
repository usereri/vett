# Vett

[![CI](https://github.com/usereri/vett/actions/workflows/ci.yml/badge.svg)](https://github.com/usereri/vett/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE) [![Telegram](https://img.shields.io/badge/Telegram-@vettSol__bot-229ED9?logo=telegram&logoColor=white)](https://t.me/vettSol_bot)

**A research agent for Solana's long tail.** Vett vets new tokens with CoinGecko's onchain data, links each call to the data behind it, and commits each verdict to Solana before the outcome is known, so its track record can't be edited after the fact.

> **▶ Try it now: open [@vettSol_bot](https://t.me/vettSol_bot) in Telegram and send `/start`.** It runs 24/7 on Fly.io; nothing to install, no API key.
>
> **Website:** https://usereri.github.io/vett/ · **Track record:** https://usereri.github.io/vett/report/

## Use it (no setup)

1. Open **[@vettSol_bot](https://t.me/vettSol_bot)** in Telegram and send `/start`. If it asks for an access code, use the link from the submission: it opens the bot with the code filled in.
2. Pick a preset: **Degen**, **Balanced** or **Strict**. Cleared and Monitor alerts now arrive on their own, each with its reasons and links to the data behind it.
3. Send `/vett <token address or ticker>` for an on-demand report on any Solana token.
4. Optional: `/autopilot` starts a **paper portfolio** that follows your Cleared calls on real quotes, risking nothing.

Cleared alerts are rare on purpose: the presets wait for tokens to survive their launch. To see Vett work right away, send `/vett` on any token, or loosen `/rules` › ⚙️ Customize.

No account, wallet or API key needed: the hosted instance runs on the project's own CoinGecko key. To keep that shared key within budget, each chat gets 20 on-demand reports a day (alerts are unlimited).

| Command | What it does |
|---|---|
| `/start` | Subscribe and pick a preset |
| `/vett <mint or ticker>` | Full report: every check, the score, the verdict, and links to the pool and token data |
| `/rules` | Your rules. ⚙️ Customize overrides the preset's minimum token age, liquidity and clearance score (handy for trying Vett without waiting days) |
| `/status` | Scout stats, your report card, paper P&L and the onchain record |
| `/autopilot` | Paper portfolio (private chat). ⚙️ Settings holds the balance reset, trade size, limits and exit profile |
| `/sell <ticker, mint or all>` | Close a paper position |
| `/stop` · `/forget` | Pause alerts · delete everything stored about this chat |

## What it does

| | |
|---|---|
| **Scout** | Listens to CoinGecko's new-token WebSocket and polls the pools megafilter. Each token gets a cheap two-call screen; only survivors get the deep check. |
| **Vetting engine** | About 20 checks: mint and freeze authority, Token-2022 extensions, liquidity and LP removals, top-10 and developer holdings, honeypot pattern, wash trading, bot "dust" buys, early-holder cash-outs, holder wallet intelligence, and AI judgments of the token's description (scam wording, impersonation). Three conservative presets, below. |
| **Wallet intelligence** | Profiles each token's largest holders with CoinGecko wallet PnL: fresh wallets holding the supply, look-alike wallet clusters (bundles or sniper farms), and wallets Vett has seen profit before earlier rugs. |
| **Track record** | A public page with outcomes per call, rugs avoided, every call paginated and filterable, and a **Signals** tab that measures which checks actually predict rugs. The check weights were retuned from it. |
| **Onchain proof** | Verdict batches are committed as Merkle roots to the `vett_registry` Anchor program on devnet. `vett verify <id>` proves any stored verdict against the chain. |
| **Telegram bot** | Cleared and Monitor alerts per chat and preset, `/vett <mint>` reports, 30 and 60-minute follow-ups that reply "no longer eligible" when a token turns. |
| **Paper portfolio** | Opt-in, per user: follows Cleared calls on real Jupiter quotes, behind a price guard, with automatic exits, and signs nothing. It measures what acting on Vett's research would have returned. |
| **Blinks** | Every verdict as a Solana Action with guarded buy buttons. |

## Presets

Most new pools are rugged within hours, so even the fastest preset waits, and Strict only considers tokens that have survived for days.

| Preset | Token age | Liquidity | Top-10 holders | Developer | Cleared at score |
|---|---|---|---|---|---|
| Degen | 1 h – 3 days | ≥ $25k | ≤ 30% | ≤ 3% | 80 |
| Balanced (default) | 6 h – 7 days | ≥ $50k | ≤ 25% | ≤ 2% | 85 |
| Strict | 3 – 30 days | ≥ $150k | ≤ 20% | ≤ 1% | 90 |

All presets drop live mint or freeze authority, risky Token-2022 extensions, honeypot patterns and bot-sprayed "dust" buying. Verdicts before Dec 15 were made with the first, fast-entry rules (tokens from 15 minutes old); the track record labels them.

## How it uses CoinGecko

All onchain endpoints on the `solana` network:

- **Discovery:** the new-token WebSocket channel, `/onchain/pools/megafilter`, new pools and trending pools.
- **Vetting:** token info (security flags, holder distribution, developer holding, socials, GT score), pool and multi-pool data, pool trades, liquidity add and remove events, top holders, top traders.
- **Wallets:** `/onchain/wallets/{address}/pnl` for each large holder's trading history.
- **Outcomes:** batched `pools/multi` snapshots at +1 h, +6 h and +24 h, and 5-minute pool OHLCV to backfill gaps.
- **Trading:** the latest pool trade price (or onchain simple price) is the reference for Autopilot's and Blinks' price guard against Jupiter quotes.

The WebSocket channel, megafilter, liquidity events, top holders, top traders and wallet PnL need an Analyst plan key. Responses are cached with per-endpoint TTLs and calls are rate-limited. Every fact in a report carries the endpoint and fetch time it came from.

## How it uses Solana

- **RPC:** mint account inspection (authorities, Token-2022 extensions), largest token accounts and their owners, developer balance.
- **`vett_registry` (Anchor, devnet):** program `8RCE1bZpvNC9jUa4aZra6c9SbjSuQxRac63SYvKYnpvz` stores a Merkle root per verdict batch. See [`anchor/README.md`](anchor/README.md).
- **Jupiter:** quotes and swaps for Autopilot buys and exits, signed by per-user agent wallets (keys sealed with AES-256-GCM).
- **Solana Actions (Blinks):** `GET/POST /api/actions/vett?mint=…` plus `/actions.json`.

## Paper portfolio (`/autopilot`)

`/autopilot` in a private chat starts a **paper portfolio** that follows your Cleared calls, so you can see what acting on Vett's research would have returned without risking money:

- **Real quotes, virtual balance.** Every entry and exit is priced with a live Jupiter quote against a virtual 1 SOL balance. Nothing is signed or sent. ⚙️ Settings › Mode resets the balance.
- **Your limits.** Trade size and maximum open positions are checked before every entry.
- **Price guard.** Jupiter's quote must be close to the pool's latest trade price, with price impact under a limit (Degen 12% and 8%, Balanced 8% and 5%, Strict 5% and 3%). A blocked entry is re-quoted once after 15 s, and recorded either way.
- **Exits, checked every 20 s.** Profiles *tight*, *normal* and *loose* combine a stop-loss, profit trims, a breakeven stop after the first trim, a trailing stop and a maximum hold. A profit is only taken if a quote confirms it's real. Liquidity down 50% from entry, or a failed follow-up, closes the position.

<details>
<summary>Live mode (advanced)</summary>

Settings › Mode › Live trades the same way from a per-user agent wallet on mainnet. Keys are sealed with AES-256-GCM under `VETT_MASTER_KEY` and bound to the chat; a rolling 24 h spend cap applies, and `/sell` and `/withdraw <address> [amount]` get funds out at any time. Most new tokens go to zero: use only what you can afford to lose.
</details>

## Blinks

`GET /api/actions/vett?mint=<mint>` returns a card with **Buy 0.1 / 0.5 SOL** buttons, disabled with the reason unless Vett has cleared the token. On click, the server re-checks the verdict, gets a Jupiter quote, runs the price guard, and only then returns a swap for the viewer's own wallet to sign. With `VETT_PUBLIC_URL` set, every alert links its Blink via dial.to.

## Run your own instance

Everything above runs from this repository. You need your own keys; the main features need a CoinGecko **Analyst** plan.

Requirements: **Rust 1.89+** (`rustup update stable`). That's all for the scout and bot; the Anchor program has its own README.

```bash
git clone https://github.com/usereri/vett.git && cd vett
cp .env.example .env          # then fill in COINGECKO_API_KEY (see below)
cargo build --release

# Vet one token: every check, the score, the decision and each fact's source.
./target/release/vett check <MINT_ADDRESS>

# Run the scout. With VETT_HTTP_ADDR set it also serves the track-record page.
VETT_HTTP_ADDR=127.0.0.1:8787 ./target/release/vett scout
# → open http://127.0.0.1:8787/ (landing) and http://127.0.0.1:8787/report (track record)
```

The database (`data/vett.db`) and its migrations are created on first run.

**API keys** (all optional except CoinGecko; `.env.example` documents every setting):

| Variable | Needed for |
|---|---|
| `COINGECKO_API_KEY`, `COINGECKO_PLAN=pro` | Everything. The scout's intake, holders, traders, liquidity events and wallet PnL need an **Analyst** plan. `vett check` also runs on `COINGECKO_PLAN=demo` or `public` with fewer checks. |
| `SOLANA_RPC_URLS` | Mint inspection. Public RPCs work; a keyed one (Helius etc.) is more reliable. |
| `TELEGRAM_BOT_TOKEN` | The bot. Without it, alerts print to the terminal. |
| `OPENROUTER_API_KEY` | AI judgments of token descriptions. Without it, those checks are skipped. |
| `VETT_AGENT_KEYPAIR` or `VETT_AGENT_KEYPAIR_JSON` | Committing verdicts to the devnet registry. `VETT_REGISTRY_COMMIT=0` turns it off. |
| `VETT_MASTER_KEY` | Autopilot (`vett autopilot keygen` prints one). Unset = Autopilot off. |

**Other commands**

```bash
vett serve                    # only the page, its API and Blinks
vett backfill                 # fill missed outcomes from price candles
vett registry status          # the onchain registry and latest batch
vett verify <verdict_id>      # prove a verdict against its onchain root
vett autopilot keygen         # new VETT_MASTER_KEY
cargo test                    # unit tests
```

**Sharing a hosted instance** (your CoinGecko key stays on the server; these limit who can spend it):

| Variable | Effect |
|---|---|
| `VETT_ACCESS_CODE` | Invite-only: a chat must send `/start <code>` once, or open `https://t.me/<bot>?start=<code>`. Unset = open to anyone. |
| `VETT_DAILY_VETTS` | On-demand reports per chat per 24 h (default 20, `0` = unlimited). |
| `VETT_ADMIN_CHATS` | Comma-separated chat ids exempt from both. |

### Deploy

**Scout on Fly.io** (`fly.toml`, `Dockerfile`): one always-on machine, SQLite on a volume.

```bash
fly launch --no-deploy --copy-config        # keep fly.toml; change `app` if the name is taken
fly volumes create vett_data --size 1
fly secrets set COINGECKO_API_KEY=… TELEGRAM_BOT_TOKEN=… OPENROUTER_API_KEY=… \
  SOLANA_RPC_URLS=… VETT_MASTER_KEY=… VETT_AGENT_KEYPAIR_JSON="$(cat ~/.config/solana/id.json)" \
  VETT_ADMIN_CHATS=<your chat id>            # optional: VETT_ACCESS_CODE=… VETT_DAILY_VETTS=…
fly deploy
```

- To keep an existing track record, copy your database onto the volume once: `fly ssh sftp shell`, then `put data/vett.db /data/vett.db`, then `fly machine restart`.
- Run only one scout per Telegram bot token. Two scouts polling the same bot conflict, so stop the local one.
- `.github/workflows/fly.yml` redeploys on every push to `main` once the repository secret `FLY_API_TOKEN` is set (`fly tokens create deploy`).

**Website on GitHub Pages** (`.github/workflows/pages.yml`): publishes the landing page (`crates/vett/web/landing.html`) at `/` and the track record (`report.html`) at `/report/`, both reading live numbers from the scout's API. In the repository settings, set **Pages → Source: GitHub Actions**. If the scout runs elsewhere, set the repository variable `VETT_API_URL`. The API sends `Access-Control-Allow-Origin: *` for this.

## Layout

```
crates/vett-core   library: CoinGecko client, Solana RPC, vetting engine, checks, Merkle proofs
crates/vett        binary: scout, Telegram bot, Autopilot, outcomes, web page and API, Blinks
anchor/            vett_registry program and its tests
```

> ⚠️ **Disclaimer.** Most brand-new tokens go to zero. Vett's checks reduce risk; they don't remove it. The paper portfolio risks nothing; the advanced live mode trades real money. Hackathon software, not financial advice.
