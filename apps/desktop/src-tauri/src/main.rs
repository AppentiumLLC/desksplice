#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use onedesktop_daemon::config::{AppConfig, TrustedPeer};
use onedesktop_daemon::session::run_peer_session;
use onedesktop_net::{DeviceIdentity, LanDiscovery, QuicClient, QuicServer};
use onedesktop_platform::primary_display;
use onedesktop_protocol::{ControlMessage, DeviceId, OsKind, PeerInfo, ScreenEdge, WindowInfo};
use serde::Serialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Manager, State};

const DEFAULT_PORT: u16 = 41820;

#[derive(Clone, Serialize)]
struct LocalStatus {
    device_id: String,
    name: String,
    os: String,
    width: u32,
    height: u32,
    port: u16,
    fingerprint: String,
    host_running: bool,
    active_peer: Option<String>,
}

#[derive(Clone, Serialize)]
struct LanPeerDto {
    name: String,
    device_id: String,
    addr: String,
}

struct AppState {
    device_id: DeviceId,
    name: String,
    port: u16,
    fingerprint: String,
    host_running: Arc<Mutex<bool>>,
    lan_peers: Arc<Mutex<HashMap<String, LanPeerDto>>>,
    active_peer: Arc<Mutex<Option<String>>>,
    active_task: Arc<Mutex<Option<tauri::async_runtime::JoinHandle<()>>>>,
    _discovery: Option<LanDiscovery>,
}

fn default_device_name() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "OneDesktop-Node".into())
}

fn local_peer_info(state: &AppState) -> PeerInfo {
    PeerInfo {
        id: state.device_id,
        name: state.name.clone(),
        os: OsKind::current(),
        displays: vec![primary_display()],
    }
}

fn resolve_fingerprint(addr: SocketAddr, explicit: Option<String>) -> Option<String> {
    explicit
        .filter(|s| !s.trim().is_empty())
        .or_else(|| AppConfig::load().find_by_addr(addr).map(|p| p.fingerprint.clone()))
        .filter(|s| !s.trim().is_empty())
}

fn locate_viewer_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("onedesktopd");
        if sibling.exists() {
            return sibling;
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = manifest_dir.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
        for profile in ["release", "debug"] {
            let candidate = root.join("target").join(profile).join("onedesktopd");
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from("onedesktopd")
}

#[tauri::command]
fn get_status(state: State<'_, AppState>) -> LocalStatus {
    let display = primary_display();
    LocalStatus {
        device_id: state.device_id.to_string(),
        name: state.name.clone(),
        os: format!("{:?}", OsKind::current()),
        width: display.width,
        height: display.height,
        port: state.port,
        fingerprint: state.fingerprint.clone(),
        host_running: *state.host_running.lock().unwrap(),
        active_peer: state.active_peer.lock().unwrap().clone(),
    }
}

#[tauri::command]
fn list_lan_peers(state: State<'_, AppState>) -> Vec<LanPeerDto> {
    state.lan_peers.lock().unwrap().values().cloned().collect()
}

#[tauri::command]
fn list_trusted_peers() -> Vec<TrustedPeer> {
    AppConfig::load().peers
}

#[tauri::command]
fn save_trusted_peer(peer: TrustedPeer) -> Result<(), String> {
    let mut cfg = AppConfig::load();
    cfg.upsert_peer(peer);
    cfg.save().map_err(|e| e.to_string())
}

#[tauri::command]
fn remove_trusted_peer(name: String) -> Result<(), String> {
    let mut cfg = AppConfig::load();
    cfg.peers.retain(|p| p.name != name);
    cfg.save().map_err(|e| e.to_string())
}

#[tauri::command]
async fn connect_peer(
    state: State<'_, AppState>,
    addr: String,
    edge: ScreenEdge,
    fingerprint: Option<String>,
) -> Result<(), String> {
    let socket: SocketAddr = addr.parse().map_err(|e| format!("invalid address: {e}"))?;
    let fp = resolve_fingerprint(socket, fingerprint);
    let session = QuicClient::connect(socket, fp)
        .await
        .map_err(|e| format!("connection failed: {e}"))?;

    if let Some(prev) = state.active_task.lock().unwrap().take() {
        prev.abort();
    }

    let local_info = local_peer_info(&state);
    let active_peer = state.active_peer.clone();
    *active_peer.lock().unwrap() = Some(addr.clone());

    let handle = tauri::async_runtime::spawn(async move {
        let _ = run_peer_session(session, local_info, edge).await;
        *active_peer.lock().unwrap() = None;
    });
    *state.active_task.lock().unwrap() = Some(handle);
    Ok(())
}

#[tauri::command]
fn disconnect_peer(state: State<'_, AppState>) {
    if let Some(task) = state.active_task.lock().unwrap().take() {
        task.abort();
    }
    *state.active_peer.lock().unwrap() = None;
}

#[tauri::command]
async fn list_remote_windows(
    state: State<'_, AppState>,
    addr: String,
    fingerprint: Option<String>,
) -> Result<Vec<WindowInfo>, String> {
    let socket: SocketAddr = addr.parse().map_err(|e| format!("invalid address: {e}"))?;
    let fp = resolve_fingerprint(socket, fingerprint);
    let mut session = QuicClient::connect(socket, fp)
        .await
        .map_err(|e| format!("connection failed: {e}"))?;

    session
        .send_control(&ControlMessage::Hello(local_peer_info(&state)))
        .await
        .map_err(|e| e.to_string())?;
    session
        .send_control(&ControlMessage::ListWindows)
        .await
        .map_err(|e| e.to_string())?;

    loop {
        match session.recv_control().await.map_err(|e| e.to_string())? {
            ControlMessage::WindowList(windows) => return Ok(windows),
            ControlMessage::Hello(_) => continue,
            _ => continue,
        }
    }
}

#[tauri::command]
async fn send_file_to_peer(
    state: State<'_, AppState>,
    addr: String,
    path: String,
    fingerprint: Option<String>,
) -> Result<String, String> {
    let socket: SocketAddr = addr.parse().map_err(|e| format!("invalid address: {e}"))?;
    let fp = resolve_fingerprint(socket, fingerprint);
    let session = QuicClient::connect(socket, fp)
        .await
        .map_err(|e| format!("connection failed: {e}"))?;

    let (mut control, input) = session.split();
    control
        .send(&ControlMessage::Hello(local_peer_info(&state)))
        .await
        .map_err(|e| e.to_string())?;
    let meta = input
        .send_file(&PathBuf::from(path))
        .await
        .map_err(|e| format!("file send failed: {e}"))?;
    control
        .send(&ControlMessage::Ping(1))
        .await
        .map_err(|e| e.to_string())?;
    let _ = control.recv().await;
    Ok(format!("Sent {} ({} bytes)", meta.name, meta.size))
}

#[tauri::command]
fn open_remote_viewer(
    addr: String,
    window_id: Option<u32>,
    borderless: bool,
    fingerprint: Option<String>,
) -> Result<(), String> {
    let bin = locate_viewer_binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("view").arg(&addr);
    if let Some(id) = window_id {
        cmd.arg("--window").arg(id.to_string());
    }
    if borderless {
        cmd.arg("--borderless");
    }
    if let Some(fp) = fingerprint.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--fingerprint").arg(fp);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch viewer ({}): {e}", bin.display()))
}

fn main() {
    let device_id = DeviceId::random();
    let name = default_device_name();
    let identity = DeviceIdentity::generate(&name).expect("failed to generate device identity");
    let fingerprint = identity.fingerprint.clone();
    let host_running = Arc::new(Mutex::new(false));
    let lan_peers: Arc<Mutex<HashMap<String, LanPeerDto>>> = Arc::new(Mutex::new(HashMap::new()));

    let discovery = LanDiscovery::new().ok();
    if let Some(disc) = &discovery {
        let _ = disc.advertise(&device_id.to_string(), &name, DEFAULT_PORT);
        if let Ok(mut rx) = disc.browse() {
            let peers_map = lan_peers.clone();
            let self_id = device_id.to_string();
            tauri::async_runtime::spawn(async move {
                while let Some(peer) = rx.recv().await {
                    if peer.device_id == self_id || peer.addresses.is_empty() {
                        continue;
                    }
                    let ip = peer
                        .addresses
                        .iter()
                        .find(|a| a.is_ipv4())
                        .unwrap_or(&peer.addresses[0]);
                    let clean_name = peer
                        .name
                        .split('.')
                        .next()
                        .unwrap_or(&peer.name)
                        .to_string();
                    peers_map.lock().unwrap().insert(
                        peer.device_id.clone(),
                        LanPeerDto {
                            name: clean_name,
                            device_id: peer.device_id,
                            addr: format!("{ip}:{}", peer.port),
                        },
                    );
                }
            });
        }
    }

    let host_flag = host_running.clone();
    let host_name = name.clone();
    tauri::async_runtime::spawn(async move {
        let bind_addr: SocketAddr = ([0, 0, 0, 0], DEFAULT_PORT).into();
        let Ok(server) = QuicServer::bind(bind_addr, &identity) else {
            return;
        };
        *host_flag.lock().unwrap() = true;
        while let Ok(session) = server.accept().await {
            let local_info = PeerInfo {
                id: device_id,
                name: host_name.clone(),
                os: OsKind::current(),
                displays: vec![primary_display()],
            };
            tauri::async_runtime::spawn(async move {
                let _ = run_peer_session(session, local_info, ScreenEdge::Left).await;
            });
        }
    });

    let state = AppState {
        device_id,
        name,
        port: DEFAULT_PORT,
        fingerprint,
        host_running,
        lan_peers,
        active_peer: Arc::new(Mutex::new(None)),
        active_task: Arc::new(Mutex::new(None)),
        _discovery: discovery,
    };

    tauri::Builder::default()
        .manage(state)
        .setup(|app| {
            let show = MenuItem::with_id(app, "show", "Open OneDesktop", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            list_lan_peers,
            list_trusted_peers,
            save_trusted_peer,
            remove_trusted_peer,
            connect_peer,
            disconnect_peer,
            list_remote_windows,
            send_file_to_peer,
            open_remote_viewer
        ])
        .run(tauri::generate_context!())
        .expect("error while running OneDesktop");
}
