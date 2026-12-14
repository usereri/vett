//! Telegram side of Autopilot: /autopilot panel, /sell, /withdraw, and buy reports on alerts.
//! Private chats only: in a group anyone could press "withdraw".

use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ParseMode, ReplyParameters};
use vett_core::engine::{Preset, Vetting};
use vett_core::facts::links;

use vett_core::autopilot::exits::{self, PROFILES};

use crate::autopilot::{
    Autopilot, BuyOutcome, CAP_CHOICES, ExitEvent, FEE_RESERVE, LAMPORTS_PER_SOL, MAX_POS_CHOICES, Pnl, Position, SellOutcome,
    TRADE_CHOICES, sol,
};
use crate::bot::{html_escape, no_preview};
use crate::store::now;

pub const PRIVATE_ONLY: &str = "Autopilot works in a private chat with the bot only, so nobody else can control your wallet.";

fn solscan_tx(sig: &str) -> String {
    links::solscan_tx(sig, false)
}

/// The /autopilot panel: wallet, balance, limits, open positions, and setting buttons.
pub async fn panel(ap: &Autopilot, chat_id: i64, preset: Preset) -> anyhow::Result<(String, InlineKeyboardMarkup)> {
    let w = ap.wallet_or_create(chat_id).await?;
    let balance = ap.balance(&w.pubkey).await.ok();
    let spent = ap.spent_24h(chat_id).await.unwrap_or(0);
    let open = ap.positions(chat_id, &["opening", "open"]).await.unwrap_or_default();
    let g = ap.guard_limits();
    let ex = exits::profile(&w.exit_profile);
    let pnl = ap.pnl(chat_id, 0).await.unwrap_or_default();

    let mut s = format!(
        "🤖 <b>Autopilot</b> · {}\n\
         Agent wallet: <code>{}</code> (<a href=\"{}\">Solscan</a>)\n\
         Balance: <b>{} SOL</b>\n\n\
         Buys your BUY-ELIGIBLE alerts ({} preset): <b>{} SOL</b> each, at most <b>{} SOL</b> per 24 h ({} used), \
         up to <b>{}</b> open positions.\n\
         Every buy passes the price guard: Jupiter's quote within {:.0}% of CoinGecko's onchain price, price impact under {:.0}%.\n\
         Exits ({} profile), checked every 20 s: stop-loss −{:.0}%, take-profit +{:.0}%, liquidity down {:.0}% from entry, or after {} h.\n\n",
        if w.enabled { "<b>ON</b>" } else { "OFF" },
        w.pubkey,
        links::solscan_account(&w.pubkey),
        balance.map(sol).unwrap_or_else(|| "?".into()),
        preset_label(preset),
        sol(w.trade_lamports),
        sol(w.daily_cap_lamports),
        sol(spent),
        w.max_positions,
        g.max_deviation * 100.0,
        g.max_price_impact * 100.0,
        ex.name,
        ex.stop_loss * 100.0,
        ex.take_profit * 100.0,
        ex.lp_drop * 100.0,
        ex.max_hold_secs / 3600,
    );
    let summary = pnl_text(&pnl);
    if !summary.is_empty() {
        s.push_str(&format!("{summary}\n"));
    }
    if open.is_empty() {
        s.push_str("Open positions: none.\n");
    } else {
        s.push_str("Open positions:\n");
        for p in &open {
            s.push_str(&format!("• {}\n", position_line(p)));
        }
    }
    s.push_str(&format!(
        "\nTo fund it, send SOL to the address above; keep {} SOL extra for fees. \
         <code>/withdraw &lt;address&gt; [amount]</code> sends it back.\n\
         ⚠️ Real money on mainnet. New tokens often go to zero, and an exit can't always beat a fast rug: \
         deposit only what you can afford to lose.",
        sol(FEE_RESERVE)
    ));
    if w.enabled && balance.is_some_and(|b| b < w.trade_lamports + FEE_RESERVE) {
        s.push_str(&format!("\n\n⚠️ Balance too low to buy: a trade needs {} SOL.", sol(w.trade_lamports + FEE_RESERVE)));
    }

    let mark = |on: bool, label: String| if on { format!("● {label}") } else { label };
    let kb = InlineKeyboardMarkup::new(vec![
        vec![if w.enabled {
            InlineKeyboardButton::callback("Turn Autopilot off", "ap:enabled:0")
        } else {
            InlineKeyboardButton::callback("Turn Autopilot on", "ap:enabled:1")
        }],
        TRADE_CHOICES
            .iter()
            .map(|&l| InlineKeyboardButton::callback(mark(w.trade_lamports == l, format!("{} SOL/trade", sol(l))), format!("ap:trade:{l}")))
            .collect(),
        CAP_CHOICES
            .iter()
            .map(|&l| InlineKeyboardButton::callback(mark(w.daily_cap_lamports == l, format!("{} SOL/day", sol(l))), format!("ap:cap:{l}")))
            .collect(),
        MAX_POS_CHOICES
            .iter()
            .map(|&n| InlineKeyboardButton::callback(mark(w.max_positions == n, format!("max {n} open")), format!("ap:maxpos:{n}")))
            .collect(),
        PROFILES
            .iter()
            .map(|p| {
                InlineKeyboardButton::callback(
                    mark(w.exit_profile == p.name, format!("{} −{:.0}/+{:.0}%", p.name, p.stop_loss * 100.0, p.take_profit * 100.0)),
                    format!("ap:exit:{}", p.name),
                )
            })
            .collect(),
        vec![InlineKeyboardButton::callback("Refresh", "ap:refresh:0")],
    ]);
    Ok((s, kb))
}

fn preset_label(p: Preset) -> &'static str {
    match p {
        Preset::Degen => "Degen",
        Preset::Balanced => "Balanced",
        Preset::Strict => "Strict",
    }
}

fn position_line(p: &Position) -> String {
    let sym = html_escape(p.symbol.as_deref().unwrap_or("?"));
    let mins = (now() - p.opened_at).max(0) / 60;
    let tx = p.buy_sig.as_deref().map(|s| format!(" · <a href=\"{}\">buy tx</a>", solscan_tx(s))).unwrap_or_default();
    format!("<b>{sym}</b>: {} SOL in, {mins} min ago ({}){tx} · <code>/sell {sym}</code>", sol(p.sol_in_lamports), p.status)
}

/// Applies an `ap:<field>:<value>` button. Values are checked against the offered choices.
pub async fn on_setting(ap: &Autopilot, chat_id: i64, field: &str, value: &str) -> anyhow::Result<()> {
    if field == "exit" {
        ap.wallet_or_create(chat_id).await?;
        return ap.set_exit_profile(chat_id, value).await;
    }
    let v: i64 = value.parse()?;
    let allowed = match field {
        "enabled" => v == 0 || v == 1,
        "trade" => TRADE_CHOICES.contains(&(v as u64)),
        "cap" => CAP_CHOICES.contains(&(v as u64)),
        "maxpos" => MAX_POS_CHOICES.contains(&v),
        "refresh" => return Ok(()),
        _ => false,
    };
    anyhow::ensure!(allowed, "unknown setting");
    ap.wallet_or_create(chat_id).await?;
    ap.set(chat_id, field, v).await
}

/// After a BUY alert: buy for the chat if its Autopilot is on, and reply to the alert with the result.
pub fn spawn_buy(ap: Arc<Autopilot>, bot: Bot, chat: ChatId, alert_msg: Option<i32>, v: Vetting) {
    tokio::spawn(async move {
        let sym = html_escape(v.symbol.as_deref().unwrap_or("?"));
        let outcome = ap.buy(chat.0, &v).await;
        let plain = v.symbol.as_deref().unwrap_or("?");
        match &outcome {
            Ok(BuyOutcome::Skipped(r)) => println!("[autopilot] chat {} {plain}: didn't buy: {r}", chat.0),
            Ok(BuyOutcome::Bought { position, .. }) => {
                println!("[autopilot] chat {} {plain}: bought for {} SOL", chat.0, sol(position.sol_in_lamports))
            }
            Err(e) => println!("[autopilot] chat {} {plain}: buy failed: {e}", chat.0),
        }
        let text = match outcome {
            Ok(BuyOutcome::Skipped(r)) if r == "Autopilot is off" || r == "no agent wallet" => return,
            Ok(BuyOutcome::Skipped(r)) => format!("🤖 Autopilot didn't buy <b>{sym}</b>: {}.", html_escape(&r)),
            Ok(BuyOutcome::Bought { position, guard }) => format!(
                "🤖 Autopilot bought <b>{sym}</b> for {} SOL. Price guard passed: quote {:+.1}% vs CoinGecko, price impact {:.1}%. \
                 <a href=\"{}\">Transaction</a> · <code>/sell {sym}</code>",
                sol(position.sol_in_lamports),
                guard.deviation * 100.0,
                guard.price_impact * 100.0,
                position.buy_sig.as_deref().map(solscan_tx).unwrap_or_default()
            ),
            Err(e) => format!("🤖 Autopilot's buy of <b>{sym}</b> failed: {}", html_escape(&e.to_string())),
        };
        let mut req = bot.send_message(chat, text).parse_mode(ParseMode::Html).link_preview_options(no_preview());
        if let Some(m) = alert_msg {
            req = req.reply_parameters(ReplyParameters::new(MessageId(m)).allow_sending_without_reply());
        }
        if let Err(e) = req.await {
            tracing::warn!(error = %e, "autopilot report send failed");
        }
    });
}

/// Autopilot results in a few lines (empty when there were no trades).
pub fn pnl_text(p: &Pnl) -> String {
    let mut s = String::new();
    if p.closed > 0 {
        let change = p.sol_out as f64 / p.sol_in.max(1) as f64 - 1.0;
        let exits: Vec<String> = p.exits.iter().map(|(k, n)| format!("{n} {k}")).collect();
        s.push_str(&format!(
            "Closed trades: {} ({} won, {} lost): {} SOL in → {} SOL out (<b>{:+.0}%</b>, before network fees). Exits: {}.\n",
            p.closed,
            p.wins,
            p.closed - p.wins,
            sol(p.sol_in),
            sol(p.sol_out),
            change * 100.0,
            exits.join(", ")
        ));
    }
    if p.open > 0 {
        let moved = p.open_change.map(|c| format!(", {:+.0}% vs entry", c * 100.0)).unwrap_or_default();
        s.push_str(&format!("Open: {} position(s), {} SOL in{moved}.\n", p.open, sol(p.open_sol_in)));
    }
    s.trim_end().to_string()
}

/// A finished sale, as one line.
fn sold_line(sol_in: u64, s: &SellOutcome) -> String {
    let change = s.sol_out as f64 / sol_in.max(1) as f64 - 1.0;
    format!(
        "about {} SOL back for {} SOL in ({:+.0}%, before fees). <a href=\"{}\">Transaction</a>",
        sol(s.sol_out),
        sol(sol_in),
        change * 100.0,
        solscan_tx(&s.sig)
    )
}

/// The exit engine: every 20 s, check all open positions and report each exit to its chat.
pub async fn run_exits(ap: Arc<Autopilot>, bot: Option<Bot>) {
    match ap.reconcile().await {
        Ok((opened, failed)) if !opened.is_empty() || !failed.is_empty() => println!(
            "[autopilot] startup: {} interrupted buy(s) recovered as open {:?}, {} marked failed (nothing spent) {:?}",
            opened.len(),
            opened,
            failed.len(),
            failed
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "autopilot reconcile"),
    }
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(20));
    loop {
        tick.tick().await;
        let events = match ap.check_exits().await {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "exit check failed");
                continue;
            }
        };
        for e in events {
            let text = exit_message(&e);
            println!("[autopilot] chat {} {}: {}", e.position.chat_id, e.position.symbol.as_deref().unwrap_or("?"), e.trigger);
            // Failures are reported once; the engine keeps retrying silently.
            if e.result.is_err() && e.position.exit_attempts > 0 {
                continue;
            }
            if let Some(bot) = &bot {
                let _ = bot.send_message(ChatId(e.position.chat_id), text).parse_mode(ParseMode::Html).link_preview_options(no_preview()).await;
            }
        }
    }
}

fn exit_message(e: &ExitEvent) -> String {
    let sym = html_escape(e.position.symbol.as_deref().unwrap_or("?"));
    let trigger = html_escape(&e.trigger);
    match &e.result {
        Ok(s) => format!("🤖 Autopilot sold <b>{sym}</b>: {trigger}. {}", sold_line(e.position.sol_in_lamports, s)),
        Err(err) => format!(
            "⚠️ Autopilot tried to sell <b>{sym}</b> ({trigger}) but couldn't: {}. It keeps retrying every 20 s; you can also <code>/sell {sym}</code>.",
            html_escape(err)
        ),
    }
}

/// A BUY alert failed its follow-up: sell the chat's position in that token, if it holds one.
pub fn spawn_sell_on_drop(ap: Arc<Autopilot>, bot: Bot, chat: ChatId, mint: String, reason: String) {
    tokio::spawn(async move {
        let reason = format!("Vett follow-up: no longer eligible ({reason})");
        let Some((p, r)) = ap.sell_open(chat.0, &mint, &reason).await else { return };
        let e = ExitEvent { position: p, trigger: reason, result: r.map_err(|e| e.to_string()) };
        let _ = bot.send_message(chat, exit_message(&e)).parse_mode(ParseMode::Html).link_preview_options(no_preview()).await;
    });
}

/// `/sell <ticker | mint | all>`.
pub async fn sell_command(ap: &Autopilot, chat_id: i64, arg: &str) -> String {
    let open = match ap.positions(chat_id, &["open"]).await {
        Ok(p) => p,
        Err(e) => return format!("Couldn't read positions: {}", html_escape(&e.to_string())),
    };
    if open.is_empty() {
        return "No open Autopilot positions.".into();
    }
    let arg = arg.trim().trim_start_matches('$');
    let picked: Vec<&Position> = if arg.eq_ignore_ascii_case("all") {
        open.iter().collect()
    } else {
        open.iter().filter(|p| p.mint == arg || p.symbol.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(arg))).collect()
    };
    if picked.is_empty() {
        let list: Vec<String> = open.iter().map(|p| html_escape(p.symbol.as_deref().unwrap_or(&p.mint))).collect();
        return format!("Usage: <code>/sell &lt;ticker, mint or all&gt;</code>. Open: {}", list.join(", "));
    }
    let mut out = Vec::new();
    for p in picked {
        let sym = html_escape(p.symbol.as_deref().unwrap_or("?"));
        match ap.sell(chat_id, p.id, "manual /sell").await {
            Ok(s) => {
                out.push(format!("Sold <b>{sym}</b>: {}", sold_line(p.sol_in_lamports, &s)));
            }
            Err(e) => out.push(format!("Couldn't sell <b>{sym}</b>: {}", html_escape(&e.to_string()))),
        }
    }
    out.join("\n")
}

/// `/withdraw <address> [amount | all]`: asks for confirmation with a button.
pub async fn withdraw_command(ap: &Autopilot, chat_id: i64, arg: &str) -> (String, Option<InlineKeyboardMarkup>) {
    let mut parts = arg.split_whitespace();
    let (Some(to), amount) = (parts.next(), parts.next()) else {
        return ("Usage: <code>/withdraw &lt;address&gt; [amount in SOL | all]</code>".into(), None);
    };
    if to.parse::<solana_sdk::pubkey::Pubkey>().is_err() {
        return ("That's not a Solana address.".into(), None);
    }
    let lamports = match amount {
        None | Some("all") => None,
        Some(a) => match a.parse::<f64>() {
            Ok(x) if x > 0.0 => Some((x * LAMPORTS_PER_SOL as f64).round() as u64),
            _ => return ("Amount must be a number of SOL, or <code>all</code>.".into(), None),
        },
    };
    let w = match ap.wallet(chat_id).await {
        Ok(Some(w)) => w,
        _ => return ("You don't have an agent wallet yet: /autopilot".into(), None),
    };
    let bal = ap.balance(&w.pubkey).await.unwrap_or(0);
    let open = ap.positions(chat_id, &["open"]).await.map(|p| p.len()).unwrap_or(0);
    let what = lamports.map(|l| format!("{} SOL", sol(l))).unwrap_or_else(|| format!("everything ({} SOL minus the fee)", sol(bal)));
    let mut text = format!("Send {what} from your agent wallet to <code>{to}</code>?");
    if open > 0 {
        text.push_str(&format!("\n⚠️ You have {open} open position(s); their tokens stay in the agent wallet. /sell them first to get SOL back."));
    }
    let data = format!("wd:{}:{to}", lamports.map(|l| l.to_string()).unwrap_or_else(|| "all".into()));
    let kb = InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("Confirm withdrawal", data),
        InlineKeyboardButton::callback("Cancel", "wd:cancel"),
    ]]);
    (text, Some(kb))
}

/// Confirm button of /withdraw: `wd:<lamports|all>:<address>`.
pub async fn on_withdraw(ap: &Autopilot, chat_id: i64, data: &str) -> String {
    let mut it = data.splitn(2, ':');
    let (Some(amount), Some(to)) = (it.next(), it.next()) else { return "Withdrawal cancelled.".into() };
    let lamports = if amount == "all" { None } else { amount.parse().ok() };
    match ap.withdraw(chat_id, to, lamports).await {
        Ok((sig, l)) => format!("Sent {} SOL to <code>{to}</code>. <a href=\"{}\">Transaction</a>", sol(l), solscan_tx(&sig)),
        Err(e) => format!("Withdrawal failed: {}", html_escape(&e.to_string())),
    }
}
