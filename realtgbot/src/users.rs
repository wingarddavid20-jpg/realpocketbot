//! Multi-user storage manager for encrypted user wallets.
//!
//! Stores user profiles in `users.json`. Only encrypted private keys are stored.
//! Plaintext keys are never persisted or exposed.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::{error, info};

use crate::config::Network;
use crate::error::{BotError, BotResult};

/// Per-network wallet and Real.xyz account identifiers.
///
/// Real.xyz issues a different IOTA wallet for Mainnet and Testnet, so each
/// network stores its own encrypted key, address, and account IDs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkAccount {
    /// Account ID ("id" from indexer), used for placing orders and querying positions/balance.
    #[serde(default)]
    pub account_id: String,
    /// On-chain trading account object ID ("account_object_id" from indexer).
    #[serde(default)]
    pub trading_account_object_id: Option<String>,
    /// Indexer account ID alias (kept for backwards compatibility).
    #[serde(default)]
    pub indexer_account_id: Option<String>,
    /// IOTA wallet address for this network.
    #[serde(default)]
    pub address: String,
    /// AES-256-GCM ciphertext of this network's private key. Never plaintext.
    #[serde(default)]
    pub encrypted_privkey: String,
    #[serde(default)]
    pub connected_at: i64,
}

impl NetworkAccount {
    pub fn is_present(&self) -> bool {
        !self.account_id.trim().is_empty()
    }

    pub fn is_connected(&self) -> bool {
        !self.encrypted_privkey.trim().is_empty() && !self.address.trim().is_empty()
    }

    pub fn from_lookup(account_id: String, trading_account_object_id: Option<String>) -> Self {
        Self {
            indexer_account_id: Some(account_id.clone()),
            account_id,
            trading_account_object_id,
            ..Self::default()
        }
    }

    pub fn from_wallet(
        address: String,
        encrypted_privkey: String,
        account_id: String,
        trading_account_object_id: Option<String>,
        connected_at: i64,
    ) -> Self {
        let indexer_account_id = if account_id.trim().is_empty() {
            None
        } else {
            Some(account_id.clone())
        };
        Self {
            account_id,
            trading_account_object_id,
            indexer_account_id,
            address,
            encrypted_privkey,
            connected_at,
        }
    }
}

/// Profile of a registered Telegram user.
///
/// Notice: `encrypted_privkey` is ciphertext only. The plain key is never stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredUser {
    pub telegram_id: u64,
    pub username: Option<String>,
    pub address: String,
    /// Account ID ("id" from indexer), used for placing orders and querying positions/balance.
    /// Kept as the default-network account for backwards-compatible `users.json` files.
    pub account_id: String,
    /// On-chain trading account object ID ("account_object_id" from indexer), kept for balance/deposit reads.
    #[serde(default)]
    pub trading_account_object_id: Option<String>,
    /// Indexer account ID alias (kept for backwards compatibility).
    #[serde(default)]
    pub indexer_account_id: Option<String>,
    pub encrypted_privkey: String,
    pub connected_at: i64,
    /// Currently selected Real.xyz network (`mainnet` or `testnet`). Absent on legacy records.
    #[serde(default)]
    pub selected_network: Option<String>,
    /// Mainnet account IDs, stored separately from testnet.
    #[serde(default)]
    pub mainnet_account: Option<NetworkAccount>,
    /// Testnet account IDs, stored separately from mainnet.
    #[serde(default)]
    pub testnet_account: Option<NetworkAccount>,
}

impl StoredUser {
    pub fn selected_network_or(&self, default: Network) -> Network {
        self.selected_network
            .as_deref()
            .and_then(Network::parse)
            .unwrap_or(default)
    }

    pub fn account_slot(&self, network: Network) -> Option<&NetworkAccount> {
        match network {
            Network::Mainnet => self.mainnet_account.as_ref(),
            Network::Testnet => self.testnet_account.as_ref(),
        }
        .filter(|slot| slot.is_present())
    }

    /// Connected wallet for one network. Account IDs alone do not count as a wallet.
    pub fn wallet(&self, network: Network) -> Option<&NetworkAccount> {
        match network {
            Network::Mainnet => self.mainnet_account.as_ref(),
            Network::Testnet => self.testnet_account.as_ref(),
        }
        .filter(|slot| slot.is_connected())
    }

    pub fn is_connected_on(&self, network: Network) -> bool {
        self.wallet(network).is_some()
    }

    pub fn has_any_wallet(&self) -> bool {
        self.is_connected_on(Network::Mainnet) || self.is_connected_on(Network::Testnet)
    }

    pub fn account_slot_mut(&mut self, network: Network) -> &mut Option<NetworkAccount> {
        match network {
            Network::Mainnet => &mut self.mainnet_account,
            Network::Testnet => &mut self.testnet_account,
        }
    }

    /// Copy legacy single-network IDs onto the default network without touching the other slot.
    pub fn hydrate_legacy_accounts(&mut self, default_network: Network) {
        self.migrate_legacy_mainnet_wallet();
        if self.account_slot(default_network).is_some() {
            return;
        }
        if default_network != Network::Mainnet {
            return;
        }
        if self.account_id.trim().is_empty() {
            return;
        }
        let slot = NetworkAccount {
            account_id: self.account_id.clone(),
            trading_account_object_id: self.trading_account_object_id.clone(),
            indexer_account_id: self
                .indexer_account_id
                .clone()
                .or_else(|| Some(self.account_id.clone())),
            address: self.address.clone(),
            encrypted_privkey: self.encrypted_privkey.clone(),
            connected_at: self.connected_at,
        };
        *self.account_slot_mut(default_network) = Some(slot);
    }

    /// Existing records stored one shared key. Keep those credentials as the Mainnet wallet.
    pub fn migrate_legacy_mainnet_wallet(&mut self) -> bool {
        let mut changed = false;
        let mainnet_connected = self
            .mainnet_account
            .as_ref()
            .map(|slot| slot.is_connected())
            .unwrap_or(false);
        if !mainnet_connected && !self.encrypted_privkey.trim().is_empty() {
            let mut wallet = self.mainnet_account.clone().unwrap_or_default();
            if wallet.address.trim().is_empty() {
                wallet.address = self.address.clone();
            }
            wallet.encrypted_privkey = self.encrypted_privkey.clone();
            if wallet.account_id.trim().is_empty() {
                wallet.account_id = self.account_id.clone();
            }
            if wallet.trading_account_object_id.is_none() {
                wallet.trading_account_object_id = self.trading_account_object_id.clone();
            }
            if wallet.indexer_account_id.is_none() {
                wallet.indexer_account_id = self
                    .indexer_account_id
                    .clone()
                    .or_else(|| Some(self.account_id.clone()));
            }
            if wallet.connected_at == 0 {
                wallet.connected_at = self.connected_at;
            }
            self.mainnet_account = Some(wallet);
            changed = true;
        }

        // A Testnet slot without its own key was looked up from the Mainnet address.
        // Real.xyz Testnet uses a different wallet, so that slot is not a Testnet connection.
        if let Some(slot) = &self.testnet_account {
            if !slot.is_connected() {
                self.testnet_account = None;
                changed = true;
            }
        }
        changed
    }

    /// Keep the legacy top-level IDs aligned with the Mainnet wallet.
    pub fn sync_legacy_fields(&mut self, _default_network: Network) {
        if let Some(slot) = self.wallet(Network::Mainnet).cloned() {
            self.address = slot.address;
            self.encrypted_privkey = slot.encrypted_privkey;
            self.account_id = slot.account_id;
            self.trading_account_object_id = slot.trading_account_object_id;
            self.indexer_account_id = slot.indexer_account_id;
            if slot.connected_at != 0 {
                self.connected_at = slot.connected_at;
            }
        }
    }

    pub fn set_network_account(&mut self, network: Network, account: NetworkAccount) {
        *self.account_slot_mut(network) = Some(account);
    }

    pub fn set_wallet(&mut self, network: Network, wallet: NetworkAccount) {
        *self.account_slot_mut(network) = Some(wallet);
        self.sync_legacy_fields(Network::Mainnet);
    }

    /// Remove only one network's wallet. Returns true if that network had a wallet.
    pub fn disconnect_wallet(&mut self, network: Network) -> bool {
        let existed = self.is_connected_on(network);
        *self.account_slot_mut(network) = None;
        if network == Network::Mainnet {
            self.address.clear();
            self.encrypted_privkey.clear();
            self.account_id.clear();
            self.trading_account_object_id = None;
            self.indexer_account_id = None;
        }
        existed
    }
}

/// Thread-safe in-memory cache backed by a JSON file on disk.
pub struct UserStore {
    file_path: PathBuf,
    users: RwLock<HashMap<u64, StoredUser>>,
}

impl UserStore {
    /// Load users from disk or create an empty store.
    pub fn new(path: impl AsRef<Path>) -> Self {
        let file_path = path.as_ref().to_path_buf();
        let users = if file_path.exists() {
            match std::fs::read_to_string(&file_path) {
                Ok(content) => match serde_json::from_str::<HashMap<u64, StoredUser>>(&content) {
                    Ok(mut map) => {
                        let mut modified = false;
                        for user in map.values_mut() {
                            // If user was saved under the old bug where account_id held the Trading Account Object ID
                            // and indexer_account_id held the Account ID:
                            if user.trading_account_object_id.is_none() {
                                if let Some(ref idx_id) = user.indexer_account_id {
                                    if !idx_id.is_empty() && idx_id != &user.account_id {
                                        user.trading_account_object_id = Some(user.account_id.clone());
                                        user.account_id = idx_id.clone();
                                        modified = true;
                                    }
                                }
                            }
                            if user.migrate_legacy_mainnet_wallet() {
                                user.sync_legacy_fields(Network::Mainnet);
                                modified = true;
                            }
                        }
                        if modified {
                            if let Ok(data) = serde_json::to_string_pretty(&map) {
                                let _ = std::fs::write(&file_path, data);
                                info!("Migrated existing users in storage to use Account ID as primary account_id");
                            }
                        }
                        info!(count = map.len(), "Loaded users from storage");
                        map
                    }
                    Err(e) => {
                        error!(error = %e, "Failed to parse users storage file; starting empty");
                        HashMap::new()
                    }
                },
                Err(e) => {
                    error!(error = %e, "Failed to read users storage file; starting empty");
                    HashMap::new()
                }
            }
        } else {
            HashMap::new()
        };

        Self {
            file_path,
            users: RwLock::new(users),
        }
    }

    /// Retrieve a user by their Telegram ID.
    pub async fn get_user(&self, telegram_id: u64) -> Option<StoredUser> {
        let guard = self.users.read().await;
        guard.get(&telegram_id).cloned()
    }

    /// Insert or update a user and flush to disk.
    pub async fn save_user(&self, user: StoredUser) -> BotResult<()> {
        let mut guard = self.users.write().await;
        guard.insert(user.telegram_id, user);

        let data = serde_json::to_string_pretty(&*guard)
            .map_err(|e| BotError::Internal(format!("Failed to serialize users: {e}")))?;

        if let Some(parent) = self.file_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }

        tokio::fs::write(&self.file_path, data)
            .await
            .map_err(|e| BotError::Internal(format!("Failed to write users file: {e}")))?;

        Ok(())
    }

    /// Remove a user from memory and disk.
    pub async fn remove_user(&self, telegram_id: u64) -> BotResult<bool> {
        let mut guard = self.users.write().await;
        let existed = guard.remove(&telegram_id).is_some();
        if existed {
            let data = serde_json::to_string_pretty(&*guard)
                .map_err(|e| BotError::Internal(format!("Failed to serialize users: {e}")))?;
            tokio::fs::write(&self.file_path, data)
                .await
                .map_err(|e| BotError::Internal(format!("Failed to write users file: {e}")))?;
        }
        Ok(existed)
    }

    /// Total number of registered users.
    pub async fn count(&self) -> usize {
        let guard = self.users.read().await;
        guard.len()
    }

    /// Retrieve all registered user records.
    pub async fn get_all_users(&self) -> Vec<StoredUser> {
        let guard = self.users.read().await;
        guard.values().cloned().collect()
    }
}

pub type SharedUserStore = Arc<UserStore>;

/// Guest network preference store for users who have not connected a wallet yet.
pub struct NetworkPrefStore {
    file_path: PathBuf,
    prefs: RwLock<HashMap<u64, Network>>,
}

impl NetworkPrefStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        let file_path = path.as_ref().to_path_buf();
        let prefs = if file_path.exists() {
            match std::fs::read_to_string(&file_path) {
                Ok(content) => serde_json::from_str::<HashMap<u64, Network>>(&content)
                    .unwrap_or_else(|e| {
                        error!(error = %e, "Failed to parse network prefs; starting empty");
                        HashMap::new()
                    }),
                Err(e) => {
                    error!(error = %e, "Failed to read network prefs; starting empty");
                    HashMap::new()
                }
            }
        } else {
            HashMap::new()
        };
        Self {
            file_path,
            prefs: RwLock::new(prefs),
        }
    }

    pub async fn get(&self, telegram_id: u64) -> Option<Network> {
        let guard = self.prefs.read().await;
        guard.get(&telegram_id).copied()
    }

    pub async fn set(&self, telegram_id: u64, network: Network) -> BotResult<()> {
        let mut guard = self.prefs.write().await;
        guard.insert(telegram_id, network);
        let data = serde_json::to_string_pretty(&*guard)
            .map_err(|e| BotError::Internal(format!("Failed to serialize network prefs: {e}")))?;
        if let Some(parent) = self.file_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        tokio::fs::write(&self.file_path, data)
            .await
            .map_err(|e| BotError::Internal(format!("Failed to write network prefs: {e}")))?;
        Ok(())
    }
}

pub type SharedNetworkPrefStore = Arc<NetworkPrefStore>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("realtgbot_{name}_{nanos}.json"))
    }

    #[test]
    fn legacy_users_json_loads_without_network_fields() {
        let path = temp_path("legacy_users");
        let legacy = r#"{
            "42": {
                "telegram_id": 42,
                "username": "alice",
                "address": "0xabc",
                "account_id": "0xacc",
                "encrypted_privkey": "cipher",
                "connected_at": 1
            }
        }"#;
        std::fs::write(&path, legacy).unwrap();
        let store = UserStore::new(&path);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let user = rt.block_on(store.get_user(42)).expect("legacy user");
        assert_eq!(user.account_id, "0xacc");
        assert_eq!(user.encrypted_privkey, "cipher");
        assert!(user.selected_network.is_none());
        let mainnet = user.wallet(Network::Mainnet).expect("legacy key becomes mainnet wallet");
        assert_eq!(mainnet.encrypted_privkey, "cipher");
        assert_eq!(mainnet.address, "0xabc");
        assert_eq!(mainnet.account_id, "0xacc");
        assert!(user.wallet(Network::Testnet).is_none());
        assert_eq!(user.selected_network_or(Network::Mainnet), Network::Mainnet);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hydrate_legacy_account_onto_default_network_only() {
        let mut user = StoredUser {
            telegram_id: 1,
            username: None,
            address: "0xabc".into(),
            account_id: "0xmain".into(),
            trading_account_object_id: Some("0xobj".into()),
            indexer_account_id: Some("0xmain".into()),
            encrypted_privkey: "cipher".into(),
            connected_at: 1,
            selected_network: None,
            mainnet_account: None,
            testnet_account: None,
        };
        user.hydrate_legacy_accounts(Network::Mainnet);
        assert_eq!(
            user.wallet(Network::Mainnet).unwrap().account_id,
            "0xmain"
        );
        assert_eq!(
            user.wallet(Network::Mainnet).unwrap().encrypted_privkey,
            "cipher"
        );
        assert!(user.wallet(Network::Testnet).is_none());

        user.set_wallet(
            Network::Testnet,
            NetworkAccount::from_wallet(
                "0xtestaddr".into(),
                "testcipher".into(),
                "0xtest".into(),
                Some("0xtobj".into()),
                2,
            ),
        );
        assert_eq!(
            user.wallet(Network::Mainnet).unwrap().encrypted_privkey,
            "cipher"
        );
        assert_eq!(
            user.wallet(Network::Testnet).unwrap().encrypted_privkey,
            "testcipher"
        );
        assert_eq!(
            user.wallet(Network::Testnet).unwrap().account_id,
            "0xtest"
        );
        assert!(user.disconnect_wallet(Network::Testnet));
        assert!(user.wallet(Network::Testnet).is_none());
        assert_eq!(
            user.wallet(Network::Mainnet).unwrap().encrypted_privkey,
            "cipher"
        );
        user.sync_legacy_fields(Network::Mainnet);
        assert_eq!(user.account_id, "0xmain");
        assert_eq!(user.encrypted_privkey, "cipher");
    }
}
