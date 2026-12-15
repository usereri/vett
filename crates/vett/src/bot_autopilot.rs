//! Telegram side of Autopilot: /autopilot panel, /sell, /withdraw, and buy/exit reports.
//! Private chats only: in a group anyone could press "withdraw".

use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ParseMode, ReplyParameters};
use vett_core::autopilot::exits::{self, PROFILES};
use vett_core::engine::{Preset, Vetting};
use vett_core::facts::links;

use crate::autopilot::{
    Autopilot, BlockedReport, BuyOutcome, CAP_CHOICES, ExitEvent, FEE_RESERVE, LAMPORTS_PER_SOL, MAX_POS_CHOICES, PAPER_START, Pnl,
    Position, SellOutcome, TRADE_CHOICES, limits_for, sol,
};
use crate::bot::{html_escape, no_preview};
use crate::store::now;

pub const PRIVATE_ONLY: &str = "Autopilot works in a private chat with the bot only, so nobody else can control your wallet.";

fn solscan_tx(sig: &str) -> String {
    links::solscan_tx(sig, false)
}

/// "📝 Paper " for paper positions, so a paper fill is never mistaken for a real one.
fn tag(paper: bool) -> &'static str {
    if paper { "📝 Paper " } else { "" }
}

/// The /autopilot panel: mode, balance, limits, exits, results and open positions, with the
/// buttons of one `view`: `main`, `settings`, or a setting's submenu (`mode`, `trade`, `cap`,
/// `maxpos`, `exit`).
pub async fn panel(ap: &Autopilot, chat_id: i64, preset: Preset, view: &str) -> anyhow::Result<(String, InlineKeyboardMarkup)> {
    let w = ap.wallet_or_create(chat_id).await?;
    let balance = ap.balance(&w.pubkey).await.ok();
    let spent = ap.spent_24h(chat_id, w.paper).await.unwrap_or(0);
    let open = ap.positions(chat_id, &["opening", "open"]).await.unwrap_or_default();
    let g = limits_for(preset);
    let ex = exits::profile(&w.exit_profile);
    let pnl = ap.pnl(chat_id, 0, w.paper).await.unwrap_or_default();

    let mode = if w.paper {
        format!(
            "<b>PAPER</b> trading: real quotes, nothing sent. Paper balance: <b>{} SOL</b> (started at {}).",
            sol(w.paper_lamports),
            sol(PAPER_START)
        )
    } else {
        format!(
            "<b>LIVE</b> on mainnet. Agent wallet: <code>{}</code> (<a href=\"{}\">Solscan</a>), balance <b>{} SOL</b>.",
            w.pubkey,
            links::solscan_account(&w.pubkey),
            balance.map(sol).unwrap_or_else(|| "?".into())
        )
    };
    let mut s = format!(
        "🤖 <b>Autopilot</b> · {}\n{mode}\n\n\
         Paper-trades your Cleared calls ({} preset): <b>{} SOL</b> each, {}, up to <b>{}</b> open positions.\n\
         Price guard ({} preset): Jupiter's quote within {:.0}% of the pool's latest trade price, price impact under {:.0}%, slippage {:.0}%. \
         A gap block is re-quoted once after 15 s.\n\
         Exits (<b>{}</b>), checked every 20 s: {}. Any time liquidity drops {:.0}% from entry: sell everything.\n\n",
        if w.enabled { "<b>ON</b>" } else { "OFF" },
        preset_label(preset),
        sol(w.trade_lamports),
        if w.paper {
            "no daily cap in paper mode".to_string()
        } else {
            format!("at most <b>{} SOL</b> per 24 h ({} used)", sol(w.daily_cap_lamports), sol(spent))
        },
        w.max_positions,
        preset_label(preset),
        g.max_deviation * 100.0,
        g.max_price_impact * 100.0,
        g.slippage_bps as f64 / 100.0,
        ex.name,
        ex.describe(),
        ex.lp_drop * 100.0,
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
            let twins = open.iter().filter(|o| o.symbol == p.symbol).count() > 1;
            s.push_str(&format!("• {}\n", position_line(p, twins)));
        }
    }
    if w.paper {
        s.push_str("\nPaper trading tests Vett's calls on real Jupiter quotes without risking money. Live mode (Settings › Mode) exists for advanced users; paper results stay separate.");
    } else {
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
    }

    let mark = |on: bool, label: String| if on { format!("● {label}") } else { label };
    let btn = |label: String, data: String| InlineKeyboardButton::callback(label, data);
    let back = |to: &str| vec![btn(if to == "main" { "« Back".into() } else { "« Settings".into() }, format!("ap:view:{to}"))];
    let profile_label = |p: &exits::ExitProfile| {
        let first = p.trims.first().map(|t| t.gain * 100.0).unwrap_or(0.0);
        format!("{}: stop −{:.0}%, first trim +{:.0}%, max {:.0} h", p.name, p.stop_loss * 100.0, first, p.max_hold_secs as f64 / 3600.0)
    };
    let rows: Vec<Vec<InlineKeyboardButton>> = match view {
        "settings" => {
            let mut r = vec![
                vec![btn(format!("Mode: {} ›", if w.paper { "Paper" } else { "Live" }), "ap:view:mode".into())],
                vec![btn(format!("Trade size: {} SOL ›", sol(w.trade_lamports)), "ap:view:trade".into())],
            ];
            if !w.paper {
                r.push(vec![btn(format!("Daily cap: {} SOL ›", sol(w.daily_cap_lamports)), "ap:view:cap".into())]);
            }
            r.push(vec![btn(format!("Max open positions: {} ›", w.max_positions), "ap:view:maxpos".into())]);
            r.push(vec![btn(format!("Exits: {} ›", w.exit_profile), "ap:view:exit".into())]);
            r.push(back("main"));
            r
        }
        "mode" => {
            let mut r = vec![vec![
                btn(mark(w.paper, "Paper (virtual)".into()), "ap:paper:1".into()),
                btn(mark(!w.paper, "Live (advanced, real SOL)".into()), "ap:paper:0".into()),
            ]];
            if w.paper {
                r.push(vec![btn(format!("Reset paper balance to {} SOL", sol(PAPER_START)), "ap:paperreset:0".into())]);
            }
            r.push(back("settings"));
            r
        }
        "trade" => vec![
            TRADE_CHOICES.iter().map(|&l| btn(mark(w.trade_lamports == l, format!("{} SOL", sol(l))), format!("ap:trade:{l}"))).collect(),
            back("settings"),
        ],
        "cap" => vec![
            CAP_CHOICES.iter().map(|&l| btn(mark(w.daily_cap_lamports == l, format!("{} SOL/day", sol(l))), format!("ap:cap:{l}"))).collect(),
            back("settings"),
        ],
        "maxpos" => vec![
            MAX_POS_CHOICES.iter().map(|&n| btn(mark(w.max_positions == n, format!("{n}")), format!("ap:maxpos:{n}"))).collect(),
            back("settings"),
        ],
        "exit" => {
            let mut r: Vec<Vec<InlineKeyboardButton>> =
                PROFILES.iter().map(|p| vec![btn(mark(w.exit_profile == p.name, profile_label(p)), format!("ap:exit:{}", p.name))]).collect();
            r.push(back("settings"));
            r
        }
        _ => vec![
            vec![if w.enabled {
                btn("Turn Autopilot off".into(), "ap:enabled:0".into())
            } else {
                btn("Turn Autopilot on".into(), "ap:enabled:1".into())
            }],
            vec![btn("⚙️ Settings".into(), "ap:view:settings".into()), btn("🔄 Refresh".into(), "ap:refresh:0".into())],
        ],
    };
    let kb = InlineKeyboardMarkup::new(rows);
    Ok((s, kb))
}

fn preset_label(p: Preset) -> &'static str {
    match p {
        Preset::Degen => "Degen",
        Preset::Balanced => "Balanced",
        Preset::Strict => "Strict",
    }
}

/// One open position. `twins`: another open position has the same ticker, so `/sell` names the mint.
fn position_line(p: &Position, twins: bool) -> String {
    let sym = html_escape(p.symbol.as_deref().unwrap_or("?"));
    let short_mint = format!("{}…{}", &p.mint[..4.min(p.mint.len())], &p.mint[p.mint.len().saturating_sub(4)..]);
    let chart = p.pool_address.as_deref().map(|a| format!(" · <a href=\"{}\">chart</a>", links::gt_pool("solana", a))).unwrap_or_default();
    let sell_arg = if twins { p.mint.clone() } else { sym.clone() };
    let mins = (now() - p.opened_at).max(0) / 60;
    let tx = p.buy_sig.as_deref().map(|s| format!(" · <a href=\"{}\">buy tx</a>", solscan_tx(s))).unwrap_or_default();
    let moved = match (p.entry_price_usd, p.last_price_usd) {
        (Some(e), Some(l)) if e > 0.0 => format!(", {:+.0}% vs entry", (l / e - 1.0) * 100.0),
        _ => String::new(),
    };
    let taken = if p.sol_out_lamports > 0 { format!(", {} SOL already taken", sol(p.sol_out_lamports)) } else { String::new() };
    format!(
        "{}<b>{sym}</b> (<code>{short_mint}</code>): {} SOL in{moved}{taken}, {mins} min ago ({}){chart}{tx} · <code>/sell {sell_arg}</code>",
        tag(p.paper),
        sol(p.sol_in_lamports),
        p.status
    )
}

/// Applies an `ap:<field>:<value>` button and returns the panel view to show next. Values are
/// checked against the offered choices; `ap:view:<name>` only navigates.
pub async fn on_setting(ap: &Autopilot, chat_id: i64, field: &str, value: &str) -> anyhow::Result<&'static str> {
    const VIEWS: [&str; 7] = ["main", "settings", "mode", "trade", "cap", "maxpos", "exit"];
    if field == "view" {
        return VIEWS.iter().find(|v| **v == value).copied().ok_or_else(|| anyhow::anyhow!("unknown view"));
    }
    if field == "exit" {
        ap.wallet_or_create(chat_id).await?;
        ap.set_exit_profile(chat_id, value).await?;
        return Ok("settings");
    }
    let v: i64 = value.parse()?;
    let allowed = match field {
        "enabled" | "paper" => v == 0 || v == 1,
        "trade" => TRADE_CHOICES.contains(&(v as u64)),
        "cap" => CAP_CHOICES.contains(&(v as u64)),
        "maxpos" => MAX_POS_CHOICES.contains(&v),
        "paperreset" => true,
        "refresh" => return Ok("main"),
        _ => false,
    };
    anyhow::ensure!(allowed, "unknown setting");
    ap.wallet_or_create(chat_id).await?;
    ap.set(chat_id, field, v).await?;
    Ok(match field {
        "enabled" => "main",
        "paper" | "paperreset" => "mode",
        _ => "settings",
    })
}

/// After a BUY alert: buy for the chat if its Autopilot is on, and reply to the alert with the result.
pub fn spawn_buy(ap: Arc<Autopilot>, bot: Bot, chat: ChatId, alert_msg: Option<i32>, v: Vetting) {
    tokio::spawn(async move {
        let sym = html_escape(v.symbol.as_deref().unwrap_or("?"));
        let paper = ap.wallet(chat.0).await.ok().flatten().is_some_and(|w| w.paper);
        let outcome = ap.buy(chat.0, &v).await;
        let plain = v.symbol.as_deref().unwrap_or("?");
        let mode = if paper { "paper" } else { "live" };
        match &outcome {
            Ok(BuyOutcome::Skipped(r)) => println!("[autopilot] chat {} {plain} ({mode}): didn't buy: {r}", chat.0),
            Ok(BuyOutcome::Bought { position, guard }) => println!(
                "[autopilot] chat {} {plain} ({mode}): bought for {} SOL, quote {:+.1}% vs {}",
                chat.0,
                sol(position.sol_in_lamports),
                guard.deviation * 100.0,
                guard.reference
            ),
            Err(e) => println!("[autopilot] chat {} {plain} ({mode}): buy failed: {e}", chat.0),
        }
        let text = match outcome {
            Ok(BuyOutcome::Skipped(r)) if r == "Autopilot is off" || r == "no agent wallet" => return,
            Ok(BuyOutcome::Skipped(r)) => format!("🤖 {}Autopilot didn't buy <b>{sym}</b>: {}.", tag(paper), html_escape(&r)),
            Ok(BuyOutcome::Bought { position, guard }) => format!(
                "🤖 {}Autopilot bought <b>{sym}</b> for {} SOL. Price guard passed: quote {:+.1}% vs the {}, price impact {:.1}%.{} · <code>/sell {sym}</code>",
                tag(position.paper),
                sol(position.sol_in_lamports),
                guard.deviation * 100.0,
                html_escape(&guard.reference),
                guard.price_impact * 100.0,
                position.buy_sig.as_deref().map(|s| format!(" <a href=\"{}\">Transaction</a>", solscan_tx(s))).unwrap_or_default()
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
            "Closed trades: {} ({} won, {} lost): {} SOL in → {} SOL out (<b>{:+.0}%</b>, before network fees). Final exits: {}.\n",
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
        let taken = if p.open_taken > 0 { format!(", {} SOL already taken by trims", sol(p.open_taken)) } else { String::new() };
        s.push_str(&format!("Open: {} position(s), {} SOL in{moved}{taken}.\n", p.open, sol(p.open_sol_in)));
    }
    s.trim_end().to_string()
}

/// Guard-blocked buys and what the price did 1 h later (empty when none).
pub fn blocked_text(b: &BlockedReport) -> String {
    if b.count == 0 {
        return String::new();
    }
    let mut s = format!("Buys blocked by the price guard: {}", b.count);
    if !b.changes.is_empty() {
        let mut c = b.changes.clone();
        c.sort_by(f64::total_cmp);
        let up = c.iter().filter(|x| **x > 0.0).count();
        s.push_str(&format!(
            ". 1 h later ({} measured): {up} up, {} down{}, median {:+.0}%",
            c.len(),
            c.len() - up,
            if b.pulled > 0 { format!(" ({} with liquidity pulled)", b.pulled) } else { String::new() },
            c[c.len() / 2] * 100.0
        ));
    }
    s.push('.');
    s
}

/// One sale, as a line: SOL received for the share of the position sold.
fn sold_line(p: &Position, s: &SellOutcome) -> String {
    let cost = (p.sol_in_lamports as f64 * s.sold_fraction).round() as u64;
    let change = s.sol_out as f64 / cost.max(1) as f64 - 1.0;
    let what = if s.closed && s.sold_fraction > 0.98 {
        String::new()
    } else if s.closed {
        "the rest: ".to_string()
    } else {
        format!("{:.0}% of the position: ", s.sold_fraction * 100.0)
    };
    format!(
        "{what}about {} SOL back for {} SOL of cost ({:+.0}%, before fees).{}",
        sol(s.sol_out),
        sol(cost),
        change * 100.0,
        s.sig.as_deref().map(|sig| format!(" <a href=\"{}\">Transaction</a>", solscan_tx(sig))).unwrap_or_default()
    )
}

/// The exit engine: every 20 s, check all open positions (live and paper) and report each sale
/// to its chat. Also fills in the 1 h price of guard-blocked buys.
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
        if let Err(e) = ap.measure_blocked().await {
            tracing::warn!(error = %e, "measure blocked buys");
        }
        let events = match ap.check_exits().await {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "exit check failed");
                continue;
            }
        };
        for e in events {
            let text = exit_message(&e);
            println!(
                "[autopilot] chat {} {} ({}): {} -> {}",
                e.position.chat_id,
                e.position.symbol.as_deref().unwrap_or("?"),
                if e.position.paper { "paper" } else { "live" },
                e.trigger,
                match &e.result {
                    Ok(s) => format!("sold {:.0}% for {} SOL", s.sold_fraction * 100.0, sol(s.sol_out)),
                    Err(err) => format!("not sold: {err}"),
                }
            );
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
    let t = tag(e.position.paper);
    match &e.result {
        Ok(s) if !s.closed => {
            format!("🤖 {t}Autopilot took profit on <b>{sym}</b> ({trigger}): {} The stop is now at breakeven.", sold_line(&e.position, s))
        }
        Ok(s) => format!("🤖 {t}Autopilot sold <b>{sym}</b>: {trigger}. {}", sold_line(&e.position, s)),
        Err(err) => format!(
            "⚠️ {t}Autopilot tried to sell <b>{sym}</b> ({trigger}) but couldn't: {}. It keeps retrying every 20 s; you can also <code>/sell {sym}</code>.",
            html_escape(err)
        ),
    }
}

/// A BUY alert failed its follow-up: sell the chat's position in that token, if it holds one.
pub fn spawn_sell_on_drop(ap: Arc<Autopilot>, bot: Bot, chat: ChatId, mint: String, reason: String) {
    tokio::spawn(async move {
        let reason = format!("Vett follow-up: no longer eligible ({reason})");
        for (p, r) in ap.sell_open(chat.0, &mint, &reason).await {
            let e = ExitEvent { position: p, trigger: reason.clone(), result: r.map_err(|e| e.to_string()) };
            let _ = bot.send_message(chat, exit_message(&e)).parse_mode(ParseMode::Html).link_preview_options(no_preview()).await;
        }
    });
}

/// `/sell <ticker | mint | all>` (live and paper positions).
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
        let list: Vec<String> = open.iter().map(|p| format!("{}{}", tag(p.paper), html_escape(p.symbol.as_deref().unwrap_or(&p.mint)))).collect();
        return format!("Usage: <code>/sell &lt;ticker, mint or all&gt;</code>. Open: {}", list.join(", "));
    }
    let mut out = Vec::new();
    for p in picked {
        let sym = html_escape(p.symbol.as_deref().unwrap_or("?"));
        match ap.sell(chat_id, p.id, "manual /sell", None).await {
            Ok(s) => out.push(format!("{}Sold <b>{sym}</b>: {}", tag(p.paper), sold_line(p, &s))),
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
    let open = ap.positions(chat_id, &["open"]).await.map(|p| p.iter().filter(|p| !p.paper).count()).unwrap_or(0);
    let what = lamports.map(|l| format!("{} SOL", sol(l))).unwrap_or_else(|| format!("everything ({} SOL minus the fee)", sol(bal)));
    let mut text = format!("Send {what} from your agent wallet to <code>{to}</code>?");
    if open > 0 {
        text.push_str(&format!("\n⚠️ You have {open} open live position(s); their tokens stay in the agent wallet. /sell them first to get SOL back."));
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
