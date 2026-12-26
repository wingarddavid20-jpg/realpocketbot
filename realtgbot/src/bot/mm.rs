//! Admin-only Market Maker Telegram panel and quoting loop.
//!
//! Every entry point checks `ADMIN_USER_ID`. The loop is bound to the network
//! selected at Start so Testnet and Mainnet never run at the same time.

use std::{sync::Arc, time::Duration};

use teloxide::{
    prelude::*,
    types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ParseMode},
};
use tokio::sync::{watch, RwLock};
use tracing::{error, info, warn};
use zeroize::Zeroizing;

use super::{
    handlers::{edit_or_send, format_usd, send_typing},
    state::BotState,
};
use crate::{
    config::Network,
    mm::{
        self, apply_budget, apply_safety_revert, build_quote_plan, circuit_breaker_tripped,
        cost_per_million, drawdown_triggered, evaluate_shield, format_all_settings,
        format_session_runtime, format_signed_usd, is_mm_admin, is_post_only_cross_error,
        min_notional_warning, next_consecutive_mm_errors, position_stop_triggered,
        queue_rejump_blocked, safety_revert_ready, session_runtime_ms, should_recenter,
        should_replace_quote, signed_position_qty, stop_exit_price, MmParams, PriceWindow,
        QuoteMode, QuoteOrder, QuotePlan, SessionFill, SessionFillAccumulator, ShieldDecision,
        DEFAULT_MARKET, FAST_MOVE_COOLDOWN_S,
    },
    mm_feed::{binance_symbol_for_base, feed_http_client, fetch_binance_mid},
    trading::{MarketInfo, OpenLimitOrder, TradeHistoryRecord, TradingClient},
};

const SHIELD_POLL_MS: u64 = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmInputField {
    Budget,
    OrderSize,
    MaxInventory,
    SessionLoss,
    DailyLoss,
    EntryEdge,
    ExitEdge,
    InventorySkew,
    StopLoss,
    StaleCancel,
    BinanceMove,
    FastMove,
    VolPause,
    TrendGuard,
    TrendFilter,
    Recenter,
    Refresh,
    Cooldown,
    Turnover,
    CostAlert,
    SafetyRevert,
}

#[derive(Debug, Clone)]
pub struct MmStatus {
    pub running: bool,
    pub paused: bool,
    pub pause_reason: String,
    pub network: Option<Network>,
    pub bid: Option<String>,
    pub ask: Option<String>,
    pub position_qty: f64,
    pub position_usd: f64,
    pub session_volume: f64,
    pub fills: u64,
    pub start_equity: f64,
    pub current_equity: f64,
    pub last_status: String,
    pub feed_label: String,
    pub cost_per_m: Option<f64>,
    pub started_at_ms: i64,
    pub stopped_at_ms: i64,
    pub market_symbol: String,
}

impl Default for MmStatus {
    fn default() -> Self {
        Self {
            running: false,
            paused: false,
            pause_reason: String::new(),
            network: None,
            bid: None,
            ask: None,
            position_qty: 0.0,
            position_usd: 0.0,
            session_volume: 0.0,
            fills: 0,
            start_equity: 0.0,
            current_equity: 0.0,
            last_status: "Stopped".into(),
            feed_label: "Real mid".into(),
            cost_per_m: None,
            started_at_ms: 0,
            stopped_at_ms: 0,
            market_symbol: String::new(),
        }
    }
}

struct MmRuntime {
    params: MmParams,
    status: MmStatus,
    input: Option<(ChatId, MmInputField)>,
    stop_tx: Option<watch::Sender<bool>>,
    account_id: String,
    indexer_id: Option<String>,
    user_key: Option<Zeroizing<String>>,
    chat_id: Option<ChatId>,
    panel_message_id: Option<MessageId>,
    live_panel_active: bool,
    last_panel_text: String,
    started_at_ms: i64,
    window: PriceWindow,
    quote_ref_price: f64,
    last_replace_ms: i64,
    fast_move_until_ms: i64,
    using_binance: bool,
    utc_day: String,
    day_start_equity: f64,
    cost_alerted: bool,
    safety_reverted: bool,
    fill_acc: SessionFillAccumulator,
    stopped_at_ms: i64,
}

impl Default for MmRuntime {
    fn default() -> Self {
        Self {
            params: MmParams::default(),
            status: MmStatus::default(),
            input: None,
            stop_tx: None,
            account_id: String::new(),
            indexer_id: None,
            user_key: None,
            chat_id: None,
            panel_message_id: None,
            live_panel_active: false,
            last_panel_text: String::new(),
            started_at_ms: 0,
            window: PriceWindow::new(),
            quote_ref_price: 0.0,
            last_replace_ms: 0,
            fast_move_until_ms: 0,
            using_binance: false,
            utc_day: String::new(),
            day_start_equity: 0.0,
            cost_alerted: false,
            safety_reverted: false,
            fill_acc: SessionFillAccumulator::new(),
            stopped_at_ms: 0,
        }
    }
}

pub struct MmStore {
    inner: RwLock<MmRuntime>,
    http: reqwest::Client,
}

impl MmStore {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(MmRuntime::default()),
            http: feed_http_client(),
        }
    }

    pub async fn params(&self) -> MmParams {
        self.inner.read().await.params.clone()
    }

    pub async fn status(&self) -> MmStatus {
        self.inner.read().await.status.clone()
    }

    pub async fn is_running(&self) -> bool {
        self.inner.read().await.status.running
    }

    pub async fn set_input(&self, chat_id: ChatId, field: MmInputField) {
        self.inner.write().await.input = Some((chat_id, field));
    }

    pub async fn take_input(&self, chat_id: ChatId) -> Option<MmInputField> {
        let mut guard = self.inner.write().await;
        match guard.input {
            Some((id, field)) if id == chat_id => {
                guard.input = None;
                Some(field)
            }
            _ => None,
        }
    }

    pub async fn clear_input(&self, chat_id: ChatId) {
        let mut guard = self.inner.write().await;
        if matches!(guard.input, Some((id, _)) if id == chat_id) {
            guard.input = None;
        }
    }

    pub async fn remember_panel(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        live_panel_active: bool,
        text: &str,
    ) {
        let mut guard = self.inner.write().await;
        guard.chat_id = Some(chat_id);
        guard.panel_message_id = Some(message_id);
        guard.live_panel_active = live_panel_active;
        guard.last_panel_text = text.to_string();
    }

    pub async fn panel_message_id(&self) -> Option<MessageId> {
        self.inner.read().await.panel_message_id
    }

    pub async fn set_live_panel_active(&self, active: bool) {
        self.inner.write().await.live_panel_active = active;
    }
}

fn reject_non_admin() -> &'static str {
    "⛔ Market Maker is admin-only."
}

async fn require_admin(bot: &Bot, chat_id: ChatId, user_id: u64, state: &BotState) -> bool {
    if is_mm_admin(state.config.admin_user_id, user_id) {
        true
    } else {
        if mm::mm_feature_enabled(state.config.admin_user_id) {
            let _ = bot.send_message(chat_id, reject_non_admin()).await;
        }
        false
    }
}

fn running_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            "🛑 Stop & Cancel All",
            "mm:stop",
        )],
        vec![
            InlineKeyboardButton::callback("🔄 Refresh", "mm:refresh"),
            InlineKeyboardButton::callback("⚙️ Advanced", "mm:adv"),
            InlineKeyboardButton::callback("⬅️ Back", "menu:main"),
        ],
    ])
}

fn ready_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback("▶️ Start Auto", "mm:start")],
        vec![
            InlineKeyboardButton::callback("✏️ Change Setup", "mm:setup"),
            InlineKeyboardButton::callback("⚙️ Advanced", "mm:adv"),
        ],
        vec![InlineKeyboardButton::callback("⬅️ Back", "menu:main")],
    ])
}

fn budget_step_keyboard(budget_usd: f64) -> InlineKeyboardMarkup {
    let mut rows = vec![
        vec![
            InlineKeyboardButton::callback("$20", "mm:bud:20"),
            InlineKeyboardButton::callback("$50", "mm:bud:50"),
            InlineKeyboardButton::callback("$100", "mm:bud:100"),
        ],
        vec![
            InlineKeyboardButton::callback("$200", "mm:bud:200"),
            InlineKeyboardButton::callback("$500", "mm:bud:500"),
            InlineKeyboardButton::callback("Custom", "mm:budc"),
        ],
    ];
    if budget_usd > 0.0 {
        rows.push(vec![InlineKeyboardButton::callback(
            format!("Skip (Keep ${budget_usd:.0})"),
            "mm:budskip",
        )]);
    }
    rows.push(vec![InlineKeyboardButton::callback("⬅️ Back", "menu:main")]);
    InlineKeyboardMarkup::new(rows)
}

fn live_panel_refresh_due(now_ms: i64, last_edit_ms: i64, fills_or_volume_changed: bool) -> bool {
    if last_edit_ms <= 0 {
        return true;
    }
    let elapsed = now_ms.saturating_sub(last_edit_ms);
    if fills_or_volume_changed {
        elapsed >= 3_000
    } else {
        elapsed >= 5_000
    }
}

fn advanced_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback("💵 Order Size", "mm:sz"),
            InlineKeyboardButton::callback("📦 Max Inventory", "mm:inv"),
        ],
        vec![
            InlineKeyboardButton::callback("🛑 Session Loss", "mm:loss"),
            InlineKeyboardButton::callback("📅 Daily Loss", "mm:dloss"),
        ],
        vec![
            InlineKeyboardButton::callback("📈 Entry Edge", "mm:entry"),
            InlineKeyboardButton::callback("📉 Exit Edge", "mm:exit"),
        ],
        vec![
            InlineKeyboardButton::callback("↔️ Inventory Skew", "mm:skew"),
            InlineKeyboardButton::callback("🎯 Stop Loss", "mm:sl"),
        ],
        vec![
            InlineKeyboardButton::callback("🛡 Binance Shield", "mm:bnc"),
            InlineKeyboardButton::callback("⚡ Fast-Move Pull", "mm:fast"),
        ],
        vec![
            InlineKeyboardButton::callback("🌪 Vol Pause", "mm:vol"),
            InlineKeyboardButton::callback("📐 Trend Guard", "mm:trg"),
        ],
        vec![
            InlineKeyboardButton::callback("🌊 Trend Filter", "mm:trf"),
            InlineKeyboardButton::callback("🧊 Stale Cancel", "mm:stale"),
        ],
        vec![
            InlineKeyboardButton::callback("🎯 Recenter", "mm:rec"),
            InlineKeyboardButton::callback("⏱ Refresh", "mm:int"),
        ],
        vec![
            InlineKeyboardButton::callback("⏳ Cooldown", "mm:cd"),
            InlineKeyboardButton::callback("📊 Turnover Cap", "mm:to"),
        ],
        vec![
            InlineKeyboardButton::callback("💸 Cost Alert", "mm:cost"),
            InlineKeyboardButton::callback("♻️ Safety Revert", "mm:safe"),
        ],
        vec![InlineKeyboardButton::callback(
            "📋 View All Settings",
            "mm:view",
        )],
        vec![InlineKeyboardButton::callback(
            "♻️ Reset to Auto Defaults",
            "mm:reset",
        )],
        vec![InlineKeyboardButton::callback("⬅️ Back", "mm:ready")],
    ])
}

fn preset_keyboard(
    prefix: &str,
    values: &[&str],
    custom: &str,
    back: &str,
) -> InlineKeyboardMarkup {
    let mut row = Vec::new();
    let mut rows = Vec::new();
    for value in values {
        row.push(InlineKeyboardButton::callback(
            (*value).to_string(),
            format!("{prefix}:{value}"),
        ));
        if row.len() == 4 {
            rows.push(std::mem::take(&mut row));
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows.push(vec![InlineKeyboardButton::callback("✏️ Custom", custom)]);
    rows.push(vec![InlineKeyboardButton::callback("⬅️ Back", back)]);
    InlineKeyboardMarkup::new(rows)
}

fn state_label(status: &MmStatus) -> String {
    if status.running && status.paused {
        let reason = if status.pause_reason.is_empty() {
            status.last_status.as_str()
        } else {
            status.pause_reason.as_str()
        };
        format!("⏸ PAUSED ({reason})")
    } else if status.running {
        "🟢 RUNNING".into()
    } else {
        "⏹ STOPPED".into()
    }
}

fn format_panel(
    network: Network,
    params: &MmParams,
    status: &MmStatus,
    rules_warning: Option<&str>,
) -> String {
    let run_network = status.network.unwrap_or(network);
    let pnl = status.current_equity - status.start_equity;
    let bid = status.bid.as_deref().unwrap_or("—");
    let ask = status.ask.as_deref().unwrap_or("—");
    let cost = match status.cost_per_m {
        Some(v) => format!("${v:.2}"),
        None => "—".into(),
    };
    let runtime = session_runtime_line(status).unwrap_or_else(|| "—".into());
    let mut text = format!(
        "🤖 *Market Maker*\n\
         {}\n\n\
         • State: *{}*\n\
         • Network: *{}*\n\
         • Strategy: *Auto (Best)*\n\
         • Market: *{}*\n\
         • Budget: *${:.2}*\n\
         • Reference: *{}*\n\n\
         • Resting bid: `{}`\n\
         • Resting ask: `{}`\n\
         • Net Position: `{:.6}` (~${})\n\
         • Session Volume: *${}*\n\
         • Fills: *{}*\n\
         • Runtime: *{}*\n\
         • Equity: *${}* → *${}* · Session PnL *${:.2}*\n\
         • Cost / $1M vol: *{}*\n\
         • Last: {}",
        run_network.badge(),
        state_label(status),
        mm::network_lock_label(run_network),
        params.market_symbol,
        params.budget_usd,
        status.feed_label,
        bid,
        ask,
        status.position_qty,
        format_usd(status.position_usd),
        format_usd(status.session_volume),
        status.fills,
        runtime,
        format_usd(status.start_equity),
        format_usd(status.current_equity),
        pnl,
        cost,
        status.last_status,
    );
    if status.running && run_network != network {
        text.push_str(&format!(
            "\n\n⚠️ MM is running on *{}*. Your menu is on *{}*. Stop MM before switching networks.",
            run_network.badge(),
            network.badge()
        ));
    }
    if let Some(warn) = rules_warning {
        text.push_str(&format!("\n\n⚠️ {warn}"));
    }
    text.push_str("\n\nTest on 🧪 TESTNET first, then run 🟢 MAINNET with small size.");
    text
}

async fn selected_market(trading: &TradingClient, params: &MmParams) -> Option<MarketInfo> {
    let markets = trading.get_markets().await;
    markets.into_iter().find(|m| {
        (!params.market_id.is_empty() && m.market_id.eq_ignore_ascii_case(&params.market_id))
            || m.short_name.eq_ignore_ascii_case(&params.short_name)
            || m.symbol.eq_ignore_ascii_case(&params.market_symbol)
    })
}

async fn ensure_default_market(state: &BotState, user_id: u64) {
    let network = state.network_for(user_id).await;
    let trading = state.client(network);
    let mut params = state.mm.params().await;
    if selected_market(trading, &params).await.is_some() && !params.market_id.is_empty() {
        return;
    }
    let markets = trading.get_markets().await;
    let chosen = markets
        .iter()
        .find(|m| m.short_name == DEFAULT_MARKET)
        .or_else(|| markets.first());
    if let Some(m) = chosen {
        params.market_id = m.market_id.clone();
        params.market_symbol = m.symbol.clone();
        params.short_name = m.short_name.clone();
        state.mm.inner.write().await.params = params;
    }
}

async fn preview_feed_label(state: &BotState, user_id: u64, params: &MmParams) -> String {
    if state.mm.is_running().await {
        return state.mm.status().await.feed_label;
    }
    let network = state.network_for(user_id).await;
    let base = selected_market(state.client(network), params)
        .await
        .map(|m| m.base_asset)
        .unwrap_or_else(|| params.short_name.to_ascii_uppercase());
    match binance_symbol_for_base(&base) {
        Some(symbol) => {
            if fetch_binance_mid(&state.mm.http, &symbol).await.is_some() {
                format!("Binance {symbol}")
            } else {
                format!("Real mid (Binance {symbol} unavailable)")
            }
        }
        None => "Real mid".into(),
    }
}

async fn present_mm_message(
    bot: &Bot,
    chat_id: ChatId,
    message_id: Option<MessageId>,
    text: &str,
    keyboard: InlineKeyboardMarkup,
) -> ResponseResult<MessageId> {
    if let Some(mid) = message_id {
        let res = bot
            .edit_message_text(chat_id, mid, text)
            .reply_markup(keyboard.clone())
            .parse_mode(ParseMode::Markdown)
            .await;
        match res {
            Ok(_) => return Ok(mid),
            Err(ref e) => {
                let err_str = e.to_string();
                if err_str.contains("message is not modified") {
                    return Ok(mid);
                }
                warn!("edit_message_text markdown error: {e}, retrying without parse_mode");
                let res_plain = bot
                    .edit_message_text(chat_id, mid, text)
                    .reply_markup(keyboard.clone())
                    .await;
                match res_plain {
                    Ok(_) => return Ok(mid),
                    Err(ref ep) => {
                        if ep.to_string().contains("message is not modified") {
                            return Ok(mid);
                        }
                    }
                }
            }
        }
    }

    match bot
        .send_message(chat_id, text)
        .reply_markup(keyboard.clone())
        .parse_mode(ParseMode::Markdown)
        .await
    {
        Ok(sent) => Ok(sent.id),
        Err(_) => {
            let sent = bot
                .send_message(chat_id, text)
                .reply_markup(keyboard)
                .await?;
            Ok(sent.id)
        }
    }
}

fn format_budget_step(network: Network, budget_usd: f64) -> String {
    format!(
        "🤖 *Market Maker*\n\
         {}\n\n\
         *Step 1 of 2 · Set Budget*\n\
         Current budget: *${:.2}*\n\n\
         Pick a preset, tap Custom, or Skip to keep the current amount.",
        network.badge(),
        budget_usd
    )
}

fn format_market_step(network: Network, budget_usd: f64) -> String {
    format!(
        "🤖 *Market Maker*\n\
         {}\n\n\
         *Step 2 of 2 · Pick Market*\n\
         Budget: *${:.2}*\n\n\
         Pick a live market on this network.",
        network.badge(),
        budget_usd
    )
}

fn format_ready_panel(network: Network, params: &MmParams) -> String {
    format!(
        "🤖 *Market Maker*\n\
         {}\n\n\
         *Ready to Start*\n\
         • Network: *{}*\n\
         • Strategy: *Auto (Best)*\n\
         • Market: *{}*\n\
         • Budget: *${:.2}*\n\n\
         Tap Start Auto to begin quoting.",
        network.badge(),
        mm::network_lock_label(network),
        params.market_symbol,
        params.budget_usd
    )
}

async fn show_budget_step(
    bot: &Bot,
    chat_id: ChatId,
    message_id: Option<MessageId>,
    user_id: u64,
    state: &BotState,
) -> ResponseResult<()> {
    if !require_admin(bot, chat_id, user_id, state).await {
        return Ok(());
    }
    let network = state.network_for(user_id).await;
    let params = state.mm.params().await;
    let text = format_budget_step(network, params.budget_usd);
    let mid = present_mm_message(
        bot,
        chat_id,
        message_id,
        &text,
        budget_step_keyboard(params.budget_usd),
    )
    .await?;
    state.mm.remember_panel(chat_id, mid, false, &text).await;
    Ok(())
}

async fn show_ready_panel(
    bot: &Bot,
    chat_id: ChatId,
    message_id: Option<MessageId>,
    user_id: u64,
    state: &BotState,
) -> ResponseResult<()> {
    if !require_admin(bot, chat_id, user_id, state).await {
        return Ok(());
    }
    ensure_default_market(state, user_id).await;
    let network = state.network_for(user_id).await;
    let params = state.mm.params().await;
    let text = format_ready_panel(network, &params);
    let mid = present_mm_message(bot, chat_id, message_id, &text, ready_keyboard()).await?;
    state.mm.remember_panel(chat_id, mid, false, &text).await;
    Ok(())
}

pub async fn show_panel(
    bot: &Bot,
    chat_id: ChatId,
    message_id: Option<MessageId>,
    user_id: u64,
    state: &BotState,
) -> ResponseResult<()> {
    if !require_admin(bot, chat_id, user_id, state).await {
        return Ok(());
    }
    ensure_default_market(state, user_id).await;
    let network = state.network_for(user_id).await;
    let trading = state.client(network);
    let params = state.mm.params().await;
    let status = state.mm.status().await;
    if status.running {
        let warning = selected_market(trading, &params)
            .await
            .and_then(|m| min_notional_warning(params.order_size_usd, m.mm_rules()));
        let text = format_panel(network, &params, &status, warning.as_deref());
        let mid = present_mm_message(bot, chat_id, message_id, &text, running_keyboard()).await?;
        state.mm.remember_panel(chat_id, mid, true, &text).await;
        return Ok(());
    }
    show_ready_panel(bot, chat_id, message_id, user_id, state).await
}

async fn show_advanced(
    bot: &Bot,
    chat_id: ChatId,
    message_id: Option<MessageId>,
    user_id: u64,
    state: &BotState,
) -> ResponseResult<()> {
    if !require_admin(bot, chat_id, user_id, state).await {
        return Ok(());
    }
    let params = state.mm.params().await;
    let text = format!(
        "⚙️ *MM Advanced*\n\
         Auto (Best) defaults are already loaded. Override a knob only if you need to.\n\n\
         Size *${:.2}* · Inventory *${:.2}*\n\
         Session loss *${:.2}* · Daily loss *${:.2}*\n\
         Entry *{:.2} bps* · Exit *{:.2} bps* · Skew *{:.2} bps*\n\
         Stop *{:.1} bps* · Refresh *{:.1}s*",
        params.order_size_usd,
        params.max_inventory_usd,
        params.max_loss_usd,
        params.daily_loss_usd,
        params.entry_edge_bps,
        params.exit_edge_bps,
        params.inventory_skew_bps,
        params.stop_loss_bps,
        params.refresh_interval_s,
    );
    let mid = present_mm_message(bot, chat_id, message_id, &text, advanced_keyboard()).await?;
    state.mm.set_live_panel_active(false).await;
    if let Some(existing) = state.mm.panel_message_id().await {
        if existing == mid {
            // Keep the stored panel id, but pause live edits while Advanced is open.
        }
    } else {
        state.mm.remember_panel(chat_id, mid, false, &text).await;
    }
    Ok(())
}

fn parse_budget_command(args: &str) -> Option<Result<f64, String>> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = if lower == "budget" {
        ""
    } else if let Some(value) = lower.strip_prefix("budget ") {
        value.trim()
    } else {
        return Some(Err(
            "Usage: `/mm`, `/mm status`, `/mm stop`, or `/mm budget 20`".into(),
        ));
    };
    if rest.is_empty() {
        return Some(Err("prompt-custom".into()));
    }
    match parse_positive(rest) {
        Some(v) => Some(Ok(v)),
        None => Some(Err("Budget must be a positive USD amount.".into())),
    }
}

async fn set_budget_and_show(
    bot: &Bot,
    chat_id: ChatId,
    message_id: Option<MessageId>,
    user_id: u64,
    state: &BotState,
    budget: f64,
) -> ResponseResult<()> {
    if state.mm.is_running().await {
        bot.send_message(chat_id, "Stop MM before changing budget.")
            .await?;
        return show_panel(bot, chat_id, message_id, user_id, state).await;
    }
    {
        let mut guard = state.mm.inner.write().await;
        apply_budget(&mut guard.params, budget);
    }
    show_market_picker(bot, chat_id, message_id, user_id, state).await
}

pub async fn cmd_mm(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    state: &BotState,
    args: &str,
) -> ResponseResult<()> {
    if !require_admin(bot, chat_id, user_id, state).await {
        return Ok(());
    }
    let trimmed = args.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "stop" {
        if !state.mm.is_running().await {
            bot.send_message(chat_id, "Market Maker is not currently running.")
                .await?;
            return Ok(());
        }
        stop_mm(bot, chat_id, user_id, state, "Stopped by admin.").await;
        return Ok(());
    }
    if lower == "status" || (trimmed.is_empty() && state.mm.is_running().await) {
        // Always send a fresh panel at the bottom and retarget live edits there.
        return show_panel(bot, chat_id, None, user_id, state).await;
    }
    match parse_budget_command(args) {
        None => {
            if state.mm.is_running().await {
                show_panel(bot, chat_id, None, user_id, state).await
            } else {
                show_budget_step(bot, chat_id, None, user_id, state).await
            }
        }
        Some(Ok(budget)) => set_budget_and_show(bot, chat_id, None, user_id, state, budget).await,
        Some(Err(msg)) if msg == "prompt-custom" => {
            if state.mm.is_running().await {
                bot.send_message(chat_id, "Stop MM before changing budget.")
                    .await?;
                show_panel(bot, chat_id, None, user_id, state).await
            } else {
                state.mm.set_input(chat_id, MmInputField::Budget).await;
                show_budget_step(bot, chat_id, None, user_id, state).await?;
                bot.send_message(chat_id, "Send the MM budget in USD, e.g. 20 or 200.")
                    .await?;
                Ok(())
            }
        }
        Some(Err(msg)) => {
            bot.send_message(chat_id, msg)
                .parse_mode(ParseMode::Markdown)
                .await?;
            if state.mm.is_running().await {
                show_panel(bot, chat_id, None, user_id, state).await
            } else {
                show_budget_step(bot, chat_id, None, user_id, state).await
            }
        }
    }
}

async fn show_market_picker(
    bot: &Bot,
    chat_id: ChatId,
    message_id: Option<MessageId>,
    user_id: u64,
    state: &BotState,
) -> ResponseResult<()> {
    let network = state.network_for(user_id).await;
    let params = state.mm.params().await;
    let markets = state.client(network).get_markets().await;
    let mut rows = Vec::new();
    let mut row = Vec::new();
    for m in markets {
        row.push(InlineKeyboardButton::callback(
            m.base_asset.clone(),
            format!("mm:m:{}", m.short_name),
        ));
        if row.len() == 3 {
            rows.push(std::mem::take(&mut row));
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows.push(vec![InlineKeyboardButton::callback(
        "⬅️ Back to Budget",
        "mm:setup",
    )]);
    let text = format_market_step(network, params.budget_usd);
    let mid = present_mm_message(
        bot,
        chat_id,
        message_id,
        &text,
        InlineKeyboardMarkup::new(rows),
    )
    .await?;
    state.mm.remember_panel(chat_id, mid, false, &text).await;
    Ok(())
}

async fn apply_market(state: &BotState, user_id: u64, short: &str) {
    let network = state.network_for(user_id).await;
    if let Some(id) = state.client(network).resolve_market(short) {
        if let Some(info) = state.client(network).market_info(&id) {
            let mut guard = state.mm.inner.write().await;
            guard.params.market_id = info.market_id;
            guard.params.market_symbol = info.symbol;
            guard.params.short_name = info.short_name;
        }
    }
}

fn parse_number(text: &str) -> Option<f64> {
    let cleaned = text.trim().trim_start_matches('$').replace(',', "");
    cleaned.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_positive(text: &str) -> Option<f64> {
    parse_number(text).filter(|v| *v > 0.0)
}

fn field_allows_zero(field: MmInputField) -> bool {
    !matches!(
        field,
        MmInputField::Budget
            | MmInputField::OrderSize
            | MmInputField::MaxInventory
            | MmInputField::SessionLoss
            | MmInputField::DailyLoss
            | MmInputField::Refresh
    )
}

fn field_allows_negative(field: MmInputField) -> bool {
    matches!(field, MmInputField::ExitEdge)
}

fn apply_field(params: &mut MmParams, field: MmInputField, value: f64) -> Result<(), String> {
    match field {
        MmInputField::Budget => apply_budget(params, value),
        MmInputField::OrderSize => params.order_size_usd = value,
        MmInputField::MaxInventory => params.max_inventory_usd = value,
        MmInputField::SessionLoss => {
            let cap = params.budget_usd.max(0.01);
            if value > cap + 1e-9 {
                return Err(format!(
                    "Session loss can be at most 100% of budget (${cap:.2})."
                ));
            }
            params.max_loss_usd = value;
        }
        MmInputField::DailyLoss => {
            let cap = params.budget_usd.max(0.01);
            if value > cap + 1e-9 {
                return Err(format!(
                    "Daily loss can be at most 100% of budget (${cap:.2})."
                ));
            }
            params.daily_loss_usd = value;
        }
        MmInputField::EntryEdge => params.entry_edge_bps = value.max(0.0),
        MmInputField::ExitEdge => params.exit_edge_bps = value,
        MmInputField::InventorySkew => params.inventory_skew_bps = value.max(0.0),
        MmInputField::StopLoss => params.stop_loss_bps = value.max(0.0),
        MmInputField::StaleCancel => params.stale_quote_cancel_bps = value.max(0.0),
        MmInputField::BinanceMove => params.cancel_on_binance_move_bps = value.max(0.0),
        MmInputField::FastMove => params.fast_move_bps = value.max(0.0),
        MmInputField::VolPause => params.vol_pause_bps = value.max(0.0),
        MmInputField::TrendGuard => params.trend_guard_bps = value.max(0.0),
        MmInputField::TrendFilter => params.trend_filter_bps = value.max(0.0),
        MmInputField::Recenter => params.recenter_min_move_bps = value.max(0.0),
        MmInputField::Refresh => params.refresh_interval_s = value.clamp(0.5, 60.0),
        MmInputField::Cooldown => params.queue_rejump_cooldown_s = value.max(0.0),
        MmInputField::Turnover => params.turnover_cap_usd = value.max(0.0),
        MmInputField::CostAlert => params.cost_alert_per_m = value.max(0.0),
        MmInputField::SafetyRevert => params.safety_revert_per_m = value.max(0.0),
    }
    Ok(())
}

pub async fn handle_custom_input(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    state: &BotState,
    text: &str,
    user_msg_id: MessageId,
) -> ResponseResult<bool> {
    let Some(field) = state.mm.take_input(chat_id).await else {
        return Ok(false);
    };
    if !is_mm_admin(state.config.admin_user_id, user_id) {
        return Ok(true);
    }
    if matches!(field, MmInputField::Budget) && state.mm.is_running().await {
        bot.send_message(chat_id, "Stop the Market Maker before changing budget.")
            .await?;
        show_panel(bot, chat_id, None, user_id, state).await?;
        return Ok(true);
    }
    let parsed = parse_number(text);
    let valid = parsed.filter(|v| {
        if field_allows_negative(field) {
            true
        } else if field_allows_zero(field) {
            *v >= 0.0
        } else {
            *v > 0.0
        }
    });
    let Some(value) = valid else {
        state.mm.set_input(chat_id, field).await;
        bot.send_message(
            chat_id,
            "Send a valid number, or tap Back on the MM panel. Use 0 to turn a guard off.",
        )
        .await?;
        return Ok(true);
    };
    {
        let mut guard = state.mm.inner.write().await;
        if let Err(e) = apply_field(&mut guard.params, field, value) {
            drop(guard);
            bot.send_message(chat_id, e).await?;
            show_advanced(bot, chat_id, None, user_id, state).await?;
            return Ok(true);
        }
    }
    if matches!(field, MmInputField::Budget) {
        let _ = bot.delete_message(chat_id, user_msg_id).await;
        let mid = state.mm.panel_message_id().await;
        show_market_picker(bot, chat_id, mid, user_id, state).await?;
    } else {
        let mid = state.mm.panel_message_id().await;
        show_advanced(bot, chat_id, mid, user_id, state).await?;
    }
    Ok(true)
}

async fn resolve_mm_account(
    state: &BotState,
    user_id: u64,
    network: Network,
) -> Result<(String, Option<String>, Option<Zeroizing<String>>), String> {
    if state.is_connected_on(user_id, network).await {
        let active = state.active_account(user_id).await?;
        if active.network != network {
            return Err("Active account network mismatch.".into());
        }
        let encrypted = state.active_wallet_key(user_id).await?;
        let key =
            crate::crypto::decrypt_user_key(&state.config.encryption_key, user_id, &encrypted)
                .map_err(|e| e.to_string())?;
        return Ok((active.account_id, active.indexer_account_id, Some(key)));
    }

    let trading = state.client(network);
    let account_id = trading.get_effective_account_id().await;
    if account_id.trim().is_empty() {
        return Err(format!(
            "Connect the {} wallet or configure the admin fallback account before starting MM.",
            network.display_name()
        ));
    }
    Ok((account_id.clone(), Some(account_id), None))
}

async fn start_mm(
    bot: &Bot,
    chat_id: ChatId,
    message_id: Option<MessageId>,
    user_id: u64,
    state_arc: Arc<BotState>,
) -> ResponseResult<()> {
    let state = state_arc.as_ref();
    if state.mm.is_running().await {
        let status = state.mm.status().await;
        let badge = status
            .network
            .map(|n| n.badge())
            .unwrap_or("unknown network");
        bot.send_message(
            chat_id,
            format!("MM is already running on {badge}. Stop it before starting again."),
        )
        .await?;
        return show_panel(bot, chat_id, message_id, user_id, state).await;
    }

    ensure_default_market(state, user_id).await;
    let network = state.network_for(user_id).await;
    let trading = state.client(network).clone();
    let params = state.mm.params().await;
    let Some(market) = selected_market(&trading, &params).await else {
        bot.send_message(chat_id, "Pick a live market before starting MM.")
            .await?;
        return Ok(());
    };
    if let Some(warn) = min_notional_warning(params.order_size_usd, market.mm_rules()) {
        bot.send_message(chat_id, format!("⚠️ {warn}")).await?;
        return Ok(());
    }
    if params.order_size_usd > params.max_inventory_usd + 1e-9 {
        bot.send_message(
            chat_id,
            "Order size cannot exceed max inventory. Lower size or raise the inventory cap.",
        )
        .await?;
        return Ok(());
    }

    let (account_id, indexer_id, user_key) = match resolve_mm_account(state, user_id, network).await
    {
        Ok(v) => v,
        Err(e) => {
            bot.send_message(chat_id, e).await?;
            return Ok(());
        }
    };

    send_typing(bot, chat_id).await;
    let balance = match trading
        .get_user_balance(&account_id, indexer_id.as_deref())
        .await
    {
        Ok(b) => b,
        Err(e) => {
            bot.send_message(chat_id, format!("Could not snapshot equity: {e}"))
                .await?;
            return Ok(());
        }
    };

    let feed_label = preview_feed_label(state, user_id, &params).await;
    let (stop_tx, stop_rx) = watch::channel(false);
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    {
        let mut guard = state.mm.inner.write().await;
        guard.params.market_id = market.market_id.clone();
        guard.params.market_symbol = market.symbol.clone();
        guard.params.short_name = market.short_name.clone();
        guard.account_id = account_id.clone();
        guard.indexer_id = indexer_id.clone();
        guard.user_key = user_key;
        guard.chat_id = Some(chat_id);
        if let Some(mid) = message_id {
            guard.panel_message_id = Some(mid);
        }
        guard.live_panel_active = true;
        guard.started_at_ms = chrono::Utc::now().timestamp_millis();
        guard.stop_tx = Some(stop_tx);
        guard.window.clear();
        guard.quote_ref_price = 0.0;
        guard.last_replace_ms = 0;
        guard.fast_move_until_ms = 0;
        guard.using_binance = feed_label.starts_with("Binance ");
        guard.utc_day = today;
        guard.day_start_equity = balance.total_equity;
        guard.cost_alerted = false;
        guard.safety_reverted = false;
        guard.fill_acc.reset();
        guard.stopped_at_ms = 0;
        guard.status = MmStatus {
            running: true,
            network: Some(network),
            start_equity: balance.total_equity,
            current_equity: balance.total_equity,
            last_status: format!("Starting Auto on {}", network.badge()),
            feed_label,
            started_at_ms: guard.started_at_ms,
            stopped_at_ms: 0,
            market_symbol: market.symbol.clone(),
            ..MmStatus::default()
        };
        guard.status.start_equity = balance.total_equity;
        guard.status.current_equity = balance.total_equity;
    }

    info!(
        user_id,
        network = %network,
        market = %market.symbol,
        equity = balance.total_equity,
        "Admin MM Auto started"
    );

    let runner_state = state_arc.clone();
    let runner_bot = bot.clone();
    tokio::spawn(async move {
        run_mm_loop(runner_bot, runner_state, stop_rx).await;
    });

    show_panel(bot, chat_id, message_id, user_id, state).await
}

fn markdown_safe(text: &str) -> String {
    text.replace('_', "-")
}

pub fn format_active_mm_status_line(status: &MmStatus) -> String {
    let state = if status.paused {
        "⏸ PAUSED"
    } else {
        "🟢 RUNNING"
    };
    let market = if status.market_symbol.is_empty() {
        "—".to_string()
    } else {
        markdown_safe(&status.market_symbol)
    };
    let runtime = session_runtime_line(status).unwrap_or_else(|| "—".into());
    format!(
        "🤖 Active MM: {state} · {market} · Vol ${} · Fills {} · {runtime}",
        format_usd(status.session_volume),
        status.fills,
    )
}

pub async fn admin_active_mm_status_line(state: &BotState, user_id: u64) -> Option<String> {
    if !is_mm_admin(state.config.admin_user_id, user_id) {
        return None;
    }
    if !state.mm.is_running().await {
        return None;
    }
    Some(format_active_mm_status_line(&state.mm.status().await))
}

fn session_runtime_line(status: &MmStatus) -> Option<String> {
    if status.started_at_ms <= 0 {
        return None;
    }
    let ended = if status.running {
        chrono::Utc::now().timestamp_millis()
    } else if status.stopped_at_ms > 0 {
        status.stopped_at_ms
    } else {
        return None;
    };
    Some(format_session_runtime(session_runtime_ms(
        status.started_at_ms,
        ended,
    )))
}

fn format_stop_recap(reason: &str, status: &MmStatus, market_symbol: &str) -> String {
    let badge = status
        .network
        .map(|n| n.badge())
        .unwrap_or("unknown network");
    let market = if !status.market_symbol.is_empty() {
        status.market_symbol.as_str()
    } else if !market_symbol.is_empty() {
        market_symbol
    } else {
        "—"
    };
    let runtime = session_runtime_line(status).unwrap_or_else(|| "—".into());
    let pnl = status.current_equity - status.start_equity;
    let pnl_abs = format_usd(pnl.abs());
    let cost = match status.cost_per_m {
        Some(v) => format!("${v:.2}"),
        None => "—".into(),
    };
    format!(
        "🛑 Market Maker stopped.\n\n\
         • Reason: {reason}\n\
         • Network: {badge} · Market: {market}\n\
         • Runtime: {runtime}\n\
         • Session Volume: ${} · Fills: {}\n\
         • Equity: ${} → ${} · Session PnL: {}\n\
         • Cost / $1M vol: {cost}",
        format_usd(status.session_volume),
        status.fills,
        format_usd(status.start_equity),
        format_usd(status.current_equity),
        format_signed_usd(pnl, &pnl_abs),
    )
}

fn trade_to_session_fill(fill: &TradeHistoryRecord) -> SessionFill {
    SessionFill {
        trade_id: fill.trade_id.clone(),
        market_id: fill.market_id.clone(),
        market_symbol: fill.market_symbol.clone(),
        side: fill.side.clone(),
        price: fill.price,
        size: fill.size,
        notional: fill.notional,
        timestamp: fill.timestamp,
    }
}

async fn refresh_session_fills(
    state: &BotState,
    trading: &TradingClient,
    account_id: &str,
    indexer_id: Option<&str>,
    started_at_ms: i64,
    market_symbol: &str,
    base_asset: &str,
    market_id: &str,
) -> (f64, u64) {
    if account_id.is_empty() {
        let guard = state.mm.inner.read().await;
        return (guard.fill_acc.volume(), guard.fill_acc.fills());
    }
    let history = trading
        .get_user_trade_history(account_id, indexer_id, 50)
        .await
        .unwrap_or_default();
    let window: Vec<SessionFill> = history.iter().map(trade_to_session_fill).collect();
    let mut guard = state.mm.inner.write().await;
    guard.fill_acc.ingest_window_market(
        &window,
        started_at_ms,
        market_symbol,
        base_asset,
        market_id,
    );
    let volume = guard.fill_acc.volume();
    let fills = guard.fill_acc.fills();
    guard.status.session_volume = volume;
    guard.status.fills = fills;
    (volume, fills)
}

async fn snapshot_session_for_stop(state: &BotState) {
    let snapshot = {
        let guard = state.mm.inner.read().await;
        (
            guard.status.network,
            guard.account_id.clone(),
            guard.indexer_id.clone(),
            guard.started_at_ms,
            guard.params.market_symbol.clone(),
            guard.params.short_name.clone(),
            guard.params.market_id.clone(),
        )
    };
    let (network, account_id, indexer_id, started_at_ms, market_symbol, short_name, market_id) =
        snapshot;
    let Some(network) = network else { return };
    if started_at_ms <= 0 {
        return;
    }
    let trading = state.client(network);
    let base_asset = trading
        .market_info(&market_id)
        .map(|m| m.base_asset)
        .unwrap_or_else(|| short_name.to_ascii_uppercase());
    let _ = refresh_session_fills(
        state,
        trading,
        &account_id,
        indexer_id.as_deref(),
        started_at_ms,
        &market_symbol,
        &base_asset,
        &market_id,
    )
    .await;
    if let Ok(balance) = trading
        .get_user_balance(&account_id, indexer_id.as_deref())
        .await
    {
        let mut guard = state.mm.inner.write().await;
        guard.status.current_equity = balance.total_equity;
        let pnl = guard.status.current_equity - guard.status.start_equity;
        guard.status.cost_per_m = mm::cost_per_million(pnl, guard.status.session_volume);
    }
}

fn mark_session_stopped(guard: &mut MmRuntime, reason: &str) {
    let now = chrono::Utc::now().timestamp_millis();
    guard.status.running = false;
    guard.status.paused = false;
    guard.status.pause_reason.clear();
    guard.status.last_status = reason.to_string();
    guard.status.bid = None;
    guard.status.ask = None;
    guard.stopped_at_ms = now;
    guard.status.stopped_at_ms = now;
    guard.status.session_volume = guard.fill_acc.volume();
    guard.status.fills = guard.fill_acc.fills();
    if guard.status.started_at_ms <= 0 {
        guard.status.started_at_ms = guard.started_at_ms;
    }
    if guard.status.market_symbol.is_empty() {
        guard.status.market_symbol = guard.params.market_symbol.clone();
    }
    let pnl = guard.status.current_equity - guard.status.start_equity;
    guard.status.cost_per_m = mm::cost_per_million(pnl, guard.status.session_volume);
}

async fn stop_mm(bot: &Bot, chat_id: ChatId, user_id: u64, state: &BotState, reason: &str) {
    if !state.mm.is_running().await {
        let _ = bot
            .send_message(chat_id, "Market Maker is not currently running.")
            .await;
        return;
    }
    snapshot_session_for_stop(state).await;
    let (stop_tx, network, account_id, user_key, market_id, recap) = {
        let mut guard = state.mm.inner.write().await;
        let stop_tx = guard.stop_tx.take();
        let network = guard.status.network;
        let account_id = guard.account_id.clone();
        let user_key = guard.user_key.clone();
        let market_id = guard.params.market_id.clone();
        let market_symbol = guard.params.market_symbol.clone();
        mark_session_stopped(&mut guard, reason);
        guard.live_panel_active = false;
        let recap = format_stop_recap(reason, &guard.status, &market_symbol);
        (stop_tx, network, account_id, user_key, market_id, recap)
    };
    if let Some(tx) = stop_tx {
        let _ = tx.send(true);
    }
    if let Some(network) = network {
        if !market_id.is_empty() && !account_id.is_empty() {
            let key = user_key.as_ref().map(|k| k.as_str());
            if let Err(e) = state
                .client(network)
                .cancel_mm_market_orders(&account_id, key, &market_id)
                .await
            {
                warn!(error = %e, "MM stop cancel failed");
            }
        }
    }
    let _ = bot.send_message(chat_id, recap).await;
    let mid = state.mm.panel_message_id().await;
    let _ = show_ready_panel(bot, chat_id, mid, user_id, state).await;
}

async fn prompt_advanced_field(
    bot: &Bot,
    chat_id: ChatId,
    message_id: Option<MessageId>,
    title: &str,
    prefix: &str,
    values: &[&str],
    custom: &str,
) -> ResponseResult<()> {
    edit_or_send(
        bot,
        chat_id,
        message_id,
        title,
        preset_keyboard(prefix, values, custom, "mm:adv"),
    )
    .await
}

pub async fn handle_callback(
    bot: &Bot,
    chat_id: ChatId,
    message_id: MessageId,
    user_id: u64,
    state: Arc<BotState>,
    data: &str,
) -> ResponseResult<()> {
    if !require_admin(bot, chat_id, user_id, &state).await {
        return Ok(());
    }
    let message_id = Some(message_id);
    match data {
        "mm:panel" | "mm:setup" => {
            state.mm.clear_input(chat_id).await;
            if state.mm.is_running().await {
                show_panel(bot, chat_id, message_id, user_id, &state).await?;
            } else {
                show_budget_step(bot, chat_id, message_id, user_id, &state).await?;
            }
        }
        "mm:ready" => {
            state.mm.clear_input(chat_id).await;
            if state.mm.is_running().await {
                show_panel(bot, chat_id, message_id, user_id, &state).await?;
            } else {
                show_ready_panel(bot, chat_id, message_id, user_id, &state).await?;
            }
        }
        "mm:refresh" => {
            state.mm.clear_input(chat_id).await;
            show_panel(bot, chat_id, message_id, user_id, &state).await?;
        }
        "mm:adv" => {
            state.mm.clear_input(chat_id).await;
            show_advanced(bot, chat_id, message_id, user_id, &state).await?;
        }
        "mm:start" => {
            start_mm(bot, chat_id, message_id, user_id, state.clone()).await?;
        }
        "mm:stop" => {
            stop_mm(bot, chat_id, user_id, &state, "Stopped by admin.").await;
        }
        "mm:bud" | "mm:budskip" => {
            if state.mm.is_running().await {
                bot.send_message(chat_id, "Stop MM before changing budget.")
                    .await?;
            } else if data == "mm:budskip" {
                show_market_picker(bot, chat_id, message_id, user_id, &state).await?;
            } else {
                show_budget_step(bot, chat_id, message_id, user_id, &state).await?;
            }
        }
        "mm:mkt" => {
            if state.mm.is_running().await {
                bot.send_message(chat_id, "Stop MM before changing market.")
                    .await?;
            } else {
                show_market_picker(bot, chat_id, message_id, user_id, &state).await?;
            }
        }
        "mm:sz" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "💵 *Order size USD*\nMainnet markets currently require at least *$10* notional.",
                "mm:sz",
                &["10", "25", "50", "100"],
                "mm:szc",
            )
            .await?;
        }
        "mm:inv" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "📦 *Max inventory USD*",
                "mm:inv",
                &["20", "50", "100", "200"],
                "mm:invc",
            )
            .await?;
        }
        "mm:loss" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "🛑 *Session loss USD*\nYou can override this up to *100%* of Budget.",
                "mm:loss",
                &["3", "7.5", "15", "30"],
                "mm:lossc",
            )
            .await?;
        }
        "mm:dloss" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "📅 *Daily loss USD*\nRolling UTC-day drawdown. Override up to *100%* of Budget.",
                "mm:dloss",
                &["3", "7.5", "15", "30"],
                "mm:dlossc",
            )
            .await?;
        }
        "mm:entry" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "📈 *Entry edge, in bps*",
                "mm:entry",
                &["0.5", "1", "1.5", "2"],
                "mm:entryc",
            )
            .await?;
        }
        "mm:exit" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "📉 *Exit edge, in bps*\nNegative values flatten more aggressively at the touch.",
                "mm:exit",
                &["-2", "-1", "0", "0.5"],
                "mm:exitc",
            )
            .await?;
        }
        "mm:skew" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "↔️ *Inventory skew at max, in bps*",
                "mm:skew",
                &["0", "1.5", "3", "5"],
                "mm:skewc",
            )
            .await?;
        }
        "mm:sl" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "🎯 *Per-position stop-loss, in bps*\n0 turns the stop off.",
                "mm:sl",
                &["0", "10", "15", "25"],
                "mm:slc",
            )
            .await?;
        }
        "mm:bnc" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "🛡 *Cancel on Binance move, in bps*\n0 turns this shield off.",
                "mm:bnc",
                &["0", "0.5", "1", "2"],
                "mm:bncc",
            )
            .await?;
        }
        "mm:fast" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "⚡ *Fast-move pull, in bps over 1.5s*\n0 turns this shield off.",
                "mm:fast",
                &["0", "2", "4", "8"],
                "mm:fastc",
            )
            .await?;
        }
        "mm:vol" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "🌪 *Volatility pause, 15-min range in bps*\n0 turns this guard off.",
                "mm:vol",
                &["0", "80", "100", "150"],
                "mm:volc",
            )
            .await?;
        }
        "mm:trg" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "📐 *Trend guard, 15-min directional move in bps*\n0 turns this guard off.",
                "mm:trg",
                &["0", "10", "20", "40"],
                "mm:trgc",
            )
            .await?;
        }
        "mm:trf" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "🌊 *Trend filter, 20s drift in bps*\n0 turns this filter off.",
                "mm:trf",
                &["0", "1", "2", "4"],
                "mm:trfc",
            )
            .await?;
        }
        "mm:stale" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "🧊 *Stale quote cancel, in bps*\n0 turns this off.",
                "mm:stale",
                &["0", "0.3", "0.5", "1"],
                "mm:stalec",
            )
            .await?;
        }
        "mm:rec" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "🎯 *Recenter min move, in bps*",
                "mm:rec",
                &["0.1", "0.3", "0.5", "1"],
                "mm:recc",
            )
            .await?;
        }
        "mm:int" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "⏱ *Refresh interval, in seconds*",
                "mm:int",
                &["1", "2", "3", "5"],
                "mm:intc",
            )
            .await?;
        }
        "mm:cd" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "⏳ *Queue rejump cooldown, in seconds*",
                "mm:cd",
                &["0", "2", "5", "10"],
                "mm:cdc",
            )
            .await?;
        }
        "mm:to" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "📊 *Session turnover cap USD*\n0 turns the cap off.",
                "mm:to",
                &["0", "10000", "50000", "100000"],
                "mm:toc",
            )
            .await?;
        }
        "mm:cost" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "💸 *Cost alert per $1M volume*\n0 turns the alert off.",
                "mm:cost",
                &["0", "5", "10", "20"],
                "mm:costc",
            )
            .await?;
        }
        "mm:safe" => {
            prompt_advanced_field(
                bot,
                chat_id,
                message_id,
                "♻️ *Safety revert per $1M volume*\n0 turns revert off. After warmup, Auto widens to the safety edge and tighter vol pause.",
                "mm:safe",
                &["0", "10", "20", "40"],
                "mm:safec",
            )
            .await?;
        }
        "mm:view" => {
            let params = state.mm.params().await;
            edit_or_send(
                bot,
                chat_id,
                message_id,
                &format_all_settings(&params),
                InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                    "⬅️ Back",
                    "mm:adv",
                )]]),
            )
            .await?;
        }
        "mm:reset" => {
            if state.mm.is_running().await {
                bot.send_message(chat_id, "Stop MM before resetting to Auto defaults.")
                    .await?;
            } else {
                state.mm.inner.write().await.params.reset_to_auto_defaults();
            }
            show_advanced(bot, chat_id, message_id, user_id, &state).await?;
        }
        "mm:budc" | "mm:szc" | "mm:invc" | "mm:lossc" | "mm:dlossc" | "mm:entryc" | "mm:exitc"
        | "mm:skewc" | "mm:slc" | "mm:bncc" | "mm:fastc" | "mm:volc" | "mm:trgc" | "mm:trfc"
        | "mm:stalec" | "mm:recc" | "mm:intc" | "mm:cdc" | "mm:toc" | "mm:costc" | "mm:safec" => {
            let field = match data {
                "mm:budc" => MmInputField::Budget,
                "mm:szc" => MmInputField::OrderSize,
                "mm:invc" => MmInputField::MaxInventory,
                "mm:lossc" => MmInputField::SessionLoss,
                "mm:dlossc" => MmInputField::DailyLoss,
                "mm:entryc" => MmInputField::EntryEdge,
                "mm:exitc" => MmInputField::ExitEdge,
                "mm:skewc" => MmInputField::InventorySkew,
                "mm:slc" => MmInputField::StopLoss,
                "mm:bncc" => MmInputField::BinanceMove,
                "mm:fastc" => MmInputField::FastMove,
                "mm:volc" => MmInputField::VolPause,
                "mm:trgc" => MmInputField::TrendGuard,
                "mm:trfc" => MmInputField::TrendFilter,
                "mm:stalec" => MmInputField::StaleCancel,
                "mm:recc" => MmInputField::Recenter,
                "mm:intc" => MmInputField::Refresh,
                "mm:cdc" => MmInputField::Cooldown,
                "mm:toc" => MmInputField::Turnover,
                "mm:costc" => MmInputField::CostAlert,
                _ => MmInputField::SafetyRevert,
            };
            state.mm.set_input(chat_id, field).await;
            if matches!(field, MmInputField::Budget) {
                let network = state.network_for(user_id).await;
                let text = format!(
                    "🤖 *Market Maker*\n\
                     {}\n\n\
                     *Step 1 of 2 · Set Budget*\n\
                     Send a custom budget in USD, e.g. 20 or 200.",
                    network.badge()
                );
                let mid = present_mm_message(
                    bot,
                    chat_id,
                    message_id,
                    &text,
                    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                        "⬅️ Back",
                        "mm:setup",
                    )]]),
                )
                .await?;
                state.mm.remember_panel(chat_id, mid, false, &text).await;
            } else {
                bot.send_message(chat_id, "Send the custom number now.")
                    .await?;
            }
        }
        other => {
            if state.mm.is_running().await
                && (other.starts_with("mm:m:") || other.starts_with("mm:bud:"))
            {
                bot.send_message(chat_id, "Stop MM before changing market or budget.")
                    .await?;
                return Ok(());
            }
            if let Some(sym) = other.strip_prefix("mm:m:") {
                apply_market(&state, user_id, sym).await;
                show_ready_panel(bot, chat_id, message_id, user_id, &state).await?;
            } else if let Some(v) = other.strip_prefix("mm:bud:") {
                if let Some(n) = parse_positive(v) {
                    set_budget_and_show(bot, chat_id, message_id, user_id, &state, n).await?;
                }
            } else if let Some((field, raw)) = parse_advanced_preset(other) {
                if let Some(n) = parse_number(raw) {
                    let mut guard = state.mm.inner.write().await;
                    if let Err(e) = apply_field(&mut guard.params, field, n) {
                        drop(guard);
                        bot.send_message(chat_id, e).await?;
                    }
                }
                show_advanced(bot, chat_id, message_id, user_id, &state).await?;
            }
        }
    }
    Ok(())
}

fn parse_advanced_preset(data: &str) -> Option<(MmInputField, &str)> {
    const PREFIXES: &[(&str, MmInputField)] = &[
        ("mm:sz:", MmInputField::OrderSize),
        ("mm:inv:", MmInputField::MaxInventory),
        ("mm:loss:", MmInputField::SessionLoss),
        ("mm:dloss:", MmInputField::DailyLoss),
        ("mm:entry:", MmInputField::EntryEdge),
        ("mm:exit:", MmInputField::ExitEdge),
        ("mm:skew:", MmInputField::InventorySkew),
        ("mm:sl:", MmInputField::StopLoss),
        ("mm:bnc:", MmInputField::BinanceMove),
        ("mm:fast:", MmInputField::FastMove),
        ("mm:vol:", MmInputField::VolPause),
        ("mm:trg:", MmInputField::TrendGuard),
        ("mm:trf:", MmInputField::TrendFilter),
        ("mm:stale:", MmInputField::StaleCancel),
        ("mm:rec:", MmInputField::Recenter),
        ("mm:int:", MmInputField::Refresh),
        ("mm:cd:", MmInputField::Cooldown),
        ("mm:to:", MmInputField::Turnover),
        ("mm:cost:", MmInputField::CostAlert),
        ("mm:safe:", MmInputField::SafetyRevert),
    ];
    for (prefix, field) in PREFIXES {
        if let Some(raw) = data.strip_prefix(prefix) {
            return Some((*field, raw));
        }
    }
    None
}

fn matching_order<'a>(
    orders: &'a [OpenLimitOrder],
    market_id: &str,
    is_buy: bool,
) -> Option<&'a OpenLimitOrder> {
    orders.iter().find(|o| {
        let side_buy = o.side.eq_ignore_ascii_case("buy") || o.side.eq_ignore_ascii_case("bid");
        o.market_id.eq_ignore_ascii_case(market_id) && side_buy == is_buy
    })
}

fn more_passive_quote_price(
    is_buy: bool,
    price: f64,
    tick: f64,
    decimals: usize,
) -> Option<(String, f64)> {
    if !(price > 0.0) {
        return None;
    }
    let tick = if tick > 0.0 {
        tick
    } else {
        10_f64.powi(-(decimals as i32)).max(1e-12)
    };
    if is_buy {
        let next = price - tick;
        if !(next > 0.0) {
            return None;
        }
        let (price_str, passive) = mm::floor_price_to_tick(next, tick, decimals);
        if passive > 0.0 && passive + 1e-12 < price {
            Some((price_str, passive))
        } else {
            None
        }
    } else {
        let (price_str, passive) = mm::ceil_price_to_tick(price + tick, tick, decimals);
        if passive > price + 1e-12 {
            Some((price_str, passive))
        } else {
            None
        }
    }
}

async fn place_post_only_quote(
    trading: &TradingClient,
    account_id: &str,
    key: Option<&str>,
    market_id: &str,
    is_buy: bool,
    target: &QuoteOrder,
    tick: f64,
    price_decimals: usize,
) -> Result<(Option<String>, bool), String> {
    let first = trading
        .place_mm_limit_order(
            account_id,
            key,
            market_id,
            is_buy,
            &target.qty_str,
            &target.price_str,
            target.reduce_only,
        )
        .await;
    let first_err = match first {
        Ok(res) if res.success => {
            return Ok((
                Some(format!("{} @ {}", target.qty_str, target.price_str)),
                false,
            ));
        }
        Ok(res) => res.error_msg.unwrap_or_else(|| "MM order rejected".into()),
        Err(e) => e.to_string(),
    };
    if !is_post_only_cross_error(&first_err) {
        return Err(first_err);
    }

    warn!(
        error = %first_err,
        side = if is_buy { "bid" } else { "ask" },
        "MM post-only quote crossed the book; retrying one tick more passive"
    );
    let Some((retry_price_str, _)) =
        more_passive_quote_price(is_buy, target.price, tick, price_decimals)
    else {
        return Ok((None, true));
    };
    let retry = trading
        .place_mm_limit_order(
            account_id,
            key,
            market_id,
            is_buy,
            &target.qty_str,
            &retry_price_str,
            target.reduce_only,
        )
        .await;
    match retry {
        Ok(res) if res.success => Ok((
            Some(format!("{} @ {}", target.qty_str, retry_price_str)),
            false,
        )),
        Ok(res) => {
            let err = res.error_msg.unwrap_or_else(|| "MM order rejected".into());
            if is_post_only_cross_error(&err) {
                Ok((None, true))
            } else {
                Err(err)
            }
        }
        Err(e) => {
            let err = e.to_string();
            if is_post_only_cross_error(&err) {
                Ok((None, true))
            } else {
                Err(err)
            }
        }
    }
}

async fn sync_side(
    trading: &TradingClient,
    account_id: &str,
    key: Option<&str>,
    market_id: &str,
    is_buy: bool,
    target: Option<&QuoteOrder>,
    resting: Option<&OpenLimitOrder>,
    tick: f64,
    lot: f64,
    price_decimals: usize,
    allow_replace: bool,
) -> Result<(Option<String>, bool, bool), String> {
    match (target, resting) {
        (None, Some(resting)) => {
            trading
                .cancel_mm_order_by_id(account_id, key, market_id, resting.order_id)
                .await
                .map_err(|e| e.to_string())?;
            Ok((None, true, false))
        }
        (None, None) => Ok((None, false, false)),
        (Some(target), Some(resting))
            if !should_replace_quote(
                resting.price,
                resting.remaining_quantity.max(resting.quantity),
                target.price,
                target.qty,
                tick,
                lot,
            ) =>
        {
            Ok((
                Some(format!("{} @ {}", target.qty_str, target.price_str)),
                false,
                false,
            ))
        }
        (Some(target), Some(_)) if !allow_replace => Ok((
            resting.map(|r| format!("{} @ {}", r.remaining_quantity.max(r.quantity), r.price)),
            false,
            false,
        )),
        (Some(target), maybe_resting) => {
            if let Some(resting) = maybe_resting {
                trading
                    .cancel_mm_order_by_id(account_id, key, market_id, resting.order_id)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let (resting_label, crossed) = place_post_only_quote(
                trading,
                account_id,
                key,
                market_id,
                is_buy,
                target,
                tick,
                price_decimals,
            )
            .await?;
            Ok((resting_label, true, crossed))
        }
    }
}

async fn halt_with_alert(
    bot: &Bot,
    state: &BotState,
    chat_id: ChatId,
    network: Network,
    account_id: &str,
    key: Option<&str>,
    market_id: &str,
    reason: &str,
) {
    snapshot_session_for_stop(state).await;
    let recap = {
        let mut guard = state.mm.inner.write().await;
        let market_symbol = guard.params.market_symbol.clone();
        mark_session_stopped(&mut guard, reason);
        guard.stop_tx = None;
        guard.live_panel_active = false;
        format_stop_recap(reason, &guard.status, &market_symbol)
    };
    let _ = state
        .client(network)
        .cancel_mm_market_orders(account_id, key, market_id)
        .await;
    // Plain text: recap fields can include symbols; legacy Markdown is unused here.
    let _ = bot.send_message(chat_id, recap).await;
}

async fn poll_reference(
    state: &BotState,
    trading: &TradingClient,
    params: &MmParams,
    real_mid: f64,
) -> (f64, bool, String) {
    let base = trading
        .market_info(&params.market_id)
        .map(|m| m.base_asset)
        .unwrap_or_else(|| params.short_name.to_ascii_uppercase());
    if let Some(symbol) = binance_symbol_for_base(&base) {
        if let Some(quote) = fetch_binance_mid(&state.mm.http, &symbol).await {
            return (quote.mid, true, format!("Binance {symbol}"));
        }
        if real_mid > 0.0 {
            return (
                real_mid,
                false,
                format!("Real mid (Binance {symbol} unavailable)"),
            );
        }
    }
    (real_mid, false, "Real mid".into())
}

async fn maybe_refresh_live_panel(
    bot: &Bot,
    state: &BotState,
    last_edit_ms: &mut i64,
    last_fills: &mut u64,
    last_volume: &mut f64,
) {
    let snapshot = {
        let guard = state.mm.inner.read().await;
        (
            guard.live_panel_active,
            guard.status.running,
            guard.chat_id,
            guard.panel_message_id,
            guard.last_panel_text.clone(),
            guard.params.clone(),
            guard.status.clone(),
        )
    };
    let (live_panel_active, running, chat_id, panel_message_id, last_text, params, status) =
        snapshot;
    if !live_panel_active || !running {
        return;
    }
    let Some(chat_id) = chat_id else { return };
    let Some(panel_message_id) = panel_message_id else {
        return;
    };
    let Some(network) = status.network else {
        return;
    };

    let text = format_panel(network, &params, &status, None);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let changed =
        status.fills != *last_fills || (status.session_volume - *last_volume).abs() > 1e-9;
    if !live_panel_refresh_due(now_ms, *last_edit_ms, changed) {
        return;
    }
    *last_fills = status.fills;
    *last_volume = status.session_volume;
    *last_edit_ms = now_ms;
    if text == last_text {
        return;
    }

    let res = bot
        .edit_message_text(chat_id, panel_message_id, &text)
        .reply_markup(running_keyboard())
        .parse_mode(ParseMode::Markdown)
        .await;
    match res {
        Ok(_) => {
            state
                .mm
                .remember_panel(chat_id, panel_message_id, true, &text)
                .await;
        }
        Err(e) => {
            let err = e.to_string();
            if err.contains("message is not modified") {
                state
                    .mm
                    .remember_panel(chat_id, panel_message_id, true, &text)
                    .await;
                return;
            }
            let plain = bot
                .edit_message_text(chat_id, panel_message_id, &text)
                .reply_markup(running_keyboard())
                .await;
            match plain {
                Ok(_) => {
                    state
                        .mm
                        .remember_panel(chat_id, panel_message_id, true, &text)
                        .await;
                }
                Err(ep) if ep.to_string().contains("message is not modified") => {
                    state
                        .mm
                        .remember_panel(chat_id, panel_message_id, true, &text)
                        .await;
                }
                Err(ep) => {
                    warn!(error = %ep, "MM live panel edit failed");
                }
            }
        }
    }
}

async fn run_mm_loop(bot: Bot, state: Arc<BotState>, mut stop_rx: watch::Receiver<bool>) {
    let mut consecutive_errors = 0u32;
    let mut last_quote_ms = 0i64;
    let mut last_panel_edit_ms = 0i64;
    let mut last_panel_fills = 0u64;
    let mut last_panel_volume = 0.0f64;
    loop {
        if *stop_rx.borrow() {
            break;
        }
        let snapshot = {
            let guard = state.mm.inner.read().await;
            if !guard.status.running {
                break;
            }
            (
                guard.params.clone(),
                guard.status.network,
                guard.account_id.clone(),
                guard.indexer_id.clone(),
                guard.user_key.clone(),
                guard.chat_id,
                guard.started_at_ms,
                guard.status.start_equity,
            )
        };
        let (
            params,
            network,
            account_id,
            indexer_id,
            user_key,
            chat_id,
            started_at_ms,
            start_equity,
        ) = snapshot;
        let Some(network) = network else { break };
        let Some(chat_id) = chat_id else { break };
        let trading = state.client(network).clone();
        let key = user_key.as_ref().map(|k| k.as_str());
        let now_ms = chrono::Utc::now().timestamp_millis();

        let book_mid = trading
            .fetch_top_of_book(&params.market_id)
            .await
            .map(|b| b.mid())
            .unwrap_or(0.0);
        let (ref_mid, using_binance, feed_label) =
            poll_reference(&state, &trading, &params, book_mid).await;

        let shield = {
            let mut guard = state.mm.inner.write().await;
            if ref_mid > 0.0 {
                guard.window.push(now_ms, ref_mid);
            }
            guard.using_binance = using_binance;
            guard.status.feed_label = feed_label;
            let effective = apply_safety_revert(&guard.params, guard.safety_reverted);
            evaluate_shield(
                &guard.window,
                now_ms,
                &effective,
                guard.quote_ref_price,
                ref_mid,
                using_binance,
                guard.fast_move_until_ms,
            )
        };

        if shield.fast_move {
            let until = now_ms + (FAST_MOVE_COOLDOWN_S * 1000.0) as i64;
            {
                let mut guard = state.mm.inner.write().await;
                if now_ms >= guard.fast_move_until_ms {
                    guard.fast_move_until_ms = until;
                }
            }
            let _ = trading
                .cancel_mm_market_orders(&account_id, key, &params.market_id)
                .await;
        } else if shield.pause_all || shield.cancel_on_move {
            let _ = trading
                .cancel_mm_market_orders(&account_id, key, &params.market_id)
                .await;
        }

        let refresh_ms = params.refresh_duration_ms() as i64;
        let quote_due = last_quote_ms == 0
            || now_ms - last_quote_ms >= refresh_ms
            || shield.cancel_on_move
            || shield.fast_move
            || shield.pause_all;

        if quote_due {
            last_quote_ms = now_ms;
            let tick_result = mm_tick(
                &state,
                &trading,
                &params,
                &account_id,
                indexer_id.as_deref(),
                key,
                started_at_ms,
                start_equity,
                ref_mid,
                using_binance,
                &shield,
            )
            .await;

            match tick_result {
                Ok(update) => {
                    consecutive_errors = 0;
                    if let Some(alert) = update.cost_alert.clone() {
                        let already = {
                            let mut guard = state.mm.inner.write().await;
                            let was = guard.cost_alerted;
                            guard.cost_alerted = true;
                            was
                        };
                        if !already {
                            let _ = bot
                                .send_message(chat_id, format!("⚠️ *MM cost alert*\n\n{alert}"))
                                .parse_mode(ParseMode::Markdown)
                                .await;
                        }
                    }
                    if let Some(reason) = update.halt_reason.clone() {
                        {
                            let mut guard = state.mm.inner.write().await;
                            guard.status.position_qty = update.position_qty;
                            guard.status.position_usd = update.position_usd;
                            guard.status.session_volume = update.session_volume;
                            guard.status.fills = update.fills;
                            guard.status.current_equity = update.current_equity;
                            guard.status.cost_per_m = update.cost_per_m;
                            guard.status.last_status = update.last_status;
                        }
                        halt_with_alert(
                            &bot,
                            &state,
                            chat_id,
                            network,
                            &account_id,
                            key,
                            &params.market_id,
                            &reason,
                        )
                        .await;
                        break;
                    }
                    let mut guard = state.mm.inner.write().await;
                    if guard.status.running {
                        guard.status.bid = update.bid;
                        guard.status.ask = update.ask;
                        guard.status.position_qty = update.position_qty;
                        guard.status.position_usd = update.position_usd;
                        guard.status.session_volume = update.session_volume;
                        guard.status.fills = update.fills;
                        guard.status.current_equity = update.current_equity;
                        guard.status.last_status = update.last_status;
                        guard.status.paused = update.paused;
                        guard.status.pause_reason = update.pause_reason;
                        guard.status.cost_per_m = update.cost_per_m;
                        if update.replaced {
                            guard.last_replace_ms = now_ms;
                            guard.quote_ref_price = ref_mid;
                        } else if guard.quote_ref_price <= 0.0 && ref_mid > 0.0 {
                            guard.quote_ref_price = ref_mid;
                        }
                        if update.safety_reverted {
                            guard.safety_reverted = true;
                        }
                    }
                }
                Err(err) => {
                    if is_post_only_cross_error(&err) {
                        warn!(error = %err, "MM post-only quote crossed the book; requoting");
                        let mut guard = state.mm.inner.write().await;
                        if guard.status.running {
                            guard.status.last_status = "Post-only crossed book — requoting".into();
                        }
                    } else {
                        consecutive_errors = next_consecutive_mm_errors(consecutive_errors, &err);
                        error!(error = %err, consecutive_errors, "MM tick failed");
                        {
                            let mut guard = state.mm.inner.write().await;
                            guard.status.last_status = format!("Error: {err}");
                        }
                        if circuit_breaker_tripped(consecutive_errors) {
                            halt_with_alert(
                                &bot,
                                &state,
                                chat_id,
                                network,
                                &account_id,
                                key,
                                &params.market_id,
                                &format!(
                                    "Circuit breaker: {consecutive_errors} consecutive exchange errors. Last error: {err}"
                                ),
                            )
                            .await;
                            break;
                        }
                    }
                }
            }
        } else if shield.pause_all || shield.reason.is_some() {
            let mut guard = state.mm.inner.write().await;
            if guard.status.running {
                guard.status.paused = shield.pause_all || shield.pause_entries;
                guard.status.pause_reason = shield.reason.clone().unwrap_or_default();
                if shield.pause_all {
                    guard.status.bid = None;
                    guard.status.ask = None;
                }
            }
        }

        maybe_refresh_live_panel(
            &bot,
            &state,
            &mut last_panel_edit_ms,
            &mut last_panel_fills,
            &mut last_panel_volume,
        )
        .await;

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(SHIELD_POLL_MS)) => {}
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break;
                }
            }
        }
    }

    let guard = state.mm.inner.read().await;
    if let Some(network) = guard.status.network {
        let key = guard.user_key.as_ref().map(|k| k.as_str());
        if !guard.params.market_id.is_empty() && !guard.account_id.is_empty() {
            let _ = state
                .client(network)
                .cancel_mm_market_orders(&guard.account_id, key, &guard.params.market_id)
                .await;
        }
    }
}

struct TickUpdate {
    bid: Option<String>,
    ask: Option<String>,
    position_qty: f64,
    position_usd: f64,
    session_volume: f64,
    fills: u64,
    current_equity: f64,
    last_status: String,
    halt_reason: Option<String>,
    paused: bool,
    pause_reason: String,
    cost_per_m: Option<f64>,
    cost_alert: Option<String>,
    replaced: bool,
    safety_reverted: bool,
}

async fn mm_tick(
    state: &BotState,
    trading: &TradingClient,
    params: &MmParams,
    account_id: &str,
    indexer_id: Option<&str>,
    key: Option<&str>,
    started_at_ms: i64,
    start_equity: f64,
    ref_mid: f64,
    _using_binance: bool,
    shield: &ShieldDecision,
) -> Result<TickUpdate, String> {
    let markets = trading.get_markets().await;
    let market = markets
        .iter()
        .find(|m| m.market_id.eq_ignore_ascii_case(&params.market_id))
        .cloned()
        .ok_or_else(|| "MM market disappeared from the indexer".to_string())?;
    let rules = market.mm_rules();

    let balance = trading
        .get_user_balance(account_id, indexer_id)
        .await
        .map_err(|e| e.to_string())?;

    let (effective, last_replace_ms, quote_ref_price, day_start, utc_day, safety_reverted) = {
        let mut guard = state.mm.inner.write().await;
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        if guard.utc_day != today {
            guard.utc_day = today.clone();
            guard.day_start_equity = balance.total_equity;
        }
        (
            apply_safety_revert(&guard.params, guard.safety_reverted),
            guard.last_replace_ms,
            guard.quote_ref_price,
            guard.day_start_equity,
            guard.utc_day.clone(),
            guard.safety_reverted,
        )
    };
    let _ = utc_day;

    let (session_volume, fills) = refresh_session_fills(
        state,
        trading,
        account_id,
        indexer_id,
        started_at_ms,
        &params.market_symbol,
        &market.base_asset,
        &params.market_id,
    )
    .await;
    let session_pnl = balance.total_equity - start_equity;
    let cost_m = cost_per_million(session_pnl, session_volume);

    if drawdown_triggered(start_equity, balance.total_equity, effective.max_loss_usd) {
        return Ok(TickUpdate {
            bid: None,
            ask: None,
            position_qty: 0.0,
            position_usd: 0.0,
            session_volume,
            fills,
            current_equity: balance.total_equity,
            last_status: "Session drawdown stop".into(),
            halt_reason: Some(format!(
                "Session loss hit: start equity ${:.2}, now ${:.2}, limit ${:.2}.",
                start_equity, balance.total_equity, effective.max_loss_usd
            )),
            paused: false,
            pause_reason: String::new(),
            cost_per_m: cost_m,
            cost_alert: None,
            replaced: false,
            safety_reverted,
        });
    }
    if drawdown_triggered(day_start, balance.total_equity, effective.daily_loss_usd) {
        return Ok(TickUpdate {
            bid: None,
            ask: None,
            position_qty: 0.0,
            position_usd: 0.0,
            session_volume,
            fills,
            current_equity: balance.total_equity,
            last_status: "Daily drawdown stop".into(),
            halt_reason: Some(format!(
                "Daily loss hit: day start equity ${:.2}, now ${:.2}, limit ${:.2}.",
                day_start, balance.total_equity, effective.daily_loss_usd
            )),
            paused: false,
            pause_reason: String::new(),
            cost_per_m: cost_m,
            cost_alert: None,
            replaced: false,
            safety_reverted,
        });
    }

    let book = trading
        .fetch_top_of_book(&params.market_id)
        .await
        .ok_or_else(|| "Could not read top of book".to_string())?;
    let position = trading
        .get_user_open_position(account_id, indexer_id, &params.market_id)
        .await
        .map_err(|e| e.to_string())?;
    let signed_qty = position
        .as_ref()
        .map(|p| signed_position_qty(&p.direction, p.size))
        .unwrap_or(0.0);
    let mark = position
        .as_ref()
        .and_then(|p| p.mark_price)
        .filter(|p| *p > 0.0)
        .unwrap_or_else(|| book.mid());
    let entry = position
        .as_ref()
        .and_then(|p| p.entry_price)
        .filter(|p| *p > 0.0)
        .unwrap_or(mark);

    if position_stop_triggered(
        signed_qty,
        entry,
        mark,
        effective.stop_loss_bps,
        rules.lot(),
    ) {
        trading
            .cancel_mm_market_orders(account_id, key, &params.market_id)
            .await
            .map_err(|e| e.to_string())?;
        let is_buy = signed_qty < 0.0;
        let (qty_str, qty) =
            mm::floor_qty_to_lot(signed_qty.abs(), rules.lot(), rules.size_decimals);
        if qty > 0.0 {
            let (px_str, _) =
                stop_exit_price(book, is_buy, market.trading_bound, rules.price_decimals);
            let res = trading
                .place_mm_stop_exit(
                    account_id,
                    key,
                    &params.market_id,
                    is_buy,
                    &qty_str,
                    &px_str,
                )
                .await
                .map_err(|e| e.to_string())?;
            if !res.success {
                warn!(
                    error = res.error_msg.as_deref().unwrap_or("stop exit rejected"),
                    "MM stop-loss exit was rejected"
                );
            }
        }
        return Ok(TickUpdate {
            bid: None,
            ask: None,
            position_qty: signed_qty,
            position_usd: signed_qty.abs() * mark,
            session_volume,
            fills,
            current_equity: balance.total_equity,
            last_status: format!(
                "Stop-loss exit: position moved {:.1} bps against entry",
                effective.stop_loss_bps
            ),
            halt_reason: None,
            paused: true,
            pause_reason: "stop-loss exit".into(),
            cost_per_m: cost_m,
            cost_alert: None,
            replaced: true,
            safety_reverted,
        });
    }

    let vol_10s = {
        let guard = state.mm.inner.read().await;
        guard
            .window
            .range_bps(chrono::Utc::now().timestamp_millis(), mm::VOL_10S_WINDOW_S)
    };
    let reference = if ref_mid > 0.0 { ref_mid } else { book.mid() };
    let plan: QuotePlan = build_quote_plan(
        book, signed_qty, mark, reference, &effective, rules, shield, vol_10s,
    );

    let now_ms = chrono::Utc::now().timestamp_millis();
    let force = shield.cancel_on_move || shield.fast_move || shield.pause_all;
    let recenter = should_recenter(quote_ref_price, reference, &effective, force);
    let orders = trading
        .get_user_open_orders(account_id, None, indexer_id)
        .await
        .map_err(|e| e.to_string())?;
    let resting_bid = matching_order(&orders, &params.market_id, true);
    let resting_ask = matching_order(&orders, &params.market_id, false);
    let quotes_fresh = match (&plan.bid, resting_bid) {
        (Some(t), Some(r)) => !should_replace_quote(
            r.price,
            r.remaining_quantity.max(r.quantity),
            t.price,
            t.qty,
            rules.tick(),
            rules.lot(),
        ),
        (None, None) => true,
        _ => false,
    } && match (&plan.ask, resting_ask) {
        (Some(t), Some(r)) => !should_replace_quote(
            r.price,
            r.remaining_quantity.max(r.quantity),
            t.price,
            t.qty,
            rules.tick(),
            rules.lot(),
        ),
        (None, None) => true,
        _ => false,
    };
    let cooldown_block = queue_rejump_blocked(
        last_replace_ms,
        now_ms,
        effective.queue_rejump_cooldown_s,
        quotes_fresh,
    );
    let allow_replace = force || (recenter && !cooldown_block);

    if plan.mode == QuoteMode::FlattenLong || plan.bid.is_none() {
        if let Some(bid) = resting_bid {
            if plan.bid.is_none() {
                trading
                    .cancel_mm_order_by_id(account_id, key, &params.market_id, bid.order_id)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    if plan.mode == QuoteMode::FlattenShort || plan.ask.is_none() {
        if let Some(ask) = resting_ask {
            if plan.ask.is_none() {
                trading
                    .cancel_mm_order_by_id(account_id, key, &params.market_id, ask.order_id)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    }

    let orders = trading
        .get_user_open_orders(account_id, None, indexer_id)
        .await
        .unwrap_or(orders);
    let resting_bid = matching_order(&orders, &params.market_id, true);

    let (bid, bid_replaced, bid_crossed) = sync_side(
        trading,
        account_id,
        key,
        &params.market_id,
        true,
        plan.bid.as_ref(),
        resting_bid,
        rules.tick(),
        rules.lot(),
        rules.price_decimals,
        allow_replace,
    )
    .await?;
    let orders = trading
        .get_user_open_orders(account_id, None, indexer_id)
        .await
        .unwrap_or_default();
    let resting_ask = matching_order(&orders, &params.market_id, false);
    let (ask, ask_replaced, ask_crossed) = sync_side(
        trading,
        account_id,
        key,
        &params.market_id,
        false,
        plan.ask.as_ref(),
        resting_ask,
        rules.tick(),
        rules.lot(),
        rules.price_decimals,
        allow_replace,
    )
    .await?;
    let post_only_requote = bid_crossed || ask_crossed;

    // Re-read the accumulator after quoting so fills that landed this tick count.
    let (session_volume, fills) = refresh_session_fills(
        state,
        trading,
        account_id,
        indexer_id,
        started_at_ms,
        &params.market_symbol,
        &market.base_asset,
        &params.market_id,
    )
    .await;
    let session_pnl = balance.total_equity - start_equity;
    let cost_m = cost_per_million(session_pnl, session_volume);

    if effective.turnover_cap_usd > 0.0 && session_volume + 1e-9 >= effective.turnover_cap_usd {
        return Ok(TickUpdate {
            bid: None,
            ask: None,
            position_qty: signed_qty,
            position_usd: signed_qty.abs() * mark,
            session_volume,
            fills,
            current_equity: balance.total_equity,
            last_status: "Turnover cap reached".into(),
            halt_reason: Some(format!(
                "Session turnover cap hit: ${:.2} of ${:.2}.",
                session_volume, effective.turnover_cap_usd
            )),
            paused: false,
            pause_reason: String::new(),
            cost_per_m: cost_m,
            cost_alert: None,
            replaced: true,
            safety_reverted,
        });
    }

    let mut reverted_now = safety_reverted;
    if safety_revert_ready(
        started_at_ms,
        now_ms,
        session_volume,
        cost_m,
        effective.safety_revert_per_m,
    ) {
        reverted_now = true;
    }

    let cost_alert = match (cost_m, effective.cost_alert_per_m) {
        (Some(cost), threshold) if threshold > 0.0 && cost + 1e-12 >= threshold => Some(format!(
            "Cost / $1M vol is ${cost:.2}, above the ${threshold:.2} alert."
        )),
        _ => None,
    };

    let paused = shield.pause_all || plan.mode == QuoteMode::Paused;
    let pause_reason = if paused {
        shield
            .reason
            .clone()
            .or_else(|| plan.warning.clone())
            .unwrap_or_else(|| "paused".into())
    } else {
        String::new()
    };
    let mode_label = match plan.mode {
        QuoteMode::TwoSided => "Quoting both sides",
        QuoteMode::FlattenLong => "Flattening long inventory",
        QuoteMode::FlattenShort => "Flattening short inventory",
        QuoteMode::Paused => "Quotes paused",
    };
    let last_status = if post_only_requote {
        "Post-only crossed book — requoting".into()
    } else if reverted_now && !safety_reverted {
        "Safety revert: wider Auto quotes".into()
    } else {
        plan.warning.unwrap_or_else(|| mode_label.to_string())
    };

    Ok(TickUpdate {
        bid,
        ask,
        position_qty: signed_qty,
        position_usd: signed_qty.abs() * mark,
        session_volume,
        fills,
        current_equity: balance.total_equity,
        last_status,
        halt_reason: None,
        paused,
        pause_reason,
        cost_per_m: cost_m,
        cost_alert,
        replaced: bid_replaced || ask_replaced || force,
        safety_reverted: reverted_now,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Network;

    fn stopped_status() -> MmStatus {
        MmStatus {
            running: false,
            network: Some(Network::Testnet),
            session_volume: 12_345.67,
            fills: 80,
            start_equity: 20.0,
            current_equity: 18.5,
            cost_per_m: Some(121.5),
            started_at_ms: 1_000,
            stopped_at_ms: 1_000 + 12 * 60_000 + 34_000,
            market_symbol: "BTC-USDT".into(),
            last_status: "Stopped by admin.".into(),
            ..MmStatus::default()
        }
    }

    #[test]
    fn panel_shows_runtime_for_live_and_last_session() {
        let params = MmParams::auto_defaults();
        let mut live = stopped_status();
        live.running = true;
        live.stopped_at_ms = 0;
        live.started_at_ms = chrono::Utc::now().timestamp_millis() - 5_000;
        let live_panel = format_panel(Network::Testnet, &params, &live, None);
        assert!(live_panel.contains("• Runtime: *"), "{live_panel}");
        assert!(!live_panel.contains("• Runtime: *—*"), "{live_panel}");

        let stopped_panel = format_panel(Network::Testnet, &params, &stopped_status(), None);
        assert!(
            stopped_panel.contains("• Runtime: *12m 34s*"),
            "{stopped_panel}"
        );
        assert!(stopped_panel.contains("• Fills: *80*"), "{stopped_panel}");
        assert!(
            stopped_panel.contains("• Session Volume: *$12,345.67*"),
            "{stopped_panel}"
        );
    }

    #[test]
    fn stop_recap_lists_reason_runtime_volume_equity_and_cost() {
        let recap = format_stop_recap(
            "Session turnover cap hit: $50000.00 of $50000.00.",
            &stopped_status(),
            "BTC-USDT",
        );
        assert!(recap.starts_with("🛑 Market Maker stopped."), "{recap}");
        assert!(
            recap.contains("• Reason: Session turnover cap hit"),
            "{recap}"
        );
        assert!(
            recap.contains("• Network: 🧪 TESTNET · Market: BTC-USDT"),
            "{recap}"
        );
        assert!(recap.contains("• Runtime: 12m 34s"), "{recap}");
        assert!(
            recap.contains("• Session Volume: $12,345.67 · Fills: 80"),
            "{recap}"
        );
        assert!(
            recap.contains("• Equity: $20.00 → $18.50 · Session PnL: -$1.50"),
            "{recap}"
        );
        assert!(recap.contains("• Cost / $1M vol: $121.50"), "{recap}");
        assert!(!recap.contains('_'), "{recap}");
    }

    fn keyboard_labels(markup: &InlineKeyboardMarkup) -> Vec<String> {
        markup
            .inline_keyboard
            .iter()
            .flatten()
            .map(|btn| btn.text.clone())
            .collect()
    }

    #[test]
    fn setup_steps_hide_into_ready_and_running_keyboards() {
        let params = MmParams::auto_defaults();
        let budget = format_budget_step(Network::Testnet, params.budget_usd);
        assert!(budget.contains("Step 1 of 2 · Set Budget"), "{budget}");
        assert!(!budget.contains('_'), "{budget}");

        let market = format_market_step(Network::Testnet, params.budget_usd);
        assert!(market.contains("Step 2 of 2 · Pick Market"), "{market}");
        assert!(!market.contains("Step 1 of 2"), "{market}");

        let ready = format_ready_panel(Network::Testnet, &params);
        assert!(ready.contains("Ready to Start"), "{ready}");
        assert!(ready.contains("Strategy: *Auto (Best)*"), "{ready}");
        assert!(!ready.contains("Step 2 of 2"), "{ready}");
        assert!(!ready.contains('_'), "{ready}");

        let budget_labels = keyboard_labels(&budget_step_keyboard(params.budget_usd));
        assert!(budget_labels.iter().any(|l| l == "$20"));
        assert!(budget_labels.iter().any(|l| l == "Custom"));
        assert!(budget_labels.iter().any(|l| l.starts_with("Skip (Keep $")));

        let ready_labels = keyboard_labels(&ready_keyboard());
        assert!(ready_labels.iter().any(|l| l.contains("Start Auto")));
        assert!(ready_labels.iter().any(|l| l.contains("Change Setup")));
        assert!(!ready_labels.iter().any(|l| l.contains("Stop")));

        let running_labels = keyboard_labels(&running_keyboard());
        assert!(running_labels.iter().any(|l| l.contains("Stop")));
        assert!(running_labels.iter().any(|l| l.contains("Refresh")));
        assert!(!running_labels.iter().any(|l| l.contains("Budget")));
        assert!(!running_labels.iter().any(|l| l.contains("Market")));
        assert!(!running_labels.iter().any(|l| l.contains("Start Auto")));
    }

    #[test]
    fn live_panel_refresh_rate_limits_fill_updates_and_periodic_ticks() {
        assert!(live_panel_refresh_due(10_000, 0, false));
        assert!(!live_panel_refresh_due(12_000, 10_000, true));
        assert!(live_panel_refresh_due(13_000, 10_000, true));
        assert!(!live_panel_refresh_due(14_000, 10_000, false));
        assert!(live_panel_refresh_due(15_000, 10_000, false));
    }

    #[test]
    fn active_mm_status_line_shows_running_or_paused_without_underscores() {
        let mut live = stopped_status();
        live.running = true;
        live.paused = false;
        live.stopped_at_ms = 0;
        live.started_at_ms = chrono::Utc::now().timestamp_millis() - 12_000;
        live.market_symbol = "BTC_USDT".into();
        let running = format_active_mm_status_line(&live);
        assert!(
            running.starts_with("🤖 Active MM: 🟢 RUNNING · BTC-USDT"),
            "{running}"
        );
        assert!(running.contains("Vol $12,345.67"), "{running}");
        assert!(running.contains("Fills 80"), "{running}");
        assert!(!running.contains('_'), "{running}");

        live.paused = true;
        let paused = format_active_mm_status_line(&live);
        assert!(paused.contains("⏸ PAUSED"), "{paused}");
        assert!(!paused.contains('_'), "{paused}");
    }

    #[test]
    fn more_passive_retry_moves_bid_down_and_ask_up_one_tick() {
        let (bid_str, bid) = more_passive_quote_price(true, 100_000.1, 0.1, 1).unwrap();
        assert_eq!(bid_str, "100000.0");
        assert!((bid - 100_000.0).abs() < 1e-9);

        let (ask_str, ask) = more_passive_quote_price(false, 100_000.2, 0.1, 1).unwrap();
        assert_eq!(ask_str, "100000.3");
        assert!((ask - 100_000.3).abs() < 1e-9);
    }
}
