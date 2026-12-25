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
        self, apply_budget, build_quote_plan, circuit_breaker_tripped, drawdown_triggered,
        is_mm_admin, min_notional_warning, should_replace_quote, signed_position_qty, MmParams,
        QuoteMode, QuoteOrder, QuotePlan, DEFAULT_MARKET,
    },
    trading::{MarketInfo, OpenLimitOrder, TradingClient},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmInputField {
    Budget,
    OrderSize,
    SpreadBps,
    MaxInventory,
    MaxLoss,
    RefreshSecs,
}

#[derive(Debug, Clone)]
pub struct MmStatus {
    pub running: bool,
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
}

impl Default for MmStatus {
    fn default() -> Self {
        Self {
            running: false,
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
    started_at_ms: i64,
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
            started_at_ms: 0,
        }
    }
}

pub struct MmStore {
    inner: RwLock<MmRuntime>,
}

impl MmStore {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(MmRuntime::default()),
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

fn panel_keyboard(running: bool) -> InlineKeyboardMarkup {
    let mut rows = vec![
        vec![InlineKeyboardButton::callback("💰 Set Budget", "mm:bud")],
        vec![
            InlineKeyboardButton::callback("🪙 Market", "mm:mkt"),
            InlineKeyboardButton::callback("💵 Size", "mm:sz"),
        ],
        vec![
            InlineKeyboardButton::callback("📏 Spread", "mm:sp"),
            InlineKeyboardButton::callback("📦 Inventory", "mm:inv"),
        ],
        vec![
            InlineKeyboardButton::callback("🛑 Max loss", "mm:loss"),
            InlineKeyboardButton::callback("⏱ Interval", "mm:int"),
        ],
    ];
    if running {
        rows.push(vec![InlineKeyboardButton::callback(
            "🛑 Stop & Cancel All",
            "mm:stop",
        )]);
    } else {
        rows.push(vec![InlineKeyboardButton::callback(
            "▶️ Start MM",
            "mm:start",
        )]);
    }
    rows.push(vec![
        InlineKeyboardButton::callback("🔄 Refresh", "mm:refresh"),
        InlineKeyboardButton::callback("⬅️ Back", "menu:main"),
    ]);
    InlineKeyboardMarkup::new(rows)
}

fn preset_keyboard(prefix: &str, values: &[&str], custom: &str) -> InlineKeyboardMarkup {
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
    rows.push(vec![InlineKeyboardButton::callback("⬅️ Back", "mm:panel")]);
    InlineKeyboardMarkup::new(rows)
}

fn format_panel(
    network: Network,
    params: &MmParams,
    status: &MmStatus,
    rules_warning: Option<&str>,
) -> String {
    let run_network = status.network.unwrap_or(network);
    let state = if status.running { "Running" } else { "Stopped" };
    let pnl = status.current_equity - status.start_equity;
    let bid = status.bid.as_deref().unwrap_or("—");
    let ask = status.ask.as_deref().unwrap_or("—");
    let mut text = format!(
        "🤖 *Market Maker*\n\
         {}\n\n\
         • State: *{state}*\n\
         • Network: *{}*\n\
         • Market: *{}*\n\
         • Budget: *${:.2}*\n\
         • Size: *${:.2}* · Spread: *{:.0} bps*\n\
         • Max inventory: *${:.2}* · Max loss: *${:.2}*\n\
         • Interval: *{}s*\n\n\
         • Resting bid: `{}`\n\
         • Resting ask: `{}`\n\
         • Position: `{:.6}` (~${})\n\
         • Session volume: *${}*\n\
         • Fills: *{}*\n\
         • Equity: *${}* → *${}* · PnL *${:.2}*\n\
         • Last: {}",
        run_network.badge(),
        mm::network_lock_label(run_network),
        params.market_symbol,
        params.budget_usd,
        params.order_size_usd,
        params.spread_bps,
        params.max_inventory_usd,
        params.max_loss_usd,
        params.refresh_secs,
        bid,
        ask,
        status.position_qty,
        format_usd(status.position_usd),
        format_usd(status.session_volume),
        status.fills,
        format_usd(status.start_equity),
        format_usd(status.current_equity),
        pnl,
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
    let warning = selected_market(trading, &params)
        .await
        .and_then(|m| min_notional_warning(params.order_size_usd, m.mm_rules()));
    let text = format_panel(network, &params, &status, warning.as_deref());
    edit_or_send(
        bot,
        chat_id,
        message_id,
        &text,
        panel_keyboard(status.running),
    )
    .await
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
        return Some(Err("Usage: `/mm` or `/mm budget 20`".into()));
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
    show_panel(bot, chat_id, message_id, user_id, state).await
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
    match parse_budget_command(args) {
        None => show_panel(bot, chat_id, None, user_id, state).await,
        Some(Ok(budget)) => set_budget_and_show(bot, chat_id, None, user_id, state, budget).await,
        Some(Err(msg)) if msg == "prompt-custom" => {
            if state.mm.is_running().await {
                bot.send_message(chat_id, "Stop MM before changing budget.")
                    .await?;
            } else {
                state.mm.set_input(chat_id, MmInputField::Budget).await;
                bot.send_message(chat_id, "Send the MM budget in USD, e.g. 20 or 200.")
                    .await?;
            }
            show_panel(bot, chat_id, None, user_id, state).await
        }
        Some(Err(msg)) => {
            bot.send_message(chat_id, msg)
                .parse_mode(ParseMode::Markdown)
                .await?;
            show_panel(bot, chat_id, None, user_id, state).await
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
    rows.push(vec![InlineKeyboardButton::callback("⬅️ Back", "mm:panel")]);
    let text = format!(
        "🤖 *MM Market*\n{}\n\nPick a live market on this network:",
        network.badge()
    );
    edit_or_send(
        bot,
        chat_id,
        message_id,
        &text,
        InlineKeyboardMarkup::new(rows),
    )
    .await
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

fn parse_positive(text: &str) -> Option<f64> {
    let cleaned = text.trim().trim_start_matches('$').replace(',', "");
    cleaned.parse::<f64>().ok().filter(|v| *v > 0.0)
}

pub async fn handle_custom_input(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    state: &BotState,
    text: &str,
) -> ResponseResult<bool> {
    let Some(field) = state.mm.take_input(chat_id).await else {
        return Ok(false);
    };
    if !is_mm_admin(state.config.admin_user_id, user_id) {
        return Ok(true);
    }
    if state.mm.is_running().await {
        bot.send_message(chat_id, "Stop the Market Maker before changing settings.")
            .await?;
        show_panel(bot, chat_id, None, user_id, state).await?;
        return Ok(true);
    }
    let Some(value) = parse_positive(text) else {
        state.mm.set_input(chat_id, field).await;
        bot.send_message(
            chat_id,
            "Send a positive number, or tap Back on the MM panel.",
        )
        .await?;
        return Ok(true);
    };
    {
        let mut guard = state.mm.inner.write().await;
        match field {
            MmInputField::Budget => apply_budget(&mut guard.params, value),
            MmInputField::OrderSize => guard.params.order_size_usd = value,
            MmInputField::SpreadBps => guard.params.spread_bps = value,
            MmInputField::MaxInventory => guard.params.max_inventory_usd = value,
            MmInputField::MaxLoss => guard.params.max_loss_usd = value,
            MmInputField::RefreshSecs => {
                guard.params.refresh_secs = value.round().clamp(2.0, 60.0) as u64
            }
        }
    }
    show_panel(bot, chat_id, None, user_id, state).await?;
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

    // Optional env fallback for the admin when no per-network wallet is connected.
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
        return show_panel(bot, chat_id, None, user_id, state).await;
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

    let (stop_tx, stop_rx) = watch::channel(false);
    {
        let mut guard = state.mm.inner.write().await;
        guard.params.market_id = market.market_id.clone();
        guard.params.market_symbol = market.symbol.clone();
        guard.params.short_name = market.short_name.clone();
        guard.account_id = account_id.clone();
        guard.indexer_id = indexer_id.clone();
        guard.user_key = user_key;
        guard.chat_id = Some(chat_id);
        guard.started_at_ms = chrono::Utc::now().timestamp_millis();
        guard.stop_tx = Some(stop_tx);
        guard.status = MmStatus {
            running: true,
            network: Some(network),
            start_equity: balance.total_equity,
            current_equity: balance.total_equity,
            last_status: format!("Starting on {}", network.badge()),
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
        "Admin MM started"
    );

    let runner_state = state_arc.clone();
    let runner_bot = bot.clone();
    tokio::spawn(async move {
        run_mm_loop(runner_bot, runner_state, stop_rx).await;
    });

    bot.send_message(
        chat_id,
        format!(
            "▶️ Market Maker started on *{}* · *{}*.\nQuotes are post-only. Open /mm to watch status.",
            network.badge(),
            market.symbol
        ),
    )
    .parse_mode(ParseMode::Markdown)
    .await?;
    show_panel(bot, chat_id, None, user_id, state).await
}

async fn stop_mm(bot: &Bot, chat_id: ChatId, user_id: u64, state: &BotState, reason: &str) {
    let (stop_tx, network, account_id, user_key, market_id) = {
        let mut guard = state.mm.inner.write().await;
        let stop_tx = guard.stop_tx.take();
        let network = guard.status.network;
        let account_id = guard.account_id.clone();
        let user_key = guard.user_key.clone();
        let market_id = guard.params.market_id.clone();
        guard.status.running = false;
        guard.status.last_status = reason.to_string();
        guard.status.bid = None;
        guard.status.ask = None;
        (stop_tx, network, account_id, user_key, market_id)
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
    let _ = bot
        .send_message(chat_id, format!("🛑 Market Maker stopped. {reason}"))
        .await;
    let _ = show_panel(bot, chat_id, None, user_id, state).await;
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
        "mm:panel" | "mm:refresh" => {
            state.mm.clear_input(chat_id).await;
            show_panel(bot, chat_id, message_id, user_id, &state).await?;
        }
        "mm:start" => {
            start_mm(bot, chat_id, user_id, state.clone()).await?;
        }
        "mm:stop" => {
            stop_mm(bot, chat_id, user_id, &state, "Stopped by admin.").await;
        }
        "mm:bud" => {
            if state.mm.is_running().await {
                bot.send_message(chat_id, "Stop MM before changing budget.")
                    .await?;
            } else {
                edit_or_send(
                    bot,
                    chat_id,
                    message_id,
                    "💰 *Budget USD*\nSets how much the bot should use. Size becomes ~50% of budget (at least *$10* when budget is *$10+*), max inventory becomes the full budget, and max loss becomes *15%* of budget. You can still override Size, Inventory, and Max Loss afterwards.",
                    preset_keyboard("mm:bud", &["20", "50", "100", "200", "500"], "mm:budc"),
                )
                .await?;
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
            edit_or_send(
                bot,
                chat_id,
                message_id,
                "💵 *Order size USD*\nMainnet markets currently require at least *$10* notional.",
                preset_keyboard("mm:sz", &["5", "10", "15", "20"], "mm:szc"),
            )
            .await?;
        }
        "mm:sp" => {
            edit_or_send(
                bot,
                chat_id,
                message_id,
                "📏 *Spread from mid, in bps*",
                preset_keyboard("mm:sp", &["1", "2", "5", "10"], "mm:spc"),
            )
            .await?;
        }
        "mm:inv" => {
            edit_or_send(
                bot,
                chat_id,
                message_id,
                "📦 *Max inventory USD*",
                preset_keyboard("mm:inv", &["10", "20", "40"], "mm:invc"),
            )
            .await?;
        }
        "mm:loss" => {
            edit_or_send(
                bot,
                chat_id,
                message_id,
                "🛑 *Max loss / stop-loss USD*\nYou can override this up to *100%* of Budget if you want to risk the full amount.",
                preset_keyboard("mm:loss", &["2", "3", "5"], "mm:lossc"),
            )
            .await?;
        }
        "mm:int" => {
            edit_or_send(
                bot,
                chat_id,
                message_id,
                "⏱ *Refresh interval*",
                preset_keyboard("mm:int", &["3", "5", "10"], "mm:intc"),
            )
            .await?;
        }
        "mm:budc" | "mm:szc" | "mm:spc" | "mm:invc" | "mm:lossc" | "mm:intc" => {
            let field = match data {
                "mm:budc" => MmInputField::Budget,
                "mm:szc" => MmInputField::OrderSize,
                "mm:spc" => MmInputField::SpreadBps,
                "mm:invc" => MmInputField::MaxInventory,
                "mm:lossc" => MmInputField::MaxLoss,
                _ => MmInputField::RefreshSecs,
            };
            state.mm.set_input(chat_id, field).await;
            bot.send_message(chat_id, "Send the custom number now.")
                .await?;
        }
        other => {
            if state.mm.is_running().await
                && (other.starts_with("mm:m:")
                    || other.starts_with("mm:bud:")
                    || other.starts_with("mm:sz:")
                    || other.starts_with("mm:sp:")
                    || other.starts_with("mm:inv:")
                    || other.starts_with("mm:loss:")
                    || other.starts_with("mm:int:"))
            {
                bot.send_message(chat_id, "Stop MM before changing settings.")
                    .await?;
                return Ok(());
            }
            if let Some(sym) = other.strip_prefix("mm:m:") {
                apply_market(&state, user_id, sym).await;
                show_panel(bot, chat_id, message_id, user_id, &state).await?;
            } else if let Some(v) = other.strip_prefix("mm:bud:") {
                if let Some(n) = parse_positive(v) {
                    set_budget_and_show(bot, chat_id, message_id, user_id, &state, n).await?;
                }
            } else if let Some(v) = other.strip_prefix("mm:sz:") {
                if let Some(n) = parse_positive(v) {
                    state.mm.inner.write().await.params.order_size_usd = n;
                }
                show_panel(bot, chat_id, message_id, user_id, &state).await?;
            } else if let Some(v) = other.strip_prefix("mm:sp:") {
                if let Some(n) = parse_positive(v) {
                    state.mm.inner.write().await.params.spread_bps = n;
                }
                show_panel(bot, chat_id, message_id, user_id, &state).await?;
            } else if let Some(v) = other.strip_prefix("mm:inv:") {
                if let Some(n) = parse_positive(v) {
                    state.mm.inner.write().await.params.max_inventory_usd = n;
                }
                show_panel(bot, chat_id, message_id, user_id, &state).await?;
            } else if let Some(v) = other.strip_prefix("mm:loss:") {
                if let Some(n) = parse_positive(v) {
                    state.mm.inner.write().await.params.max_loss_usd = n;
                }
                show_panel(bot, chat_id, message_id, user_id, &state).await?;
            } else if let Some(v) = other.strip_prefix("mm:int:") {
                if let Some(n) = parse_positive(v) {
                    state.mm.inner.write().await.params.refresh_secs =
                        n.round().clamp(2.0, 60.0) as u64;
                }
                show_panel(bot, chat_id, message_id, user_id, &state).await?;
            }
        }
    }
    Ok(())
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
) -> Result<Option<String>, String> {
    match (target, resting) {
        (None, Some(resting)) => {
            trading
                .cancel_mm_order_by_id(account_id, key, market_id, resting.order_id)
                .await
                .map_err(|e| e.to_string())?;
            Ok(None)
        }
        (None, None) => Ok(None),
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
            Ok(Some(format!("{} @ {}", target.qty_str, target.price_str)))
        }
        (Some(target), maybe_resting) => {
            if let Some(resting) = maybe_resting {
                trading
                    .cancel_mm_order_by_id(account_id, key, market_id, resting.order_id)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let res = trading
                .place_mm_limit_order(
                    account_id,
                    key,
                    market_id,
                    is_buy,
                    &target.qty_str,
                    &target.price_str,
                    target.reduce_only,
                )
                .await
                .map_err(|e| e.to_string())?;
            if !res.success {
                return Err(res.error_msg.unwrap_or_else(|| "MM order rejected".into()));
            }
            Ok(Some(format!("{} @ {}", target.qty_str, target.price_str)))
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
    {
        let mut guard = state.mm.inner.write().await;
        guard.status.running = false;
        guard.status.last_status = reason.to_string();
        guard.status.bid = None;
        guard.status.ask = None;
        guard.stop_tx = None;
    }
    let _ = state
        .client(network)
        .cancel_mm_market_orders(account_id, key, market_id)
        .await;
    let _ = bot
        .send_message(
            chat_id,
            format!("🚨 *MM auto-halt on {}*\n\n{reason}", network.badge()),
        )
        .parse_mode(ParseMode::Markdown)
        .await;
}

async fn run_mm_loop(bot: Bot, state: Arc<BotState>, mut stop_rx: watch::Receiver<bool>) {
    let mut consecutive_errors = 0u32;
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

        let tick_result = mm_tick(
            &trading,
            &params,
            &account_id,
            indexer_id.as_deref(),
            key,
            started_at_ms,
            start_equity,
        )
        .await;

        match tick_result {
            Ok(update) => {
                consecutive_errors = 0;
                if let Some(reason) = update.halt_reason.clone() {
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
                }
            }
            Err(err) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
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

        let refresh = Duration::from_secs(params.refresh_secs.max(2));
        tokio::select! {
            _ = tokio::time::sleep(refresh) => {}
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break;
                }
            }
        }
    }

    // Best-effort cancel if the loop exited while orders might still rest.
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
}

async fn mm_tick(
    trading: &TradingClient,
    params: &MmParams,
    account_id: &str,
    indexer_id: Option<&str>,
    key: Option<&str>,
    started_at_ms: i64,
    start_equity: f64,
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
    if drawdown_triggered(start_equity, balance.total_equity, params.max_loss_usd) {
        return Ok(TickUpdate {
            bid: None,
            ask: None,
            position_qty: 0.0,
            position_usd: 0.0,
            session_volume: 0.0,
            fills: 0,
            current_equity: balance.total_equity,
            last_status: "Drawdown stop".into(),
            halt_reason: Some(format!(
                "Max loss hit: start equity ${:.2}, now ${:.2}, limit ${:.2}.",
                start_equity, balance.total_equity, params.max_loss_usd
            )),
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
    let plan: QuotePlan = build_quote_plan(book, signed_qty, mark, params, rules);

    let orders = trading
        .get_user_open_orders(account_id, None, indexer_id)
        .await
        .map_err(|e| e.to_string())?;
    let resting_bid = matching_order(&orders, &params.market_id, true);
    let resting_ask = matching_order(&orders, &params.market_id, false);

    // Inventory-mode changes cancel the side that should no longer rest.
    if plan.mode == QuoteMode::FlattenLong {
        if let Some(bid) = resting_bid {
            trading
                .cancel_mm_order_by_id(account_id, key, &params.market_id, bid.order_id)
                .await
                .map_err(|e| e.to_string())?;
        }
    } else if plan.mode == QuoteMode::FlattenShort {
        if let Some(ask) = resting_ask {
            trading
                .cancel_mm_order_by_id(account_id, key, &params.market_id, ask.order_id)
                .await
                .map_err(|e| e.to_string())?;
        }
    }

    let orders = trading
        .get_user_open_orders(account_id, None, indexer_id)
        .await
        .unwrap_or(orders);
    let resting_bid = matching_order(&orders, &params.market_id, true);

    let bid = sync_side(
        trading,
        account_id,
        key,
        &params.market_id,
        true,
        plan.bid.as_ref(),
        resting_bid,
        rules.tick(),
        rules.lot(),
    )
    .await?;
    // Re-read after a possible cancel-all inside sync_side.
    let orders = trading
        .get_user_open_orders(account_id, None, indexer_id)
        .await
        .unwrap_or_default();
    let resting_ask = matching_order(&orders, &params.market_id, false);
    let ask = sync_side(
        trading,
        account_id,
        key,
        &params.market_id,
        false,
        plan.ask.as_ref(),
        resting_ask,
        rules.tick(),
        rules.lot(),
    )
    .await?;

    let history = trading
        .get_user_trade_history(account_id, indexer_id, 50)
        .await
        .unwrap_or_default();
    let session_fills: Vec<_> = history
        .iter()
        .filter(|f| {
            f.timestamp >= started_at_ms
                && (f.market_symbol.eq_ignore_ascii_case(&params.market_symbol)
                    || f.market_symbol
                        .to_uppercase()
                        .starts_with(&market.base_asset.to_uppercase()))
        })
        .collect();
    let session_volume = session_fills.iter().map(|f| f.notional).sum();
    let fills = session_fills.len() as u64;

    let mode_label = match plan.mode {
        QuoteMode::TwoSided => "Quoting both sides",
        QuoteMode::FlattenLong => "Flattening long inventory",
        QuoteMode::FlattenShort => "Flattening short inventory",
    };
    let last_status = plan.warning.unwrap_or_else(|| mode_label.to_string());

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
    })
}
