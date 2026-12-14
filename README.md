# Vett

**Autonomous new-pool scout & real-time token due diligence powered by CoinGecko.**

## Autopilot (opt-in, mainnet)

`/autopilot` in a private chat with the bot creates your own **agent wallet**. Vett buys your BUY-ELIGIBLE alerts from it with small amounts:

- **You set the cap.** The wallet only holds what you deposit. Per-trade size (0.005–0.02 SOL), a rolling 24 h spend cap (0.02–0.1 SOL) and a maximum number of open positions are enforced before every buy. Autopilot is off until you turn it on.
- **Price guard on every buy.** Jupiter's quote must be within 8% of CoinGecko's onchain price, and price impact under 5%, or the buy is skipped with the reason.
- **Your keys, encrypted.** Each agent key is sealed with AES-256-GCM under `VETT_MASTER_KEY` and bound to your chat; it is never stored or logged in plaintext.
- **Automatic exits.** Every 20 s, Vett checks each open position's pool and sells on liquidity pulled (down 50% from entry), stop-loss, take-profit or max hold time: profile *tight* (−20% / +30% / 2 h), *normal* (−30% / +60% / 4 h) or *loose* (−50% / +150% / 12 h). A BUY alert that fails its 30/60-minute follow-up is sold too. `/status` shows the P&L.
- **Out anytime.** `/sell <ticker | all>` sells a position back to SOL (and reclaims the token account's rent); `/withdraw <address> [amount]` sends SOL back after a confirmation button.

## Blinks: share a guarded buy

`vett serve` exposes every verdict as a [Solana Action](https://solana.com/docs/advanced/actions): `GET /api/actions/vett?mint=<mint>` returns a card with **Buy 0.1 / 0.5 SOL** buttons. They are disabled, with the reason, unless Vett rates the token BUY-ELIGIBLE. On click, the server re-checks the verdict, gets a Jupiter quote, runs the price guard, and only then returns a swap for the viewer's own wallet to sign. Set `VETT_PUBLIC_URL` to a public HTTPS address and every alert links its Blink.

> ⚠️ **Disclaimer.** Autopilot trades real money on brand-new tokens, most of which go to zero. Vett's checks reduce risk; they don't remove it. Deposit only what you can afford to lose. This is hackathon software, not financial advice.
