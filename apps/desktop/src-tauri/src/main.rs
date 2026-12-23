#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use onedesktop_platform::primary_display;
use onedesktop_protocol::{OsKind, ScreenEdge};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;

#[derive(Serialize)]
struct LocalInfo {
    name: String,
    os: String,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrustedPeer {
    name: String,
    addr: SocketAddr,
    fingerprint: String,
    edge: ScreenEdge,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AppConfig {
    peers: Vec<TrustedPeer>,
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("onedesktop").join("config.toml")
}

fn load_config() -> AppConfig {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

#[tauri::command]
fn get_local_info() -> LocalInfo {
    let name = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "onedesktop-node".into());
    let display = primary_display();
    LocalInfo {
        name,
        os: format!("{:?}", OsKind::current()),
        width: display.width,
        height: display.height,
    }
}

#[tauri::command]
fn list_trusted_peers() -> Vec<TrustedPeer> {
    load_config().peers
}

#[tauri::command]
fn save_trusted_peer(peer: TrustedPeer) -> Result<(), String> {
    let mut cfg = load_config();
    if let Some(existing) = cfg.peers.iter_mut().find(|p| p.name == peer.name) {
        *existing = peer;
    } else {
        cfg.peers.push(peer);
    }
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let raw = toml::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    std::fs::write(path, raw).map_err(|e| e.to_string())
}

#[tauri::command]
fn launch_daemon(args: Vec<String>) -> Result<(), String> {
    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("onedesktopd")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("onedesktopd"));

    Command::new(bin)
        .args(args)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not launch onedesktopd: {e}"))
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            get_local_info,
            list_trusted_peers,
            save_trusted_peer,
            launch_daemon
        ])
        .run(tauri::generate_context!())
        .expect("error while running OneDesktop");
}
