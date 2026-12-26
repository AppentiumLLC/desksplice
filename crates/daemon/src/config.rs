use desksplice_protocol::ScreenEdge;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::PathBuf;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedPeer {
    pub name: String,
    pub addr: SocketAddr,
    pub fingerprint: String,
    pub edge: ScreenEdge,
    #[serde(default)]
    pub auto_connect: bool,
    #[serde(default = "default_true")]
    pub swap_cmd_ctrl: bool,
}

pub fn encode_invite(name: &str, addr: SocketAddr, fingerprint: &str) -> String {
    format!("desksplice://{name}@{addr}?fp={fingerprint}")
}

pub fn decode_invite(uri: &str) -> Option<(String, SocketAddr, String)> {
    let rest = uri.trim().strip_prefix("desksplice://")?;
    let (authority, query) = rest.split_once("?fp=")?;
    let (name, addr_str) = authority.split_once('@')?;
    let addr: SocketAddr = addr_str.parse().ok()?;
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), addr, query.to_string()))
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfig {
    pub peers: Vec<TrustedPeer>,
}

impl AppConfig {
    pub fn dir() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("desksplice")
    }

    pub fn path() -> PathBuf {
        Self::dir().join("config.toml")
    }

    pub fn downloads_dir() -> PathBuf {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|h| PathBuf::from(h).join("Downloads").join("DeskSplice"))
            .unwrap_or_else(|| PathBuf::from("DeskSpliceDownloads"))
    }

    pub fn load() -> Self {
        let path = Self::path();
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), Box<dyn std::error::Error>> {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn upsert_peer(&mut self, peer: TrustedPeer) {
        if let Some(existing) = self.peers.iter_mut().find(|p| p.name == peer.name) {
            *existing = peer;
        } else {
            self.peers.push(peer);
        }
    }

    pub fn find_by_addr(&self, addr: SocketAddr) -> Option<&TrustedPeer> {
        self.peers.iter().find(|p| p.addr == addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_toml_config() {
        let mut cfg = AppConfig::default();
        cfg.upsert_peer(TrustedPeer {
            name: "win-pc".into(),
            addr: "192.168.1.50:41820".parse().unwrap(),
            fingerprint: "AA:BB:CC".into(),
            edge: ScreenEdge::Right,
            auto_connect: true,
            swap_cmd_ctrl: true,
        });
        let raw = toml::to_string_pretty(&cfg).unwrap();
        let parsed: AppConfig = toml::from_str(&raw).unwrap();
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn roundtrips_invite_uri() {
        let addr: SocketAddr = "192.168.1.25:41820".parse().unwrap();
        let uri = encode_invite("macbook", addr, "AA:BB:CC");
        let parsed = decode_invite(&uri).unwrap();
        assert_eq!(parsed, ("macbook".into(), addr, "AA:BB:CC".into()));
    }
}
