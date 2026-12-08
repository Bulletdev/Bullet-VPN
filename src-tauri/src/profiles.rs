use crate::db::Database;
use serde::{Deserialize, Deserializer, Serialize};
use std::sync::Arc;

fn deserialize_null_u16<'de, D>(deserializer: D) -> Result<u16, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<u16>::deserialize(deserializer).map(|v| v.unwrap_or(0))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum VpnType {
    #[default]
    Wireguard,
    Openvpn,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub vpn_type: VpnType,
    pub endpoint: String,
    #[serde(default)]
    pub server_pubkey: String,
    #[serde(default)]
    pub private_key: String,
    #[serde(default)]
    pub public_key: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub allowed_ips: String,
    #[serde(default)]
    pub dns: String,
    #[serde(default)]
    pub ovpn_config_path: String,
    #[serde(default)]
    pub multihop: bool,
    #[serde(default)]
    pub entry_profile_id: String,
    #[serde(default)]
    pub obfuscation: String,
    #[serde(default, deserialize_with = "deserialize_null_u16")]
    pub obfuscation_port: u16,
    #[serde(default, deserialize_with = "deserialize_null_u16")]
    pub mtu: u16,
    #[serde(default)]
    pub preshared_key: String,
    #[serde(default)]
    pub daita: bool,
}

pub struct ProfileStore {
    db: Arc<Database>,
}

impl ProfileStore {
    pub fn new(db: Arc<Database>) -> Self {
        ProfileStore { db }
    }

    pub fn list(&self) -> Vec<Profile> {
        self.db.list_profiles()
    }

    pub fn get(&self, id: &str) -> Option<Profile> {
        self.db.get_profile(id)
    }

    pub fn add(&mut self, profile: Profile) {
        let _ = self.db.save_profile(&profile);
    }

    pub fn remove(&mut self, id: &str) {
        let _ = self.db.remove_profile(id);
    }

    pub fn save(&self) -> Result<(), String> {
        Ok(())
    }
}
