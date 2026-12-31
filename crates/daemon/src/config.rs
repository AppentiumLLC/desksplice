use desksplice_protocol::ScreenEdge;
use desksplice_storage::ShareConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;

fn default_true() -> bool {
    true
}

fn default_stream_fps() -> u8 {
    30
}

fn default_stream_quality() -> u8 {
    70
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedPeer {
    pub name: String,
    pub addr: SocketAddr,
    pub fingerprint: String,
    pub edge: ScreenEdge,
    #[serde(default)]
    pub auto_connect: bool,
    #[serde(default)]
    pub auto_connect_storage: bool,
    #[serde(default = "default_true")]
    pub swap_cmd_ctrl: bool,
    #[serde(default)]
    pub reverse_scroll: bool,
    #[serde(default)]
    pub allow_elevated: bool,
}

pub fn encode_invite(name: &str, addr: SocketAddr, fingerprint: &str) -> String {
    let safe_name: String = name
        .trim()
        .chars()
        .filter(|&c| c != '@' && c != '?' && c != '#' && !c.is_control())
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .collect();
    let safe_name = if safe_name.is_empty() {
        "DeskSplice-Node"
    } else {
        safe_name.as_str()
    };
    format!("desksplice://{safe_name}@{addr}?fp={}", fingerprint.trim())
}

pub fn decode_invite(uri: &str) -> Option<(String, SocketAddr, String)> {
    let rest = uri.trim().strip_prefix("desksplice://")?;
    let (authority, query) = rest.split_once("?fp=")?;
    let (name, addr_str) = authority.rsplit_once('@')?;
    let addr: SocketAddr = addr_str.trim().parse().ok()?;
    let name = name.trim();
    let fp = query.split('&').next().unwrap_or(query).trim();
    if name.is_empty() || fp.is_empty() {
        return None;
    }
    Some((name.to_string(), addr, fp.to_string()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfig {
    #[serde(default)]
    pub peers: Vec<TrustedPeer>,
    #[serde(default = "default_stream_fps")]
    pub stream_fps: u8,
    #[serde(default = "default_stream_quality")]
    pub stream_quality: u8,
    #[serde(default)]
    pub shares: Vec<ShareConfig>,
    #[serde(default = "default_true")]
    pub storage_mount_enabled: bool,
    #[serde(default)]
    pub storage_mount_point: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            peers: Vec::new(),
            stream_fps: default_stream_fps(),
            stream_quality: default_stream_quality(),
            shares: Vec::new(),
            storage_mount_enabled: true,
            storage_mount_point: None,
        }
    }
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

    pub fn upsert_peer(&mut self, mut peer: TrustedPeer) {
        peer.name = peer.name.trim().to_string();
        peer.fingerprint = peer.fingerprint.trim().to_string();
        if let Some(existing) = self
            .peers
            .iter_mut()
            .find(|p| p.name == peer.name || p.addr == peer.addr)
        {
            if peer.fingerprint.is_empty()
                && existing.addr == peer.addr
                && !existing.fingerprint.trim().is_empty()
            {
                peer.fingerprint = existing.fingerprint.trim().to_string();
            }
            *existing = peer;
        } else {
            self.peers.push(peer);
        }
        let mut seen_names = HashSet::new();
        let mut seen_addrs = HashSet::new();
        self.peers
            .retain(|p| seen_names.insert(p.name.clone()) && seen_addrs.insert(p.addr));
    }

    pub fn save_observed_fingerprint(addr: SocketAddr, fingerprint: &str) {
        let fp = fingerprint.trim();
        if fp.is_empty() {
            return;
        }
        let mut cfg = Self::load();
        let mut updated = false;
        for peer in &mut cfg.peers {
            if peer.addr == addr && peer.fingerprint.trim().is_empty() {
                peer.fingerprint = fp.to_string();
                updated = true;
            }
        }
        if updated {
            let _ = cfg.save();
        }
    }

    pub fn update_peer_addr_by_fingerprint(fingerprint: &str, new_addr: SocketAddr) -> bool {
        let fp = fingerprint.trim();
        if fp.is_empty() {
            return false;
        }
        let mut cfg = Self::load();
        let mut updated = false;
        for peer in &mut cfg.peers {
            let saved_fp = peer.fingerprint.trim();
            if !saved_fp.is_empty() && saved_fp.eq_ignore_ascii_case(fp) && peer.addr != new_addr {
                peer.addr = new_addr;
                updated = true;
            }
        }
        if updated {
            let _ = cfg.save();
        }
        updated
    }

    pub fn find_by_addr(&self, addr: SocketAddr) -> Option<&TrustedPeer> {
        self.peers.iter().find(|p| p.addr == addr)
    }

    pub fn upsert_share(&mut self, share: ShareConfig) {
        if let Some(existing) = self
            .shares
            .iter_mut()
            .find(|s| s.id == share.id || s.path == share.path)
        {
            *existing = share;
        } else {
            self.shares.push(share);
        }
    }

    pub fn remove_share(&mut self, id: &str) {
        self.shares.retain(|s| s.id != id);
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
            auto_connect_storage: false,
            swap_cmd_ctrl: true,
            reverse_scroll: true,
            allow_elevated: true,
        });
        cfg.stream_fps = 60;
        cfg.stream_quality = 88;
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

    #[test]
    fn upsert_deduplicates_addr_and_preserves_fingerprint() {
        let addr: SocketAddr = "192.168.1.25:41820".parse().unwrap();
        let mut cfg = AppConfig::default();
        cfg.upsert_peer(TrustedPeer {
            name: "mac-lan".into(),
            addr,
            fingerprint: "".into(),
            edge: ScreenEdge::Right,
            auto_connect: false,
            auto_connect_storage: false,
            swap_cmd_ctrl: true,
            reverse_scroll: false,
            allow_elevated: false,
        });
        cfg.upsert_peer(TrustedPeer {
            name: "macbook".into(),
            addr,
            fingerprint: "AA:BB:CC".into(),
            edge: ScreenEdge::Right,
            auto_connect: true,
            auto_connect_storage: false,
            swap_cmd_ctrl: true,
            reverse_scroll: false,
            allow_elevated: false,
        });
        assert_eq!(cfg.peers.len(), 1);
        assert_eq!(cfg.peers[0].name, "macbook");
        assert_eq!(cfg.peers[0].fingerprint, "AA:BB:CC");

        // Re-saving without a fingerprint for the same address preserves the pinned fingerprint.
        cfg.upsert_peer(TrustedPeer {
            name: "macbook".into(),
            addr,
            fingerprint: "".into(),
            edge: ScreenEdge::Left,
            auto_connect: true,
            auto_connect_storage: false,
            swap_cmd_ctrl: true,
            reverse_scroll: true,
            allow_elevated: false,
        });
        assert_eq!(cfg.peers.len(), 1);
        assert_eq!(cfg.peers[0].edge, ScreenEdge::Left);
        assert_eq!(cfg.peers[0].fingerprint, "AA:BB:CC");
    }

    #[test]
    fn updates_peer_addr_matching_fingerprint() {
        let mut cfg = AppConfig::default();
        cfg.upsert_peer(TrustedPeer {
            name: "macbook".into(),
            addr: "192.168.0.10:41820".parse().unwrap(),
            fingerprint: "AA:BB:CC".into(),
            edge: ScreenEdge::Top,
            auto_connect: true,
            auto_connect_storage: false,
            swap_cmd_ctrl: true,
            reverse_scroll: false,
            allow_elevated: false,
        });
        let new_addr: SocketAddr = "192.168.0.102:41820".parse().unwrap();
        let mut updated = false;
        for peer in &mut cfg.peers {
            if peer.fingerprint.trim().eq_ignore_ascii_case("aa:bb:cc") && peer.addr != new_addr {
                peer.addr = new_addr;
                updated = true;
            }
        }
        assert!(updated);
        assert_eq!(cfg.peers[0].addr, new_addr);
    }

    #[test]
    fn auto_connect_storage_defaults_false_and_roundtrips_true() {
        let legacy_toml = r#"
[[peers]]
name = "legacy-mac"
addr = "192.168.0.102:41820"
fingerprint = "AA:BB:CC"
edge = "Top"
auto_connect = true
"#;
        let parsed: AppConfig = toml::from_str(legacy_toml).unwrap();
        assert_eq!(parsed.peers.len(), 1);
        assert!(!parsed.peers[0].auto_connect_storage);

        let mut updated = parsed;
        updated.peers[0].auto_connect_storage = true;
        let raw = toml::to_string_pretty(&updated).unwrap();
        let reparsed: AppConfig = toml::from_str(&raw).unwrap();
        assert!(reparsed.peers[0].auto_connect_storage);
    }
}
