//! Telegram bot: command routing and handler dispatch.
//!
//! This module owns all `teloxide` types. `trading.rs` is never imported
//! directly by handlers — all calls go through `TradingClient`.

mod alerts_runner;
mod commands;
mod handlers;
pub mod mm;
pub mod state;

pub use state::BotState;

use crate::{config::Config, trading::TradingHub};
use teloxide::{
    dispatching::UpdateFilterExt, dptree, prelude::*, types::Message, utils::command::BotCommands,
};
use tracing::info;

/// Start the bot and block until a shutdown signal is received.
pub async fn run(cfg: Config, trading: TradingHub) -> anyhow::Result<()> {
    let bot = Bot::new(&cfg.telegram_token);

    // Register all commands with Telegram so they show in the menu
    // Keep `/mm` off the public command list. The admin chat gets it separately
    // when ADMIN_USER_ID is set; typed `/mm` is still parsed and then gated.
    let public_commands: Vec<_> = commands::Command::bot_commands()
        .into_iter()
        .filter(|c| c.command != "mm")
        .collect();
    bot.set_my_commands(public_commands).await?;
    if let Some(admin_id) = cfg.admin_user_id {
        use teloxide::types::{BotCommandScope, ChatId, Recipient};
        let _ = bot
            .set_my_commands(commands::Command::bot_commands())
            .scope(BotCommandScope::Chat {
                chat_id: Recipient::Id(ChatId(admin_id as i64)),
            })
            .await;
    }

    info!("Bot started — listening for commands");

    // Persistent stores for encrypted keys and price alerts (supports configurable DATA_DIR e.g. /data)
    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| ".".into());
    info!(data_dir = %data_dir, "Persistent storage directory configured");
    let users_path = format!("{data_dir}/users.json");
    let alerts_path = format!("{data_dir}/alerts.json");
    let prefs_path = format!("{data_dir}/network_prefs.json");

    let users = std::sync::Arc::new(crate::users::UserStore::new(users_path));
    let alerts = std::sync::Arc::new(crate::alerts::AlertStore::new(alerts_path));
    let network_prefs = std::sync::Arc::new(crate::users::NetworkPrefStore::new(prefs_path));

    // Shared application state threaded through every handler
    let state = std::sync::Arc::new(state::BotState::new(
        cfg,
        trading,
        users,
        alerts,
        network_prefs,
    ));

    // Spawn background price alert checker
    let alert_checker_bot = bot.clone();
    let alert_checker_state = state.clone();
    tokio::spawn(async move {
        alerts_runner::run_alert_checker(alert_checker_bot, alert_checker_state).await;
    });

    // Build the dispatcher: messages (commands & conversation) + button callbacks
    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .branch(
                    dptree::entry()
                        .filter_command::<commands::Command>()
                        .endpoint(handlers::handle_command),
                )
                .branch(dptree::endpoint(handlers::handle_message)),
        )
        .branch(Update::filter_callback_query().endpoint(handlers::handle_callback));

    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;

    Ok(())
}
