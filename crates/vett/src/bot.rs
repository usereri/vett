//! Telegram bot (teloxide): alerts from the scout, /rules with presets, /vett on demand.
//!
//! Each chat picks a preset and an alert level. The scout gathers evidence once per token;
//! every chat's verdict is judged from that evidence in memory, with no extra API calls.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions, ParseMode};
use teloxide::utils::command::BotCommands;
use vett_core::coingecko::types::num;
use vett_core::engine::{Action, Engine, Evidence, Preset, Rules, Stage, Status, VetOpts, Vetting, judge};
use vett_core::facts::links;

use crate::registry::Registry;
use crate::store::{ChatPrefs, Store, now};

const NETWORK: &str = "solana";

#[derive(BotCommands, Clone)]
#[command(rename_rule = "lowercase", description = "Vett: new-pool scout and token due diligence on Solana.")]
pub enum Command {
    #[command(description = "subscribe to alerts and pick a preset")]
    Start,
    #[command(description = "show or change your rules")]
    Rules,
    #[command(description = "vet a token: /vett <mint or ticker>")]
    Vett(String),
    #[command(description = "scout stats and onchain track record")]
    Status,
    #[command(description = "pause alerts")]
    Stop,
    #[command(description = "delete everything stored about this chat")]
    Forget,
    #[command(description = "show commands")]
    Help,
}

pub struct BotCtx {
    pub engine: Engine,
    pub store: Store,
    pub registry: Option<Registry>,
}

/// Sends scout alerts to subscribed chats.
#[derive(Clone)]
pub struct Notifier {
    pub bot: Bot,
    pub store: Store,
}

impl Notifier {
    /// Judges `ev` with each active chat's preset and alerts the chats whose level it meets.
    pub async fn notify(&self, ev: &Evidence, stage: Stage) {
        let chats = match self.store.active_chats().await {
            Ok(c) => c,
            Err(e) => return tracing::warn!(error = %e, "active chats"),
        };
        let mut by_preset: HashMap<Preset, Vetting> = HashMap::new();
        for chat in chats {
            let v = by_preset.entry(chat.preset).or_insert_with(|| judge(ev, stage, &Rules::preset(chat.preset)));
            if chat.wants(v.decision.action)
                && let Err(e) = send_card(&self.bot, ChatId(chat.chat_id), v, true).await
            {
                tracing::warn!(chat = chat.chat_id, error = %e, "alert send failed");
            }
        }
    }
}

pub fn bot_from_env() -> Option<Bot> {
    std::env::var("TELEGRAM_BOT_TOKEN").ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).map(Bot::new)
}

pub async fn run(bot: Bot, ctx: Arc<BotCtx>) {
    if let Err(e) = bot.set_my_commands(Command::bot_commands()).await {
        tracing::warn!(error = %e, "setting bot commands");
    }
    let handler = dptree::entry()
        .branch(Update::filter_message().filter_command::<Command>().endpoint(on_command))
        .branch(Update::filter_callback_query().endpoint(on_callback));
    Dispatcher::builder(bot, handler).dependencies(dptree::deps![ctx]).default_handler(|_| async {}).build().dispatch().await;
}

fn no_preview() -> LinkPreviewOptions {
    LinkPreviewOptions { is_disabled: true, url: None, prefer_small_media: false, prefer_large_media: false, show_above_text: false }
}

async fn reply(bot: &Bot, chat: ChatId, html: String, kb: Option<InlineKeyboardMarkup>) -> ResponseResult<()> {
    let mut req = bot.send_message(chat, html).parse_mode(ParseMode::Html).link_preview_options(no_preview());
    if let Some(kb) = kb {
        req = req.reply_markup(kb);
    }
    req.await?;
    Ok(())
}

async fn on_command(bot: Bot, msg: Message, cmd: Command, ctx: Arc<BotCtx>) -> ResponseResult<()> {
    let chat = msg.chat.id;
    match cmd {
        Command::Start => {
            let prefs = ctx.store.subscribe_chat(chat.0).await.map_err(internal)?;
            let text = format!(
                "<b>Vett</b> screens every new Solana pool against your rules, drops obvious risks with a reason, \
                 and alerts you to the ones worth a look. Every number links to its data.\n\n\
                 You're subscribed with the <b>{}</b> preset, {} alerts. Pick a preset:\n\n{}",
                preset_name(prefs.preset),
                level_name(&prefs.min_action),
                PRESET_HELP
            );
            reply(&bot, chat, text, Some(rules_keyboard(&prefs))).await
        }
        Command::Rules => {
            let prefs = match ctx.store.chat(chat.0).await.map_err(internal)? {
                Some(p) => p,
                None => ctx.store.subscribe_chat(chat.0).await.map_err(internal)?,
            };
            reply(&bot, chat, rules_text(&prefs), Some(rules_keyboard(&prefs))).await
        }
        Command::Vett(arg) => vett_command(&bot, chat, arg.trim(), &ctx).await,
        Command::Status => reply(&bot, chat, status_text(&ctx).await, None).await,
        Command::Stop => {
            ctx.store.unsubscribe_chat(chat.0).await.map_err(internal)?;
            reply(&bot, chat, "Alerts paused. /start to resume.".into(), None).await
        }
        Command::Forget => {
            let text = if ctx.store.forget_chat(chat.0).await.map_err(internal)? {
                "Done. Your chat ID, preset and alert settings are deleted and you won't get alerts. /start to begin again."
            } else {
                "Nothing stored for this chat."
            };
            reply(&bot, chat, text.into(), None).await
        }
        Command::Help => reply(&bot, chat, html_escape(&Command::descriptions().to_string()), None).await,
    }
}

async fn on_callback(bot: Bot, q: CallbackQuery, ctx: Arc<BotCtx>) -> ResponseResult<()> {
    bot.answer_callback_query(q.id.clone()).await?;
    let (Some(data), Some(chat)) = (q.data.as_deref(), q.message.as_ref().map(|m| m.chat().id)) else { return Ok(()) };
    if let Some(p) = data.strip_prefix("preset:") {
        if let Ok(preset) = Preset::from_str(p) {
            ctx.store.subscribe_chat(chat.0).await.map_err(internal)?;
            ctx.store.set_chat_preset(chat.0, preset).await.map_err(internal)?;
        }
    } else if let Some(level) = data.strip_prefix("level:") {
        if level == "buy" || level == "watch" {
            ctx.store.subscribe_chat(chat.0).await.map_err(internal)?;
            ctx.store.set_chat_min_action(chat.0, level).await.map_err(internal)?;
        }
    } else if let Some(mint) = data.strip_prefix("vett:") {
        return vett_mint(&bot, chat, mint, &ctx).await;
    } else {
        return Ok(());
    }
    if let Some(prefs) = ctx.store.chat(chat.0).await.map_err(internal)? {
        reply(&bot, chat, rules_text(&prefs), Some(rules_keyboard(&prefs))).await?;
    }
    Ok(())
}

async fn vett_command(bot: &Bot, chat: ChatId, arg: &str, ctx: &BotCtx) -> ResponseResult<()> {
    if arg.is_empty() {
        return reply(bot, chat, "Usage: <code>/vett &lt;mint address or ticker&gt;</code>".into(), None).await;
    }
    if solana_sdk::pubkey::Pubkey::from_str(arg).is_ok() {
        return vett_mint(bot, chat, arg, ctx).await;
    }
    // Ticker: resolve through CoinGecko pool search, deepest pool per token, exact symbol matches first.
    let query = arg.trim_start_matches('$');
    let found = match ctx.engine.cg.search_pools(query, Some(NETWORK)).await {
        Ok(r) => r,
        Err(e) => return reply(bot, chat, format!("Search failed: {}", html_escape(&e.to_string())), None).await,
    };
    let mut best: HashMap<String, (String, f64, String)> = HashMap::new();
    for p in &found.body.data {
        let Some(base_id) = p.rel_id("base_token") else { continue };
        let mint = vett_core::coingecko::types::split_id(base_id).1.to_string();
        let symbol = found
            .body
            .included(base_id)
            .and_then(|t| t.attributes.get("symbol").and_then(|s| s.as_str()).map(str::to_string))
            .unwrap_or_else(|| p.attributes.name.split(" / ").next().unwrap_or("?").to_string());
        let reserve = num(p.attributes.reserve_in_usd.as_ref()).unwrap_or(0.0);
        let dex = p.rel_id("dex").unwrap_or("?").to_string();
        let e = best.entry(mint).or_insert((symbol.clone(), reserve, dex.clone()));
        if reserve > e.1 {
            *e = (symbol, reserve, dex);
        }
    }
    let mut cands: Vec<(String, String, f64, String)> = best.into_iter().map(|(m, (s, r, d))| (m, s, r, d)).collect();
    let exact: Vec<_> = cands.iter().filter(|c| c.1.eq_ignore_ascii_case(query)).cloned().collect();
    if !exact.is_empty() {
        cands = exact;
    }
    cands.sort_by(|a, b| b.2.total_cmp(&a.2));
    match cands.len() {
        0 => reply(bot, chat, format!("No Solana pools found for <b>{}</b>.", html_escape(query)), None).await,
        1 => vett_mint(bot, chat, &cands[0].0, ctx).await,
        _ => {
            let rows: Vec<Vec<InlineKeyboardButton>> = cands
                .iter()
                .take(6)
                .map(|(mint, sym, res, dex)| {
                    vec![InlineKeyboardButton::callback(format!("{sym} · ${} · {dex}", short_usd(*res)), format!("vett:{mint}"))]
                })
                .collect();
            reply(
                bot,
                chat,
                format!("Several tokens match <b>{}</b>. Which one?", html_escape(query)),
                Some(InlineKeyboardMarkup::new(rows)),
            )
            .await
        }
    }
}

async fn vett_mint(bot: &Bot, chat: ChatId, mint: &str, ctx: &BotCtx) -> ResponseResult<()> {
    let preset = ctx.store.chat(chat.0).await.ok().flatten().map(|c| c.preset).unwrap_or(Preset::Balanced);
    bot.send_chat_action(chat, teloxide::types::ChatAction::Typing).await.ok();
    match ctx.engine.vet(mint, None, &Rules::preset(preset), VetOpts::default()).await {
        Ok(v) => send_card(bot, chat, &v, false).await,
        Err(e) => reply(bot, chat, format!("Couldn't vet <code>{}</code>: {}", html_escape(mint), html_escape(&e.to_string())), None).await,
    }
}

/// The verdict card: decision, key numbers, the checks that matter, links.
pub async fn send_card(bot: &Bot, chat: ChatId, v: &Vetting, is_alert: bool) -> ResponseResult<()> {
    let (icon, action) = match v.decision.action {
        Action::Buy => ("🟢", "BUY-ELIGIBLE"),
        Action::Watch => ("🟡", "WATCH"),
        Action::Skip => ("🔴", "SKIP"),
    };
    let f = &v.facts;
    let liq = f.value::<Option<f64>>("pool.reserve_usd").flatten().map(|r| format!("${}", short_usd(r))).unwrap_or("?".into());
    let top10 = f.value::<f64>("holders.top10_pct").map(|p| format!("{p:.0}%")).unwrap_or("?".into());
    let dev = f.value::<f64>("dev.holding_pct_onchain").map(|p| format!("{p:.1}%")).unwrap_or("?".into());
    let tx = f.value::<u64>("pool.tx_1h").map(|n| n.to_string()).unwrap_or("?".into());
    let age = f.value::<i64>("pool.age_minutes").map(age_text).unwrap_or("?".into());

    let mut s = String::new();
    if is_alert {
        s.push_str("<i>New pool alert</i>\n");
    }
    s.push_str(&format!(
        "{icon} <b>{}</b> ({}) · <b>{action}</b> · score {}/100\n",
        html_escape(v.symbol.as_deref().unwrap_or("?")),
        html_escape(v.name.as_deref().unwrap_or("?")),
        v.score
    ));
    s.push_str(&format!("liq {liq} · top-10 {top10} · dev {dev} · {tx} tx/1h · age {age}\n"));
    if let Some(r) = v.decision.reasons.first() {
        s.push_str(&format!("→ {}\n", html_escape(r)));
    }
    s.push('\n');
    let ranked = v
        .checks
        .iter()
        .filter(|c| matches!(c.status, Status::Fail | Status::Warn))
        .chain(v.checks.iter().filter(|c| c.status == Status::Pass));
    for c in ranked.take(7) {
        let mark = match c.status {
            Status::Fail => "❌",
            Status::Warn => "⚠️",
            _ => "✅",
        };
        s.push_str(&format!("{mark} {}: {}\n", html_escape(&c.label), html_escape(&c.detail)));
    }
    if let Some(n) = v.judgments.as_ref().and_then(|j| j.narrative.clone()) {
        s.push_str(&format!("Theme: {}\n", html_escape(&n.replace('_', " "))));
    }
    let gt = v.pool_address.as_deref().map(|p| links::gt_pool(NETWORK, p)).unwrap_or_else(|| links::gt_token(NETWORK, &v.mint));
    s.push_str(&format!(
        "\n<a href=\"{gt}\">GeckoTerminal</a> · <a href=\"{}\">Solscan</a> · <code>{}</code>\n<i>{} preset · data: CoinGecko, Solana RPC, Jev</i>",
        links::solscan_token(&v.mint),
        v.mint,
        preset_name(v.preset)
    ));
    reply(bot, chat, s, None).await
}

async fn status_text(ctx: &BotCtx) -> String {
    let mut s = String::from("<b>Vett status</b>\n");
    if let Ok(c) = ctx.store.counts_since(now() - 86_400).await {
        s.push_str(&format!(
            "Last 24h: {} tokens seen · {} buy · {} watch · {} skip · {} queued\n",
            c.seen, c.buy, c.watch, c.skip, c.pending
        ));
    }
    match &ctx.registry {
        Some(reg) => match reg.state().await {
            Ok(Some(st)) => s.push_str(&format!(
                "Onchain track record: {} verdicts in {} batches on the <a href=\"{}\">vett_registry</a> program ({}).\n",
                st.verdict_count,
                st.batch_count,
                reg.explorer_account(&reg.program_id.to_string()),
                reg.cluster
            )),
            _ => s.push_str("Onchain registry: not initialized.\n"),
        },
        None => s.push_str("Onchain registry: disabled.\n"),
    }
    s
}

const PRESET_HELP: &str = "• <b>Degen</b>: liquidity ≥ $3k, top-10 ≤ 60%, buy at score 60\n\
• <b>Balanced</b>: liquidity ≥ $8k, top-10 ≤ 45%, dev ≤ 8%, buy at 75\n\
• <b>Strict</b>: liquidity ≥ $25k, top-10 ≤ 30%, dev ≤ 3%, buy at 85\n\
All presets drop live mint/freeze authority, risky Token-2022 extensions and honeypot patterns.";

fn rules_text(p: &ChatPrefs) -> String {
    let r = Rules::preset(p.preset);
    format!(
        "<b>Your rules</b> ({} preset, {} alerts{})\n\
         • mint & freeze authority revoked: required\n\
         • liquidity ≥ ${}\n\
         • top-10 holders ≤ {:.0}%\n\
         • developer holding ≤ {:.0}%\n\
         • ≥ {} trades in the last hour\n\
         • vetted once the token is {} min old\n\
         • buy-eligible at score ≥ {}",
        preset_name(p.preset),
        level_name(&p.min_action),
        if p.active { "" } else { ", paused" },
        short_usd(r.min_liquidity_usd),
        r.max_top10_pct,
        r.max_dev_holding_pct,
        r.min_tx_1h,
        r.min_age_minutes,
        r.min_buy_score
    )
}

fn rules_keyboard(p: &ChatPrefs) -> InlineKeyboardMarkup {
    let mark = |on: bool, label: &str| if on { format!("● {label}") } else { label.to_string() };
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(mark(p.preset == Preset::Degen, "Degen"), "preset:degen"),
            InlineKeyboardButton::callback(mark(p.preset == Preset::Balanced, "Balanced"), "preset:balanced"),
            InlineKeyboardButton::callback(mark(p.preset == Preset::Strict, "Strict"), "preset:strict"),
        ],
        vec![
            InlineKeyboardButton::callback(mark(p.min_action == "buy", "Buy alerts only"), "level:buy"),
            InlineKeyboardButton::callback(mark(p.min_action == "watch", "Buy + watch"), "level:watch"),
        ],
    ])
}

fn preset_name(p: Preset) -> &'static str {
    match p {
        Preset::Degen => "Degen",
        Preset::Balanced => "Balanced",
        Preset::Strict => "Strict",
    }
}

fn level_name(l: &str) -> &'static str {
    if l == "watch" { "buy + watch" } else { "buy-only" }
}

fn short_usd(v: f64) -> String {
    if v >= 1e6 {
        format!("{:.1}M", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.1}k", v / 1e3)
    } else {
        format!("{v:.0}")
    }
}

fn age_text(min: i64) -> String {
    if min < 60 {
        format!("{min}m")
    } else if min < 48 * 60 {
        format!("{}h", min / 60)
    } else {
        format!("{}d", min / 1440)
    }
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn internal(e: anyhow::Error) -> teloxide::RequestError {
    teloxide::RequestError::Io(std::io::Error::other(e.to_string()).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(short_usd(18_400.0), "18.4k");
        assert_eq!(short_usd(3_263_463.0), "3.3M");
        assert_eq!(age_text(42), "42m");
        assert_eq!(age_text(300), "5h");
        assert_eq!(html_escape("a<b>&"), "a&lt;b&gt;&amp;");
    }
}
