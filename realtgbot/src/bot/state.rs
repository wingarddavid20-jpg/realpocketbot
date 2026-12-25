//! Shared application state passed to every handler via `dptree`.

use crate::{
    alerts::AlertStore,
    config::{Config, Network},
    trading::{TradingClient, TradingHub},
    users::{NetworkAccount, NetworkPrefStore, StoredUser, UserStore},
};
use std::{collections::HashMap, sync::Arc};
use teloxide::types::ChatId;
use tokio::sync::RwLock;

pub const BTC_MARKET: &str = "0x03d9f492be9ec3289c0ecbd5b60e9df3c8c74bb5fd51f697a2b85f065f51a9d5";
pub const ETH_MARKET: &str = "0xc677aafef3f33649973c8d86acb0f929f54fe1a6168b200399b9465d9e0fd00c";
pub const SOL_MARKET: &str = "0xca22f2b22f8c16be70d29e5cc8434bedb778c51d6cb224b64c3ee7d152567936";
pub const HYPE_MARKET: &str = "0x7fa781f5e1d1da7165cf96e5a6898235f55f2d812dd429d3feed69ff776dfa70";
pub const XAUT_MARKET: &str = "0x16e576efa4a6f5e27380390c100196c91f89abc5e07307d0e342ed0e61823cd6";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradeDirection {
    Long,
    Short,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderTypeChoice {
    Market,
    Limit,
}

#[derive(Debug, Clone)]
pub enum TradeStep {
    AwaitingPrivateKey,
    AwaitingMarket,
    AwaitingUsdAmount,
    AwaitingLeverage { usd_amount: f64 },
    AwaitingOrderType { usd_amount: f64, leverage: f64 },
    AwaitingLimitPrice { usd_amount: f64, leverage: f64 },
    AwaitingAlertTarget { market_id: String, symbol: String },
    AwaitingClosePercentage { market_id: String, symbol: String },
}

#[derive(Debug, Clone)]
pub struct PendingTrade {
    pub direction: TradeDirection,
    pub market_id: String,
    pub market_symbol: String,
    pub step: TradeStep,
}

/// Account IDs for the network a user currently has selected.
#[derive(Debug, Clone)]
pub struct ActiveAccount {
    pub network: Network,
    pub account_id: String,
    pub indexer_account_id: Option<String>,
    pub trading_account_object_id: Option<String>,
}

/// State shared across all Telegram handlers.
pub struct BotState {
    pub config: Config,
    pub trading: TradingHub,
    pub users: Arc<UserStore>,
    pub alerts: Arc<AlertStore>,
    pub network_prefs: Arc<NetworkPrefStore>,
    sessions: RwLock<HashMap<ChatId, PendingTrade>>,
    pub mm: crate::bot::mm::MmStore,
}

impl BotState {
    pub fn new(
        config: Config,
        trading: TradingHub,
        users: Arc<UserStore>,
        alerts: Arc<AlertStore>,
        network_prefs: Arc<NetworkPrefStore>,
    ) -> Self {
        Self {
            config,
            trading,
            users,
            alerts,
            network_prefs,
            sessions: RwLock::new(HashMap::new()),
            mm: crate::bot::mm::MmStore::new(),
        }
    }

    pub async fn set_session(&self, chat_id: ChatId, trade: PendingTrade) {
        let mut map = self.sessions.write().await;
        map.insert(chat_id, trade);
    }

    pub async fn get_session(&self, chat_id: ChatId) -> Option<PendingTrade> {
        let map = self.sessions.read().await;
        map.get(&chat_id).cloned()
    }

    pub async fn clear_session(&self, chat_id: ChatId) {
        let mut map = self.sessions.write().await;
        map.remove(&chat_id);
    }

    pub fn client(&self, network: Network) -> &TradingClient {
        self.trading.client(network)
    }

    /// Resolve the network this Telegram user currently has selected.
    pub async fn network_for(&self, user_id: u64) -> Network {
        if let Some(user) = self.users.get_user(user_id).await {
            return user.selected_network_or(self.config.network);
        }
        self.network_prefs
            .get(user_id)
            .await
            .unwrap_or(self.config.network)
    }

    pub async fn client_for_user(&self, user_id: u64) -> TradingClient {
        let network = self.network_for(user_id).await;
        self.client(network).clone()
    }

    pub async fn set_network_for(&self, user_id: u64, network: Network) {
        if let Some(mut user) = self.users.get_user(user_id).await {
            user.migrate_legacy_mainnet_wallet();
            user.hydrate_legacy_accounts(Network::Mainnet);
            user.selected_network = Some(network.as_str().to_string());
            let _ = self.users.save_user(user).await;
        }
        let _ = self.network_prefs.set(user_id, network).await;
    }

    /// Load a user record, migrate legacy Mainnet credentials, and refresh the selected network account.
    pub async fn hydrated_user(&self, user_id: u64) -> Option<StoredUser> {
        let mut user = self.users.get_user(user_id).await?;
        let migrated = user.migrate_legacy_mainnet_wallet();
        user.hydrate_legacy_accounts(Network::Mainnet);
        let network = user.selected_network_or(self.config.network);
        let mut changed = migrated;
        if let Some(wallet) = user.wallet(network).cloned() {
            if !wallet.is_present() {
                if let Some(lookup) = self
                    .client(network)
                    .lookup_account_by_address(&wallet.address)
                    .await
                {
                    let mut updated = wallet;
                    updated.account_id = lookup.account_id.clone();
                    updated.indexer_account_id = Some(lookup.account_id);
                    updated.trading_account_object_id = lookup.trading_account_object_id;
                    user.set_wallet(network, updated);
                    changed = true;
                }
            }
        }
        if changed {
            user.sync_legacy_fields(Network::Mainnet);
            let _ = self.users.save_user(user.clone()).await;
        }
        Some(user)
    }

    pub async fn is_connected_on(&self, user_id: u64, network: Network) -> bool {
        self.hydrated_user(user_id)
            .await
            .map(|user| user.is_connected_on(network))
            .unwrap_or(false)
    }

    pub async fn active_wallet_key(&self, user_id: u64) -> Result<String, String> {
        let network = self.network_for(user_id).await;
        let user = self
            .hydrated_user(user_id)
            .await
            .ok_or_else(|| missing_wallet_message(network))?;
        user.wallet(network)
            .map(|wallet| wallet.encrypted_privkey.clone())
            .ok_or_else(|| missing_wallet_message(network))
    }

    pub async fn active_account(&self, user_id: u64) -> Result<ActiveAccount, String> {
        let network = self.network_for(user_id).await;
        let user = match self.hydrated_user(user_id).await {
            Some(u) => u,
            None => {
                return Err(missing_wallet_message(network));
            }
        };
        let wallet = match user.wallet(network) {
            Some(wallet) => wallet,
            None => return Err(missing_wallet_message(network)),
        };
        if wallet.is_present() {
            Ok(ActiveAccount {
                network,
                account_id: wallet.account_id.clone(),
                indexer_account_id: wallet
                    .indexer_account_id
                    .clone()
                    .or_else(|| Some(wallet.account_id.clone())),
                trading_account_object_id: wallet.trading_account_object_id.clone(),
            })
        } else {
            Err(missing_account_message(network, &wallet.address))
        }
    }

    /// Resolve a market identifier dynamically: accepts short symbols like "btc", "eth", "sol", "hype",
    /// full pair names like "BTC-USDT", or explicit "0x..." IDs.
    /// Falls back to `DEFAULT_MARKET` if empty.
    pub fn resolve_market(&self, provided: &str) -> Option<String> {
        self.resolve_market_on(self.config.network, provided)
    }

    pub fn resolve_market_on(&self, network: Network, provided: &str) -> Option<String> {
        let trimmed = provided.trim();
        let client = self.client(network);
        if trimmed.is_empty() {
            if network == self.config.network {
                if let Some(ref def) = self.config.default_market {
                    return Some(def.clone());
                }
            }
            return client
                .get_cached_markets()
                .first()
                .map(|m| m.market_id.clone());
        }

        client.resolve_market(trimmed)
    }

    /// Format a market ID into a user-friendly name (e.g. "BTC", "ETH", "SOL", "HYPE").
    pub fn market_name(market_id: &str) -> String {
        if let Some(name) = crate::trading::get_cached_market_name(market_id) {
            return name;
        }

        if market_id.eq_ignore_ascii_case(BTC_MARKET) {
            "BTC".into()
        } else if market_id.eq_ignore_ascii_case(ETH_MARKET) {
            "ETH".into()
        } else if market_id.eq_ignore_ascii_case(SOL_MARKET) {
            "SOL".into()
        } else if market_id.eq_ignore_ascii_case(HYPE_MARKET) {
            "HYPE".into()
        } else if market_id.eq_ignore_ascii_case(XAUT_MARKET) {
            "XAUT".into()
        } else if market_id.len() > 10 {
            format!("{}…{}", &market_id[..6], &market_id[market_id.len() - 4..])
        } else {
            market_id.to_string()
        }
    }

    /// Summary of all currently available short market names (e.g. "btc, eth, sol, hype").
    pub fn available_markets_summary(&self) -> String {
        self.available_markets_summary_on(self.config.network)
    }

    pub fn available_markets_summary_on(&self, network: Network) -> String {
        let markets = self.client(network).get_cached_markets();
        markets
            .iter()
            .map(|m| m.short_name.clone())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub fn missing_wallet_message(network: Network) -> String {
    format!(
        "⚠️ *{} wallet not connected*\n\n\
         Connect the IOTA wallet for *{}* before trading on this network.\n\
         Your {} wallet is stored separately and was not changed.\n\n\
         Tap *Connect {} Wallet* or send `/connect`.",
        network.display_name(),
        network.display_name(),
        network.other().display_name(),
        network.display_name(),
    )
}

pub fn missing_account_message(network: Network, address: &str) -> String {
    let short = if address.len() > 14 {
        format!("{}…{}", &address[..8], &address[address.len() - 6..])
    } else {
        address.to_string()
    };
    format!(
        "⚠️ *No Real.xyz account on {}*\n\n\
         Wallet `{short}` is connected, but this address does not have a trading account on *{}* yet.\n\n\
         Create and fund an account at {}, then tap refresh or send /balance.\n\
         Your {} account is stored separately and was not changed.",
        network.display_name(),
        network.display_name(),
        network.app_url(),
        network.other().display_name(),
    )
}

/// Type alias for the shared state reference threaded through handlers.
pub type SharedState = Arc<BotState>;
