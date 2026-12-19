//! Application configuration loaded from environment variables.
//!
//! Required variables:
//! - `TELEGRAM_BOT_TOKEN` — Telegram BotFather token
//! - `PRIVATE_KEY`        — IOTA bech32 private key (`iotaprivkey1…`)
//! - `ACCOUNT_ID`         — on-chain trading account object ID (`0x…`)
//!
//! Optional:
//! - `DEFAULT_MARKET`     — default market object ID if omitted from commands
//! - `NETWORK`            — `testnet` (default) or `mainnet`; default network for new users
//! - `TESTNET_ACCOUNT_ID` — optional admin fallback account on testnet (`0x…`)
//! - `TESTNET_PRIVATE_KEY` — optional admin fallback IOTA key for testnet (`iotaprivkey1…`)

use crate::error::BotError;
use serde::{Deserialize, Serialize};
use std::env;
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct Config {
    /// Telegram bot token
    pub telegram_token: String,
    /// IOTA bech32 private key (never logged)
    pub private_key: String,
    /// On-chain trading account object ID for the configured default network
    pub account_id: String,
    /// Optional admin fallback account ID on testnet
    pub testnet_account_id: Option<String>,
    /// Optional admin fallback private key on testnet. Never logged.
    pub testnet_private_key: Option<String>,
    /// Optional default market object ID
    pub default_market: Option<String>,
    /// Default network for new users and process-level fallback
    pub network: Network,
    /// Master encryption key for user private keys
    pub encryption_key: String,
    /// Telegram user ID authorized for admin commands
    pub admin_user_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    Testnet,
    Mainnet,
}

impl Network {
    pub const ALL: [Network; 2] = [Network::Mainnet, Network::Testnet];

    pub fn indexer_url(self) -> &'static str {
        match self {
            Network::Testnet => "https://indexer.api.testnet.real.xyz",
            Network::Mainnet => "https://indexer.api.real.xyz",
        }
    }

    /// Matching-engine / sequencer URL from the official Real.xyz SDK network map.
    pub fn matching_url(self) -> &'static str {
        match self {
            Network::Testnet => "https://matching.api.testnet.real.xyz",
            Network::Mainnet => "https://sequencer.api.real.xyz",
        }
    }

    pub fn chain_id(self) -> &'static str {
        match self {
            Network::Testnet => "real-t-0001",
            Network::Mainnet => "real-0001",
        }
    }

    pub fn app_url(self) -> &'static str {
        match self {
            Network::Testnet => "https://testnet.real.xyz",
            Network::Mainnet => "https://real.xyz",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Network::Testnet => "testnet",
            Network::Mainnet => "mainnet",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Network::Testnet => "🧪 TESTNET",
            Network::Mainnet => "🟢 MAINNET",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Network::Testnet => "Testnet",
            Network::Mainnet => "Mainnet",
        }
    }

    pub fn other(self) -> Network {
        match self {
            Network::Testnet => Network::Mainnet,
            Network::Mainnet => Network::Testnet,
        }
    }

    pub fn parse(value: &str) -> Option<Network> {
        match value.trim().to_ascii_lowercase().as_str() {
            "testnet" | "test" | "t" => Some(Network::Testnet),
            "mainnet" | "main" | "m" => Some(Network::Mainnet),
            _ => None,
        }
    }
}

impl FromStr for Network {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Network::parse(s).ok_or_else(|| format!("unknown network `{s}`"))
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl Config {
    /// Read and validate all required environment variables.
    pub fn from_env() -> Result<Self, BotError> {
        let telegram_token = require_env("TELEGRAM_BOT_TOKEN")?;
        let private_key = require_env("PRIVATE_KEY")?;
        let account_id = require_env("ACCOUNT_ID")?;
        let default_market = env::var("DEFAULT_MARKET").ok();

        // Validate formats eagerly so we fail fast on startup
        if !private_key.starts_with("iotaprivkey1") {
            return Err(BotError::Config(
                "PRIVATE_KEY must be an IOTA bech32 key starting with 'iotaprivkey1'".into(),
            ));
        }

        if !account_id.starts_with("0x") {
            return Err(BotError::Config(
                "ACCOUNT_ID must be a 0x-prefixed hex object ID".into(),
            ));
        }

        if let Some(ref m) = default_market {
            if !m.starts_with("0x") {
                return Err(BotError::Config(
                    "DEFAULT_MARKET must be a 0x-prefixed hex object ID".into(),
                ));
            }
        }

        let testnet_account_id = env::var("TESTNET_ACCOUNT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(ref id) = testnet_account_id {
            if !id.starts_with("0x") {
                return Err(BotError::Config(
                    "TESTNET_ACCOUNT_ID must be a 0x-prefixed hex object ID".into(),
                ));
            }
        }

        let testnet_private_key = env::var("TESTNET_PRIVATE_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(ref key) = testnet_private_key {
            if !key.starts_with("iotaprivkey1") {
                return Err(BotError::Config(
                    "TESTNET_PRIVATE_KEY must be an IOTA bech32 key starting with 'iotaprivkey1'"
                        .into(),
                ));
            }
        }

        let network = match env::var("NETWORK").as_deref() {
            Ok("mainnet") => Network::Mainnet,
            _ => Network::Testnet, // default
        };

        let encryption_key = env::var("ENCRYPTION_KEY").unwrap_or_else(|_| {
            format!("realtgbot_enc_{private_key}")
        });

        let admin_user_id = env::var("ADMIN_USER_ID")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());

        Ok(Self {
            telegram_token,
            private_key,
            account_id,
            testnet_account_id,
            testnet_private_key,
            default_market,
            network,
            encryption_key,
            admin_user_id,
        })
    }
}

fn require_env(key: &str) -> Result<String, BotError> {
    env::var(key).map_err(|_| {
        BotError::Config(format!(
            "Required environment variable '{}' is not set",
            key
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_parse_and_endpoints_match_the_sdk() {
        assert_eq!(Network::parse("MAINNET"), Some(Network::Mainnet));
        assert_eq!(Network::parse("testnet"), Some(Network::Testnet));
        assert_eq!(
            Network::Testnet.indexer_url(),
            "https://indexer.api.testnet.real.xyz"
        );
        assert_eq!(
            Network::Mainnet.indexer_url(),
            "https://indexer.api.real.xyz"
        );
        assert_eq!(
            Network::Testnet.matching_url(),
            "https://matching.api.testnet.real.xyz"
        );
        assert_eq!(
            Network::Mainnet.matching_url(),
            "https://sequencer.api.real.xyz"
        );
        assert_eq!(Network::Testnet.chain_id(), "real-t-0001");
        assert_eq!(Network::Mainnet.chain_id(), "real-0001");
        assert_eq!(Network::Mainnet.other(), Network::Testnet);
        assert!(Network::Testnet.badge().contains("TESTNET"));
        assert!(Network::Mainnet.badge().contains("MAINNET"));
    }
}
