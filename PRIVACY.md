# Vett Bot Privacy Policy

Last updated: 13 December 2026

This policy covers the Vett Telegram bot ("Vett", "the bot"). It explains what the bot stores, why, and how to remove it. It adds to the [Telegram Bot Privacy Policy](https://telegram.org/privacy-tpa), which also applies.

## What we store

When you send `/start`, or change your settings, the bot stores one record for your chat:

| Field | Example | Why |
|---|---|---|
| Chat ID | `123456789` | To send you alerts |
| Preset | `balanced` | To judge tokens against the rules you picked |
| Alert level | `buy` or `watch` | To decide which alerts you get |
| Subscribed | yes / no | `/stop` turns alerts off |
| Date subscribed | `2026-12-13` | Record keeping |

That's all. The bot does **not** store your name, username, phone number, profile photo or the text of your messages. It doesn't read messages that aren't bot commands. In groups, it only gets commands addressed to it.

## What you send to the bot

When you send `/vett <mint or ticker>`, the token address or ticker is looked up with outside data providers: CoinGecko and GeckoTerminal, Solana RPC nodes, Jupiter, and a language model reached through OpenRouter. Only the token is sent to them, never anything that identifies you or your chat.

## Onchain records

Vett publishes its verdicts on tokens to a public Solana program, `vett_registry`, as a track record. These records are about tokens only. They don't contain your chat ID or anything else about you.

## Logs

The server keeps short-lived technical logs to fix errors. If an alert fails to send, the log may include the chat ID involved.

## Sharing

We don't sell, rent or share your data. We don't use it for advertising, analytics or profiling.

## Your choices

- `/stop` pauses alerts. Your chat record stays, so `/start` brings your settings back.
- To have your record deleted completely, contact us (below). You can also block the bot, which stops all messages from it.

## Not financial advice

Vett's verdicts are automated screening, not financial advice. Do your own research.

## Changes

If this policy changes, we'll update the date at the top. Big changes will be announced through the bot.

## Contact

Questions or deletion requests: [CONTACT — Telegram handle or email]
