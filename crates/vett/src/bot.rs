//! Telegram bot (teloxide): alerts from the scout, /rules with presets, /vett on demand.
//!
//! Each chat picks a preset and an alert level. The scout gathers evidence once per token;
//! every chat's verdict is judged from that evidence in memory, with no extra API calls.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions, MessageId, ParseMode, ReplyParameters};
use teloxide::utils::command::BotCommands;
use vett_core::coingecko::types::num;
use vett_core::engine::{Action, Engine, Evidence, Preset, Stage, Status, VetOpts, Vetting, judge};
use vett_core::facts::links;

use crate::autopilot::Autopilot;
use crate::bot_autopilot;
use crate::registry::Registry;
use crate::store::{AlertReport, AlertRow, ChatPrefs, Store, now};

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
    #[command(description = "paper portfolio that follows your Cleared calls (private chat)")]
    Autopilot,
    #[command(description = "sell an Autopilot position: /sell <ticker, mint or all>")]
    Sell(String),
    #[command(description = "send SOL out of your agent wallet: /withdraw <address> [amount]")]
    Withdraw(String),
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
    pub autopilot: Option<Arc<Autopilot>>,
}

/// Sends scout alerts to subscribed chats.
#[derive(Clone)]
pub struct Notifier {
    pub bot: Bot,
    pub store: Store,
    pub autopilot: Option<Arc<Autopilot>>,
}

impl Notifier {
    /// Judges `ev` with each active chat's rules and alerts the chats whose level it meets,
    /// at most once per chat and token. Alerted tokens are followed up:
    /// - WATCH: turns BUY-ELIGIBLE → a buy alert; upgraded or failed → the watch message is deleted.
    /// - BUY: fails a later look → a "no longer eligible" reply to the alert, with the reasons.
    ///
    /// Returns whether any chat still holds an open BUY or WATCH alert (worth another look).
    pub async fn notify(&self, ev: &Evidence, stage: Stage) -> bool {
        let chats = match self.store.active_chats().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "active chats");
                return false;
            }
        };
        let mut open = false;
        type RulesKey = (Preset, bool, Option<u32>, Option<u64>, Option<i32>);
        let mut by_rules: HashMap<RulesKey, Vetting> = HashMap::new();
        for chat in chats {
            let key = (chat.preset, chat.block_pumpfun, chat.age_min, chat.liq_min.map(f64::to_bits), chat.buy_score);
            let v = by_rules.entry(key).or_insert_with(|| judge(ev, stage, &chat.rules()));
            let id = ChatId(chat.chat_id);
            let action = v.decision.action;
            let prev = match self.store.alert(chat.chat_id, &v.mint).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "read alert");
                    continue;
                }
            };
            match prev {
                Some(a) if a.action == "watch" => match action {
                    Action::Watch => open = true,
                    Action::Buy => {
                        let msg = match send_card(&self.bot, id, v, true).await {
                            Ok(m) => Some(m.id.0),
                            Err(e) => {
                                tracing::warn!(chat = chat.chat_id, error = %e, "upgrade alert send failed");
                                None
                            }
                        };
                        delete_quietly(&self.bot, id, a.message_id).await;
                        let _ = self.store.upgrade_alert(chat.chat_id, v, msg).await;
                        if let Some(ap) = &self.autopilot {
                            bot_autopilot::spawn_buy(ap.clone(), self.bot.clone(), id, msg, v.clone());
                        }
                        open = true;
                        tracing::info!(chat = chat.chat_id, mint = %v.mint, "watch upgraded to buy");
                    }
                    Action::Skip => {
                        delete_quietly(&self.bot, id, a.message_id).await;
                        let _ = self.store.close_watch(chat.chat_id, &v.mint).await;
                        tracing::info!(chat = chat.chat_id, mint = %v.mint, "watch dropped, message deleted");
                    }
                },
                Some(a) if a.action == "buy" => {
                    if action == Action::Skip {
                        let reason = v.decision.reasons.first().cloned().unwrap_or_default();
                        if let Err(e) = send_dropped(&self.bot, id, v, &a).await {
                            tracing::warn!(chat = chat.chat_id, error = %e, "drop notice send failed");
                        }
                        let _ = self.store.drop_alert(chat.chat_id, &v.mint, &reason).await;
                        if let Some(ap) = &self.autopilot {
                            bot_autopilot::spawn_sell_on_drop(ap.clone(), self.bot.clone(), id, v.mint.clone(), reason.clone());
                        }
                        tracing::info!(chat = chat.chat_id, mint = %v.mint, %reason, "buy alert no longer eligible");
                    } else {
                        open = true;
                        // Still BUY-ELIGIBLE: retry an Autopilot buy that failed to land last time.
                        if action == Action::Buy
                            && let Some(ap) = &self.autopilot
                            && ap.last_buy_failed(chat.chat_id, &v.mint).await
                        {
                            tracing::info!(chat = chat.chat_id, mint = %v.mint, "retrying autopilot buy that failed to land");
                            bot_autopilot::spawn_buy(ap.clone(), self.bot.clone(), id, a.message_id, v.clone());
                        }
                    }
                }
                Some(_) => {}
                None if chat.wants(action) => match self.store.record_alert(chat.chat_id, v).await {
                    Ok(true) => match send_card(&self.bot, id, v, true).await {
                        Ok(m) => {
                            let _ = self.store.set_alert_message(chat.chat_id, &v.mint, m.id.0).await;
                            open = true;
                            if action == Action::Buy
                                && let Some(ap) = &self.autopilot
                            {
                                bot_autopilot::spawn_buy(ap.clone(), self.bot.clone(), id, Some(m.id.0), v.clone());
                            }
                        }
                        Err(e) => tracing::warn!(chat = chat.chat_id, error = %e, "alert send failed"),
                    },
                    Ok(false) => {}
                    Err(e) => tracing::warn!(error = %e, "record alert"),
                },
                None => {}
            }
        }
        open
    }

    /// Token ages (minutes) at which some subscriber, or the scout itself (`base`), wants a
    /// look, ascending: each token is vetted at each of them until it fails outright.
    pub async fn look_ages(&self, base: u32) -> Vec<u32> {
        let mut ages: Vec<u32> = self.store.active_chats().await.unwrap_or_default().iter().map(|c| c.rules().min_age_minutes).collect();
        ages.push(base);
        ages.sort_unstable();
        ages.dedup();
        ages
    }

    /// The cheap screen: as loose as the loosest subscriber, so no chat misses a token another
    /// chat's rules would have dropped. Token age isn't screened; looks are scheduled by age.
    pub async fn screen_rules(&self) -> vett_core::engine::Rules {
        let mut r = vett_core::engine::Rules::preset(Preset::Degen);
        r.min_age_minutes = 0;
        for c in self.store.active_chats().await.unwrap_or_default() {
            let cr = c.rules();
            r.min_liquidity_usd = r.min_liquidity_usd.min(cr.min_liquidity_usd);
            r.max_top10_pct = r.max_top10_pct.max(cr.max_top10_pct);
            r.max_dev_holding_pct = r.max_dev_holding_pct.max(cr.max_dev_holding_pct);
            r.max_dust_buy_share = r.max_dust_buy_share.max(cr.max_dust_buy_share);
        }
        r
    }
}

/// Bots can delete their own messages for 48 hours; older ones just stay.
async fn delete_quietly(bot: &Bot, chat: ChatId, message_id: Option<i32>) {
    if let Some(m) = message_id {
        let _ = bot.delete_message(chat, MessageId(m)).await;
    }
}

/// Replies to a BUY alert whose token failed a follow-up look.
async fn send_dropped(bot: &Bot, chat: ChatId, v: &Vetting, alert: &AlertRow) -> ResponseResult<Message> {
    let mins = (now() - alert.sent_at).max(0) / 60;
    let price_now = v.facts.value::<Option<f64>>("pool.price_usd").flatten();
    let change = match (alert.price_usd, price_now) {
        (Some(a), Some(b)) if a > 0.0 => format!(", price {} since the alert", pct_change(b / a - 1.0)),
        _ => String::new(),
    };
    let mut s = format!(
        "⚠️ <b>{}</b> is no longer eligible ({mins} min after the alert{change}).\n",
        html_escape(v.symbol.as_deref().unwrap_or("?"))
    );
    for c in v.checks.iter().filter(|c| c.status == Status::Fail).take(3) {
        s.push_str(&format!("❌ {}: {}\n", html_escape(&c.label), html_escape(&c.detail)));
    }
    let mut req = bot.send_message(chat, s).parse_mode(ParseMode::Html).link_preview_options(no_preview());
    if let Some(m) = alert.message_id {
        req = req.reply_parameters(ReplyParameters::new(MessageId(m)).allow_sending_without_reply());
    }
    req.await
}

fn pct_change(x: f64) -> String {
    format!("{}{:.0}%", if x >= 0.0 { "+" } else { "−" }, (x * 100.0).abs())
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

pub fn no_preview() -> LinkPreviewOptions {
    LinkPreviewOptions { is_disabled: true, url: None, prefer_small_media: false, prefer_large_media: false, show_above_text: false }
}

async fn reply(bot: &Bot, chat: ChatId, html: String, kb: Option<InlineKeyboardMarkup>) -> ResponseResult<()> {
    send(bot, chat, html, kb).await.map(|_| ())
}

async fn send(bot: &Bot, chat: ChatId, html: String, kb: Option<InlineKeyboardMarkup>) -> ResponseResult<Message> {
    let mut req = bot.send_message(chat, html).parse_mode(ParseMode::Html).link_preview_options(no_preview());
    if let Some(kb) = kb {
        req = req.reply_markup(kb);
    }
    req.await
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
        Command::Status => reply(&bot, chat, status_text(&ctx, chat).await, None).await,
        Command::Stop => {
            ctx.store.unsubscribe_chat(chat.0).await.map_err(internal)?;
            reply(&bot, chat, "Alerts paused. /start to resume.".into(), None).await
        }
        Command::Autopilot | Command::Sell(_) | Command::Withdraw(_) => {
            let Some(ap) = ctx.autopilot.as_deref() else {
                return reply(&bot, chat, "Autopilot isn't enabled on this Vett server.".into(), None).await;
            };
            if !msg.chat.is_private() {
                return reply(&bot, chat, bot_autopilot::PRIVATE_ONLY.into(), None).await;
            }
            match cmd {
                Command::Autopilot => {
                    let preset = ctx.store.chat(chat.0).await.ok().flatten().map(|c| c.preset).unwrap_or(Preset::Balanced);
                    match bot_autopilot::panel(ap, chat.0, preset, "main").await {
                        Ok((text, kb)) => reply(&bot, chat, text, Some(kb)).await,
                        Err(e) => reply(&bot, chat, format!("Autopilot error: {}", html_escape(&e.to_string())), None).await,
                    }
                }
                Command::Sell(arg) => {
                    bot.send_chat_action(chat, teloxide::types::ChatAction::Typing).await.ok();
                    reply(&bot, chat, bot_autopilot::sell_command(ap, chat.0, &arg).await, None).await
                }
                Command::Withdraw(arg) => {
                    let (text, kb) = bot_autopilot::withdraw_command(ap, chat.0, &arg).await;
                    reply(&bot, chat, text, kb).await
                }
                _ => Ok(()),
            }
        }
        Command::Forget => {
            if let Some(ap) = ctx.autopilot.as_deref()
                && let Err(e) = ap.forget(chat.0).await
            {
                return reply(&bot, chat, format!("Not forgotten: {}", html_escape(&e.to_string())), None).await;
            }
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
    } else if let Some(v) = data.strip_prefix("pumpfun:") {
        ctx.store.subscribe_chat(chat.0).await.map_err(internal)?;
        ctx.store.set_chat_block_pumpfun(chat.0, v == "hide").await.map_err(internal)?;
    } else if data == "rules:custom" || data == "rules:main" {
        ctx.store.subscribe_chat(chat.0).await.map_err(internal)?;
        return show_rules(&bot, &q, chat, &ctx, data == "rules:custom").await;
    } else if let Some(rest) = data.strip_prefix("ov:") {
        ctx.store.subscribe_chat(chat.0).await.map_err(internal)?;
        let (field, value) = rest.split_once(':').unwrap_or((rest, "0"));
        let v: f64 = value.parse().unwrap_or(0.0);
        let column = match field {
            "age" if v == 0.0 || AGE_CHOICES.contains(&(v as u32)) => Some("age_min"),
            "liq" if v == 0.0 || LIQ_CHOICES.contains(&v) => Some("liq_min"),
            "score" if v == 0.0 || SCORE_CHOICES.contains(&(v as i32)) => Some("buy_score"),
            _ => None,
        };
        if field == "reset" {
            ctx.store.clear_chat_overrides(chat.0).await.map_err(internal)?;
        } else if let Some(c) = column {
            ctx.store.set_chat_override(chat.0, c, (v != 0.0).then_some(v)).await.map_err(internal)?;
        }
        return show_rules(&bot, &q, chat, &ctx, true).await;
    } else if let Some(rest) = data.strip_prefix("ap:").or_else(|| data.strip_prefix("wd:")) {
        let Some(ap) = ctx.autopilot.as_deref() else { return Ok(()) };
        let Some(m) = q.message.as_ref() else { return Ok(()) };
        if !m.chat().is_private() {
            return reply(&bot, chat, bot_autopilot::PRIVATE_ONLY.into(), None).await;
        }
        if data.starts_with("wd:") {
            let text = if rest == "cancel" { "Withdrawal cancelled.".to_string() } else { bot_autopilot::on_withdraw(ap, chat.0, rest).await };
            bot.edit_message_text(chat, m.id(), text).parse_mode(ParseMode::Html).link_preview_options(no_preview()).await?;
            return Ok(());
        }
        let (field, value) = rest.split_once(':').unwrap_or((rest, "0"));
        let view = match bot_autopilot::on_setting(ap, chat.0, field, value).await {
            Ok(v) => v,
            Err(e) => return reply(&bot, chat, format!("Autopilot error: {}", html_escape(&e.to_string())), None).await,
        };
        let preset = ctx.store.chat(chat.0).await.ok().flatten().map(|c| c.preset).unwrap_or(Preset::Balanced);
        if let Ok((text, kb)) = bot_autopilot::panel(ap, chat.0, preset, view).await {
            // Editing to identical text fails harmlessly (e.g. Refresh with nothing changed).
            let _ = bot.edit_message_text(chat, m.id(), text).parse_mode(ParseMode::Html).link_preview_options(no_preview()).reply_markup(kb).await;
        }
        return Ok(());
    } else if let Some(mint) = data.strip_prefix("vett:") {
        return vett_mint(&bot, chat, mint, &ctx).await;
    } else {
        return Ok(());
    }
    show_rules(&bot, &q, chat, &ctx, false).await
}

/// Redraws the rules message the button belongs to (main or customize view).
async fn show_rules(bot: &Bot, q: &CallbackQuery, chat: ChatId, ctx: &BotCtx, custom: bool) -> ResponseResult<()> {
    let Some(prefs) = ctx.store.chat(chat.0).await.map_err(internal)? else { return Ok(()) };
    let kb = if custom { custom_keyboard(&prefs) } else { rules_keyboard(&prefs) };
    match q.message.as_ref() {
        // Editing to identical text fails harmlessly.
        Some(m) => {
            let _ = bot
                .edit_message_text(chat, m.id(), rules_text(&prefs))
                .parse_mode(ParseMode::Html)
                .link_preview_options(no_preview())
                .reply_markup(kb)
                .await;
            Ok(())
        }
        None => reply(bot, chat, rules_text(&prefs), Some(kb)).await,
    }
}

const AGE_CHOICES: [u32; 5] = [5, 60, 360, 1440, 4320];
const LIQ_CHOICES: [f64; 4] = [5_000.0, 25_000.0, 50_000.0, 150_000.0];
const SCORE_CHOICES: [i32; 4] = [70, 80, 85, 90];

/// ⚙️ Customize: override the preset's minimum age, liquidity and BUY score.
fn custom_keyboard(p: &ChatPrefs) -> InlineKeyboardMarkup {
    let mark = |on: bool, label: String| if on { format!("● {label}") } else { label };
    let preset = vett_core::engine::Rules::preset(p.preset);
    let age = |m: u32| vett_core::engine::checks::age_text(m as i64);
    let mut rows = vec![
        vec![InlineKeyboardButton::callback(mark(p.age_min.is_none(), format!("Age: preset ({})", age(preset.min_age_minutes))), "ov:age:0")],
        AGE_CHOICES.iter().map(|&m| InlineKeyboardButton::callback(mark(p.age_min == Some(m), age(m)), format!("ov:age:{m}"))).collect(),
        vec![InlineKeyboardButton::callback(
            mark(p.liq_min.is_none(), format!("Liquidity: preset (${})", short_usd(preset.min_liquidity_usd))),
            "ov:liq:0",
        )],
        LIQ_CHOICES
            .iter()
            .map(|&l| InlineKeyboardButton::callback(mark(p.liq_min == Some(l), format!("${}", short_usd(l))), format!("ov:liq:{l}")))
            .collect(),
        vec![InlineKeyboardButton::callback(mark(p.buy_score.is_none(), format!("Cleared at score: preset ({})", preset.min_buy_score)), "ov:score:0")],
        SCORE_CHOICES
            .iter()
            .map(|&s| InlineKeyboardButton::callback(mark(p.buy_score == Some(s), format!("≥ {s}")), format!("ov:score:{s}")))
            .collect(),
    ];
    if p.customized() {
        rows.push(vec![InlineKeyboardButton::callback("Reset to the preset", "ov:reset:0")]);
    }
    rows.push(vec![InlineKeyboardButton::callback("« Back", "rules:main")]);
    InlineKeyboardMarkup::new(rows)
}

async fn vett_command(bot: &Bot, chat: ChatId, arg: &str, ctx: &BotCtx) -> ResponseResult<()> {
    if arg.is_empty() {
        return reply(bot, chat, "Usage: <code>/vett &lt;mint address or ticker&gt;</code>".into(), None).await;
    }
    if solana_sdk::pubkey::Pubkey::from_str(arg).is_ok() {
        return vett_mint(bot, chat, arg, ctx).await;
    }
    // Ticker: resolve through CoinGecko pool search. Rank by real trading (24h volume), not liquidity:
    // copycats often park large fake liquidity in a pool nobody trades. CoinGecko-listed tokens go first.
    let query = arg.trim_start_matches('$');
    let found = match ctx.engine.cg.search_pools(query, Some(NETWORK)).await {
        Ok(r) => r,
        Err(e) => return reply(bot, chat, format!("Search failed: {}", html_escape(&e.to_string())), None).await,
    };
    struct Cand {
        mint: String,
        symbol: String,
        listed: bool,
        volume_24h: f64,
        liquidity: f64,
    }
    let mut by_mint: HashMap<String, Cand> = HashMap::new();
    for p in &found.body.data {
        let Some(base_id) = p.rel_id("base_token") else { continue };
        let mint = vett_core::coingecko::types::split_id(base_id).1.to_string();
        let base = found.body.included(base_id).map(|t| &t.attributes);
        let symbol = base
            .and_then(|a| a.get("symbol").and_then(|s| s.as_str()).map(str::to_string))
            .unwrap_or_else(|| p.attributes.name.split(" / ").next().unwrap_or("?").to_string());
        let listed = base.and_then(|a| a.get("coingecko_coin_id")).is_some_and(|v| v.is_string());
        let c = by_mint.entry(mint.clone()).or_insert(Cand { mint, symbol, listed, volume_24h: 0.0, liquidity: 0.0 });
        c.volume_24h += num(p.attributes.volume_usd.h24.as_ref()).unwrap_or(0.0);
        c.liquidity = c.liquidity.max(num(p.attributes.reserve_in_usd.as_ref()).unwrap_or(0.0));
    }
    let mut cands: Vec<Cand> = by_mint.into_values().collect();
    if cands.iter().any(|c| c.symbol.eq_ignore_ascii_case(query)) {
        cands.retain(|c| c.symbol.eq_ignore_ascii_case(query));
    }
    cands.sort_by(|a, b| b.listed.cmp(&a.listed).then(b.volume_24h.total_cmp(&a.volume_24h)));
    match cands.len() {
        0 => reply(bot, chat, format!("No Solana pools found for <b>{}</b>.", html_escape(query)), None).await,
        1 => vett_mint(bot, chat, &cands[0].mint, ctx).await,
        _ => {
            let rows: Vec<Vec<InlineKeyboardButton>> = cands
                .iter()
                .take(6)
                .map(|c| {
                    let label = format!(
                        "{}{} · vol ${} · liq ${} · {}",
                        if c.listed { "✓ " } else { "" },
                        c.symbol,
                        short_usd(c.volume_24h),
                        short_usd(c.liquidity),
                        short_mint(&c.mint)
                    );
                    vec![InlineKeyboardButton::callback(label, format!("vett:{}", c.mint))]
                })
                .collect();
            reply(
                bot,
                chat,
                format!(
                    "Several tokens are called <b>{}</b>. Ranked by 24h trading volume; ✓ = listed on CoinGecko. Which one?",
                    html_escape(query)
                ),
                Some(InlineKeyboardMarkup::new(rows)),
            )
            .await
        }
    }
}

fn short_mint(m: &str) -> String {
    if m.len() > 10 { format!("{}…{}", &m[..4], &m[m.len() - 4..]) } else { m.to_string() }
}

async fn vett_mint(bot: &Bot, chat: ChatId, mint: &str, ctx: &BotCtx) -> ResponseResult<()> {
    let rules = ctx.store.chat(chat.0).await.ok().flatten().map(|c| c.rules()).unwrap_or_default();
    bot.send_chat_action(chat, teloxide::types::ChatAction::Typing).await.ok();
    match ctx.engine.vet(mint, None, &rules, VetOpts::default()).await {
        Ok(v) => send_card(bot, chat, &v, false).await.map(|_| ()),
        Err(e) => reply(bot, chat, format!("Couldn't vet <code>{}</code>: {}", html_escape(mint), html_escape(&e.to_string())), None).await,
    }
}

/// The verdict card: decision, key numbers, the checks that matter, links.
pub async fn send_card(bot: &Bot, chat: ChatId, v: &Vetting, is_alert: bool) -> ResponseResult<Message> {
    let (icon, action) = match v.decision.action {
        Action::Buy => ("🟢", Action::Buy.label()),
        Action::Watch => ("🟡", Action::Watch.label()),
        Action::Skip => ("🔴", Action::Skip.label()),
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
    // Shareable guarded-buy Blink, when the Blinks server is reachable publicly over HTTPS.
    let blink = std::env::var("VETT_PUBLIC_URL")
        .ok()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| u.starts_with("https://"))
        .map(|u| format!(" · <a href=\"{}\">Blink</a>", crate::blinks::dial_to_link(&u, &v.mint)))
        .unwrap_or_default();
    s.push_str(&format!(
        "\n<a href=\"{gt}\">GeckoTerminal</a> · <a href=\"{}\">Solscan</a>{blink} · <code>{}</code>\n<i>{} preset · data: CoinGecko, Solana RPC, Jev</i>",
        links::solscan_token(&v.mint),
        v.mint,
        preset_name(v.preset)
    ));
    send(bot, chat, s, None).await
}

async fn status_text(ctx: &BotCtx, chat: ChatId) -> String {
    let mut s = String::from("<b>Vett status</b>\n");
    if let Ok(c) = ctx.store.counts_since(now() - 86_400).await {
        s.push_str(&format!(
            "Last 24h: {} tokens seen · {} cleared · {} monitor · {} rejected · {} queued\n",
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
    if let Ok(rows) = ctx.store.report_card(chat.0, now() - 7 * 86_400).await {
        s.push('\n');
        s.push_str(&report_card_text(&rows));
    }
    if let Some(ap) = ctx.autopilot.as_deref() {
        let since = now() - 7 * 86_400;
        for (paper, title) in [(false, "Autopilot (live), last 7 days"), (true, "Autopilot (paper), last 7 days")] {
            if let Ok(p) = ap.pnl(chat.0, since, paper).await {
                let text = bot_autopilot::pnl_text(&p);
                if !text.is_empty() {
                    s.push_str(&format!("\n<b>{title}</b>\n{text}\n"));
                }
            }
        }
        if let Ok(b) = ap.blocked_report(chat.0, since).await {
            let text = bot_autopilot::blocked_text(&b);
            if !text.is_empty() {
                s.push_str(&format!("{text}\n"));
            }
        }
    }
    s
}

/// What happened after a BUY alert, as a fraction: −1 when the liquidity was pulled.
fn outcome_change(r: &AlertReport, horizon: &str) -> Option<(f64, bool)> {
    let (_, price, reserve) = r.outcomes.iter().find(|(h, _, _)| h == horizon)?;
    if let (Some(then), Some(now)) = (r.reserve_usd, reserve)
        && then > 0.0
        && *now < then * 0.2
    {
        return Some((-1.0, true));
    }
    match (r.price_usd, price) {
        (Some(a), Some(b)) if a > 0.0 => Some((b / a - 1.0, false)),
        _ => None,
    }
}

/// Did alerts carrying the "early holders cashed out" warning do worse? Median change per
/// horizon, flagged vs not, wherever both groups have a measurement.
fn flag_comparison(rows: &[AlertReport]) -> String {
    let median = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let mut s = String::new();
    for h in ["1h", "6h", "24h"] {
        let group = |flag: bool| -> Vec<f64> {
            rows.iter().filter(|r| r.early_flag == Some(flag)).filter_map(|r| outcome_change(r, h).map(|(c, _)| c)).collect()
        };
        let (yes, no) = (group(true), group(false));
        if yes.is_empty() || no.is_empty() {
            continue;
        }
        if s.is_empty() {
            s.push_str("\"Early holders cashed out\" warning, median change:\n");
        }
        s.push_str(&format!(
            "  {h}: flagged {} ({}) vs not flagged {} ({})\n",
            pct_change(median(yes.clone())),
            yes.len(),
            pct_change(median(no.clone())),
            no.len()
        ));
    }
    s
}

fn report_card_text(rows: &[AlertReport]) -> String {
    if rows.is_empty() {
        return "<b>Your Cleared calls, last 7 days</b>: none yet.".into();
    }
    let mut s = format!("<b>Your Cleared calls, last 7 days</b>: {}\n", rows.len());
    for h in ["1h", "6h", "24h"] {
        let mut changes: Vec<f64> = Vec::new();
        let mut pulled = 0;
        for r in rows {
            if let Some((c, p)) = outcome_change(r, h) {
                changes.push(c);
                pulled += p as usize;
            }
        }
        if changes.is_empty() {
            continue;
        }
        let up = changes.iter().filter(|c| **c > 0.0).count();
        changes.sort_by(f64::total_cmp);
        let median = changes[changes.len() / 2];
        s.push_str(&format!(
            "After {h} ({} measured): {up} up · {} down{} · median {}\n",
            changes.len(),
            changes.len() - up,
            if pulled > 0 { format!(" ({pulled} with liquidity pulled)") } else { String::new() },
            pct_change(median)
        ));
    }
    s.push_str(&flag_comparison(rows));
    let dropped = rows.iter().filter(|r| r.dropped).count();
    if dropped > 0 {
        s.push_str(&format!("Flagged \"no longer eligible\" by a follow-up: {dropped}\n"));
    }
    s.push_str("Latest (⚠️ flagged by a follow-up, 💸 early holders cashed out):\n");
    for r in rows.iter().take(6) {
        let parts: Vec<String> = ["1h", "6h", "24h"]
            .iter()
            .filter_map(|h| outcome_change(r, h).map(|(c, p)| format!("{h} {}", if p { "LP pulled".into() } else { pct_change(c) })))
            .collect();
        s.push_str(&format!(
            "• <a href=\"{}\">{}</a>{}{}: {}\n",
            links::gt_token(NETWORK, &r.mint),
            html_escape(r.symbol.as_deref().unwrap_or("?")),
            if r.dropped { " ⚠️" } else { "" },
            if r.early_flag == Some(true) { " 💸" } else { "" },
            if parts.is_empty() { "not measured yet".to_string() } else { parts.join(" · ") }
        ));
    }
    s
}

const PRESET_HELP: &str = "• <b>Degen</b>: tokens 1 h to 3 days old, liquidity ≥ $25k, top-10 ≤ 30%, dev ≤ 3%, cleared at score 80\n\
• <b>Balanced</b>: tokens 6 h to 7 days old, liquidity ≥ $50k, top-10 ≤ 25%, dev ≤ 2%, cleared at 85\n\
• <b>Strict</b>: tokens 3 to 30 days old that survived their launch, liquidity ≥ $150k, top-10 ≤ 20%, dev ≤ 1%, cleared at 90\n\
All presets drop live mint/freeze authority, risky Token-2022 extensions and honeypot patterns. You can also hide pump\u{200B}.fun launches.";

fn rules_text(p: &ChatPrefs) -> String {
    let r = p.rules();
    format!(
        "<b>Your rules</b> ({} preset{}, {} alerts{})\n\
         • mint & freeze authority revoked: required\n\
         • liquidity ≥ ${}\n\
         • top-10 holders ≤ {:.0}%\n\
         • developer holding ≤ {:.0}%\n\
         • ≥ {} trades in the last hour, at most {:.0}% of buys under $1\n\
         • token {} to {} old\n\
         • GeckoTerminal trust score ≥ {:.0} ({})\n\
         • pump\u{200B}.fun launches: {}\n\
         • cleared at score ≥ {}",
        preset_name(p.preset),
        if p.customized() { ", customized" } else { "" },
        level_name(&p.min_action),
        if p.active { "" } else { ", paused" },
        short_usd(r.min_liquidity_usd),
        r.max_top10_pct,
        r.max_dev_holding_pct,
        r.min_tx_1h,
        r.max_dust_buy_share * 100.0,
        vett_core::engine::checks::age_text(r.min_age_minutes as i64),
        vett_core::engine::checks::age_text((r.max_pool_age_hours * 60.0) as i64),
        r.min_gt_score,
        if r.gt_score_hard { "required" } else { "shown, not scored" },
        if r.block_pumpfun { "hidden" } else { "shown" },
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
            InlineKeyboardButton::callback(mark(p.min_action == "buy", "Cleared only"), "level:buy"),
            InlineKeyboardButton::callback(mark(p.min_action == "watch", "Cleared + monitor"), "level:watch"),
        ],
        vec![
            InlineKeyboardButton::callback(mark(!p.block_pumpfun, "Show pump.fun"), "pumpfun:show"),
            InlineKeyboardButton::callback(mark(p.block_pumpfun, "Hide pump.fun"), "pumpfun:hide"),
        ],
        vec![InlineKeyboardButton::callback(if p.customized() { "⚙️ Customize values (custom)" } else { "⚙️ Customize values" }, "rules:custom")],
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
    if l == "watch" { "cleared + monitor" } else { "cleared-only" }
}

fn short_usd(v: f64) -> String {
    let s = if v >= 1e6 {
        format!("{:.1}M", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.1}k", v / 1e3)
    } else {
        format!("{v:.0}")
    };
    s.replace(".0M", "M").replace(".0k", "k")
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

    fn alert(flag: Option<bool>, price_1h: f64, reserve_1h: f64) -> AlertReport {
        AlertReport {
            mint: "M".into(),
            symbol: Some("S".into()),
            price_usd: Some(1.0),
            reserve_usd: Some(10_000.0),
            dropped: false,
            early_flag: flag,
            outcomes: vec![("1h".into(), Some(price_1h), Some(reserve_1h))],
        }
    }

    #[test]
    fn report_card_compares_flagged_alerts() {
        let rows = vec![
            alert(Some(true), 0.5, 4_000.0),   // −50%
            alert(Some(true), 0.0, 100.0),     // liquidity pulled: −100%
            alert(Some(false), 1.2, 12_000.0), // +20%
            alert(None, 3.0, 10_000.0),        // no data: in totals, not in the comparison
        ];
        let text = report_card_text(&rows);
        assert!(text.contains("After 1h (4 measured): 2 up · 2 down (1 with liquidity pulled)"), "{text}");
        assert!(text.contains("1h: flagged −50% (2) vs not flagged +20% (1)"), "{text}");
        assert!(text.contains("💸"), "{text}");
    }
}
