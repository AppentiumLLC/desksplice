#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use desksplice_daemon::config::{AppConfig, TrustedPeer, decode_invite, encode_invite};
use desksplice_daemon::hub::HubController;
use desksplice_daemon::session::{HostSessionEvent, run_host_session_with_storage_host};
use desksplice_daemon::storage_conn::{StorageController, StoragePeerConnInfo};
use desksplice_net::{
    DeviceIdentity, LanDiscovery, QuicClient, QuicServer, local_lan_ip, select_best_lan_ip,
};
use desksplice_platform::{
    PermissionStatus, check_permissions, is_running_elevated, primary_display,
};
use desksplice_protocol::{
    ControlMessage, DeviceId, MonitorInfo, OsKind, PeerInfo, ScreenEdge, WindowInfo,
};
use desksplice_storage::{
    LocalShareStatus, MountHandle, MountStatus, RemotePeerShares, ShareConfig, StorageHost,
    StorageMesh, validate_share_path,
};
use serde::Serialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Manager, State};

const DEFAULT_PORT: u16 = 41820;
const SINGLE_INSTANCE_ADDR: &str = "127.0.0.1:41829";

#[derive(Clone, Serialize)]
struct IncomingClientDto {
    id: String,
    name: String,
    addr: String,
    os: String,
    streaming: bool,
}

struct IncomingClientEntry {
    dto: IncomingClientDto,
    abort: tauri::async_runtime::JoinHandle<()>,
}

#[derive(Clone, Serialize)]
struct LocalStatus {
    device_id: String,
    name: String,
    os: String,
    width: u32,
    height: u32,
    port: u16,
    fingerprint: String,
    invite_uri: String,
    host_running: bool,
    is_elevated: bool,
    stream_fps: u8,
    stream_quality: u8,
    permissions: PermissionStatus,
    connected_edges: HashMap<ScreenEdge, String>,
    peer_latencies: HashMap<ScreenEdge, u64>,
    incoming_clients: Vec<IncomingClientDto>,
}

#[derive(Clone, Serialize)]
struct LanPeerDto {
    name: String,
    device_id: String,
    addr: String,
    fingerprint: String,
}

#[derive(Clone, Serialize)]
struct StorageStatusDto {
    mount: MountStatus,
    local_shares: Vec<LocalShareStatus>,
    remote_peers: Vec<RemotePeerShares>,
    storage_connections: HashMap<String, StoragePeerConnInfo>,
    active_storage_peers: usize,
}

struct AppState {
    device_id: DeviceId,
    name: String,
    port: u16,
    fingerprint: String,
    host_running: Arc<Mutex<bool>>,
    lan_peers: Arc<Mutex<HashMap<String, LanPeerDto>>>,
    incoming_clients: Arc<Mutex<HashMap<String, IncomingClientEntry>>>,
    hub: HubController,
    storage_ctrl: StorageController,
    storage_host: StorageHost,
    storage_mesh: StorageMesh,
    mount_handle: Arc<Mutex<Option<MountHandle>>>,
    _discovery: Option<LanDiscovery>,
}

fn default_device_name() -> String {
    let raw = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            #[cfg(target_os = "macos")]
            let out = Command::new("scutil")
                .args(["--get", "LocalHostName"])
                .output()
                .ok();
            #[cfg(not(target_os = "macos"))]
            let out = Command::new("hostname").output().ok();
            out.filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().trim_end_matches(".local").to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "DeskSplice-Node".into());
    raw.trim().to_string()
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
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            AppConfig::load()
                .find_by_addr(addr)
                .map(|p| p.fingerprint.trim().to_string())
        })
        .filter(|s| !s.is_empty())
}

fn find_sidecar_in(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let os_ok = if cfg!(target_os = "windows") {
            name.ends_with(".exe")
        } else {
            !name.ends_with(".exe")
        };
        if path.is_file() && name.starts_with("deskspliced") && os_ok {
            return Some(path);
        }
    }
    None
}

fn locate_viewer_binary() -> PathBuf {
    const BIN_NAME: &str = if cfg!(target_os = "windows") {
        "deskspliced.exe"
    } else {
        "deskspliced"
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(BIN_NAME);
        if sibling.exists() {
            return sibling;
        }
        if let Some(found) = find_sidecar_in(&dir.join("binaries")) {
            return found;
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(found) = find_sidecar_in(&manifest_dir.join("binaries")) {
        return found;
    }
    if let Some(root) = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
    {
        for profile in ["release", "debug"] {
            let candidate = root.join("target").join(profile).join(BIN_NAME);
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from(BIN_NAME)
}

fn cached_local_lan_ip() -> Option<std::net::IpAddr> {
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(Instant, Option<std::net::IpAddr>)>> = Mutex::new(None);
    let mut guard = CACHE.lock().unwrap();
    if let Some((fetched_at, ip)) = *guard
        && fetched_at.elapsed() < Duration::from_secs(15)
    {
        return ip;
    }
    let ip = local_lan_ip();
    *guard = Some((Instant::now(), ip));
    ip
}

#[tauri::command]
fn get_status(state: State<'_, AppState>) -> LocalStatus {
    let display = primary_display();
    let cfg = AppConfig::load();
    let ip = cached_local_lan_ip()
        .map(|a| a.to_string())
        .unwrap_or_else(|| "127.0.0.1".into());
    let invite_uri = ip
        .parse()
        .map(|addr| encode_invite(&state.name, SocketAddr::new(addr, state.port), &state.fingerprint))
        .unwrap_or_default();
    let incoming_clients = state
        .incoming_clients
        .lock()
        .unwrap()
        .values()
        .map(|entry| entry.dto.clone())
        .collect();
    LocalStatus {
        device_id: state.device_id.to_string(),
        name: state.name.clone(),
        os: format!("{:?}", OsKind::current()),
        width: display.width,
        height: display.height,
        port: state.port,
        fingerprint: state.fingerprint.clone(),
        invite_uri,
        host_running: *state.host_running.lock().unwrap(),
        is_elevated: is_running_elevated(),
        stream_fps: cfg.stream_fps,
        stream_quality: cfg.stream_quality,
        permissions: check_permissions(),
        connected_edges: state.hub.connected_peers(),
        peer_latencies: state.hub.peer_latencies(),
        incoming_clients,
    }
}

#[tauri::command]
fn relaunch_as_admin(app: tauri::AppHandle) -> Result<(), String> {
    desksplice_platform::relaunch_as_admin().map_err(|e| e.to_string())?;
    app.exit(0);
    Ok(())
}

#[tauri::command]
fn set_peer_elevated(state: State<'_, AppState>, edge: ScreenEdge, allow: bool) {
    state.hub.set_allow_elevated(edge, allow);
}

#[tauri::command]
fn save_stream_settings(fps: u8, quality: u8) -> Result<(), String> {
    let mut cfg = AppConfig::load();
    cfg.stream_fps = fps.clamp(15, 60);
    cfg.stream_quality = quality.clamp(30, 95);
    cfg.save().map_err(|e| e.to_string())
}

#[tauri::command]
fn disconnect_incoming(state: State<'_, AppState>, id: String) {
    if let Some(entry) = state.incoming_clients.lock().unwrap().remove(&id) {
        entry.abort.abort();
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[tauri::command]
fn get_peer_thumbnails(state: State<'_, AppState>) -> HashMap<ScreenEdge, String> {
    state
        .hub
        .peer_thumbnails()
        .into_iter()
        .map(|(edge, jpeg)| (edge, format!("data:image/jpeg;base64,{}", encode_base64(&jpeg))))
        .collect()
}

#[tauri::command]
async fn add_from_invite(
    state: State<'_, AppState>,
    uri: String,
    edge: ScreenEdge,
) -> Result<TrustedPeer, String> {
    let (name, addr, fingerprint) = decode_invite(&uri)
        .ok_or_else(|| "invalid invite link (expected desksplice://name@ip:port?fp=...)".to_string())?;
    let peer = TrustedPeer {
        name,
        addr,
        fingerprint: fingerprint.clone(),
        edge,
        auto_connect: true,
        auto_connect_storage: false,
        swap_cmd_ctrl: true,
        reverse_scroll: false,
        allow_elevated: false,
    };
    let mut cfg = AppConfig::load();
    cfg.upsert_peer(peer.clone());
    cfg.save().map_err(|e| e.to_string())?;

    // Connect immediately so pairing takes effect without waiting for the auto-connect tick.
    if let Ok(session) = QuicClient::connect(addr, Some(fingerprint)).await {
        if let Some(observed_fp) = session.peer_fingerprint() {
            AppConfig::save_observed_fingerprint(addr, observed_fp);
        }
        state.hub.attach(
            edge,
            addr.to_string(),
            session,
            peer.swap_cmd_ctrl,
            peer.reverse_scroll,
            peer.allow_elevated,
        );
    }
    Ok(peer)
}

#[tauri::command]
fn open_permission_settings(kind: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let url = match kind.as_str() {
            "accessibility" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            "screen_recording" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            _ => "x-apple.systempreferences:com.apple.preference.security",
        };
        Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = kind;
        Ok(())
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
fn save_trusted_peer(state: State<'_, AppState>, mut peer: TrustedPeer) -> Result<(), String> {
    peer.fingerprint = peer.fingerprint.trim().to_string();
    if peer.fingerprint.is_empty() {
        let addr_str = peer.addr.to_string();
        if let Some(lan_fp) = state
            .lan_peers
            .lock()
            .unwrap()
            .values()
            .find(|p| p.addr == addr_str && !p.fingerprint.trim().is_empty())
            .map(|p| p.fingerprint.trim().to_string())
        {
            peer.fingerprint = lan_fp;
        }
    }
    let edge = peer.edge;
    let swap = peer.swap_cmd_ctrl;
    let reverse_scroll = peer.reverse_scroll;
    let mut cfg = AppConfig::load();
    cfg.upsert_peer(peer);
    cfg.save().map_err(|e| e.to_string())?;
    state.hub.update_peer_options(edge, swap, reverse_scroll);
    Ok(())
}

#[tauri::command]
fn remove_trusted_peer(state: State<'_, AppState>, name: String) -> Result<(), String> {
    state.storage_ctrl.disconnect(&name);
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
    swap_cmd_ctrl: Option<bool>,
    reverse_scroll: Option<bool>,
    allow_elevated: Option<bool>,
) -> Result<(), String> {
    let socket: SocketAddr = addr.parse().map_err(|e| format!("invalid address: {e}"))?;
    let fp = resolve_fingerprint(socket, fingerprint);
    let saved = AppConfig::load().find_by_addr(socket).cloned();
    let swap = swap_cmd_ctrl.unwrap_or_else(|| saved.as_ref().map(|p| p.swap_cmd_ctrl).unwrap_or(true));
    let rev_scroll = reverse_scroll.unwrap_or_else(|| saved.as_ref().map(|p| p.reverse_scroll).unwrap_or(false));
    let elevated = allow_elevated.unwrap_or_else(|| saved.as_ref().map(|p| p.allow_elevated).unwrap_or(false));
    let session = QuicClient::connect(socket, fp)
        .await
        .map_err(|e| format!("connection failed: {e}"))?;
    if let Some(observed_fp) = session.peer_fingerprint() {
        AppConfig::save_observed_fingerprint(socket, observed_fp);
    }

    state.hub.attach(edge, addr, session, swap, rev_scroll, elevated);
    Ok(())
}

#[tauri::command]
fn disconnect_edge(state: State<'_, AppState>, edge: ScreenEdge) {
    state.hub.detach(edge);
}

#[tauri::command]
async fn list_remote_monitors(
    state: State<'_, AppState>,
    addr: String,
    fingerprint: Option<String>,
) -> Result<Vec<MonitorInfo>, String> {
    let socket: SocketAddr = addr.parse().map_err(|e| format!("invalid address: {e}"))?;
    let fp = resolve_fingerprint(socket, fingerprint);
    let mut session = QuicClient::connect(socket, fp)
        .await
        .map_err(|e| format!("connection failed: {e}"))?;
    if let Some(observed_fp) = session.peer_fingerprint() {
        AppConfig::save_observed_fingerprint(socket, observed_fp);
    }

    session
        .send_control(&ControlMessage::Hello(local_peer_info(&state)))
        .await
        .map_err(|e| e.to_string())?;
    session
        .send_control(&ControlMessage::ListMonitors)
        .await
        .map_err(|e| e.to_string())?;

    loop {
        match session.recv_control().await.map_err(|e| e.to_string())? {
            ControlMessage::MonitorList(monitors) => {
                session.close("done");
                return Ok(monitors);
            }
            _ => continue,
        }
    }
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
    if let Some(observed_fp) = session.peer_fingerprint() {
        AppConfig::save_observed_fingerprint(socket, observed_fp);
    }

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
            ControlMessage::WindowList(windows) => {
                session.close("done");
                return Ok(windows);
            }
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
    if let Some(observed_fp) = session.peer_fingerprint() {
        AppConfig::save_observed_fingerprint(socket, observed_fp);
    }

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
    input.close("done");
    Ok(format!("Sent {} ({} bytes)", meta.name, meta.size))
}

#[tauri::command]
async fn pick_and_send_file(
    state: State<'_, AppState>,
    addr: String,
    fingerprint: Option<String>,
) -> Result<Option<String>, String> {
    let picked = tauri::async_runtime::spawn_blocking(|| rfd::FileDialog::new().pick_file())
        .await
        .map_err(|e| e.to_string())?;
    let Some(path) = picked else {
        return Ok(None);
    };
    let msg = send_file_to_peer(state, addr, path.to_string_lossy().to_string(), fingerprint).await?;
    Ok(Some(msg))
}

#[tauri::command]
fn open_downloads_folder() -> Result<(), String> {
    let dir = AppConfig::downloads_dir();
    let _ = std::fs::create_dir_all(&dir);
    open_path_in_os(&dir)
}

fn open_path_in_os(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("explorer");
        c.arg(path);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(path);
        c
    };
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_storage_status(state: State<'_, AppState>) -> StorageStatusDto {
    build_storage_status(&state)
}

fn build_storage_status(state: &AppState) -> StorageStatusDto {
    let mount = state
        .mount_handle
        .lock()
        .unwrap()
        .as_ref()
        .map(|h| h.status())
        .unwrap_or_else(|| MountStatus {
            mounted: false,
            mount_point: String::new(),
            protocol: if cfg!(target_os = "windows") {
                "WebDAV".into()
            } else {
                "NFSv3".into()
            },
            local_url: String::new(),
            error: None,
        });
    let local_shares = state.storage_host.shares_status();
    let remote_peers = state.storage_mesh.list_remote_peers();
    let storage_connections = state.storage_ctrl.connection_statuses();
    let active_storage_peers = state.storage_host.active_peer_count();
    StorageStatusDto {
        mount,
        local_shares,
        remote_peers,
        storage_connections,
        active_storage_peers,
    }
}

#[tauri::command]
async fn connect_storage_peer(
    state: State<'_, AppState>,
    name: String,
    addr: String,
    fingerprint: Option<String>,
) -> Result<(), String> {
    let socket: SocketAddr = addr.parse().map_err(|e| format!("invalid address: {e}"))?;
    let fp = resolve_fingerprint(socket, fingerprint);
    let session = QuicClient::connect(socket, fp)
        .await
        .map_err(|e| format!("storage connection failed: {e}"))?;
    if let Some(observed_fp) = session.peer_fingerprint() {
        AppConfig::save_observed_fingerprint(socket, observed_fp);
    }
    state.storage_ctrl.attach(name, addr, session);
    Ok(())
}

#[tauri::command]
fn disconnect_storage_peer(state: State<'_, AppState>, name: String) {
    state.storage_ctrl.disconnect(&name);
}

#[tauri::command]
fn set_storage_auto_connect(
    state: State<'_, AppState>,
    name: String,
    enabled: bool,
) -> Result<(), String> {
    let mut cfg = AppConfig::load();
    for peer in &mut cfg.peers {
        if peer.name.eq_ignore_ascii_case(&name) {
            peer.auto_connect_storage = enabled;
        }
    }
    cfg.save().map_err(|e| e.to_string())?;
    if enabled {
        state.storage_ctrl.wake_reconnect();
    }
    Ok(())
}

#[tauri::command]
async fn refresh_remote_shares(state: State<'_, AppState>) -> Result<StorageStatusDto, String> {
    let _ = state.storage_mesh.refresh_all_peers().await;
    Ok(build_storage_status(&state))
}

#[tauri::command]
async fn pick_and_add_share(
    state: State<'_, AppState>,
    read_only: Option<bool>,
) -> Result<Option<ShareConfig>, String> {
    let picked = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose an SSD or folder to share across DeskSplice")
            .pick_folder()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(path) = picked else {
        return Ok(None);
    };
    validate_share_path(&path)?;
    let display_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            path.to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .replace(':', "")
        });
    let id = ShareConfig::sanitize_id(&display_name);
    let share = ShareConfig {
        id,
        name: display_name,
        path,
        read_only: read_only.unwrap_or(false),
    };
    let mut cfg = AppConfig::load();
    cfg.upsert_share(share.clone());
    cfg.save().map_err(|e| e.to_string())?;
    state.storage_host.set_shares(cfg.shares);
    Ok(Some(share))
}

#[tauri::command]
fn remove_share(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let mut cfg = AppConfig::load();
    cfg.remove_share(&id);
    cfg.save().map_err(|e| e.to_string())?;
    state.storage_host.set_shares(cfg.shares);
    Ok(())
}

#[tauri::command]
fn toggle_share_readonly(
    state: State<'_, AppState>,
    id: String,
    read_only: bool,
) -> Result<(), String> {
    let mut cfg = AppConfig::load();
    for s in &mut cfg.shares {
        if s.id == id {
            s.read_only = read_only;
        }
    }
    cfg.save().map_err(|e| e.to_string())?;
    state.storage_host.set_shares(cfg.shares);
    Ok(())
}

#[tauri::command]
async fn remount_storage(
    state: State<'_, AppState>,
    mount_point: Option<String>,
) -> Result<MountStatus, String> {
    {
        let mut guard = state.mount_handle.lock().unwrap();
        if let Some(mut old) = guard.take() {
            old.unmount();
        }
    }
    let mut cfg = AppConfig::load();
    cfg.storage_mount_enabled = true;
    if let Some(mp) = &mount_point {
        let trimmed = mp.trim();
        cfg.storage_mount_point = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
    }
    let _ = cfg.save();

    let handle = MountHandle::mount_native(
        state.storage_mesh.clone(),
        cfg.storage_mount_point.clone(),
    )
    .await;
    let status = handle.status();
    *state.mount_handle.lock().unwrap() = Some(handle);
    Ok(status)
}

#[tauri::command]
fn unmount_storage(state: State<'_, AppState>) -> Result<(), String> {
    if let Some(mut old) = state.mount_handle.lock().unwrap().take() {
        old.unmount();
    }
    let mut cfg = AppConfig::load();
    cfg.storage_mount_enabled = false;
    cfg.save().map_err(|e| e.to_string())
}

#[tauri::command]
async fn open_mounted_storage(
    state: State<'_, AppState>,
    subpath: Option<String>,
) -> Result<(), String> {
    // If opening a specific remote share ("<peer>/<share>"), verify live access first
    // so Finder/Explorer never hangs on a broken or inaccessible share.
    if let Some(sub) = &subpath {
        let parts: Vec<&str> = sub.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
        if parts.len() >= 2 {
            state
                .storage_mesh
                .verify_share_access(parts[0], parts[1])
                .await
                .map_err(|e| format!("Cannot access '{}' on {}: {e}", parts[1], parts[0]))?;
        }
    }

    let existing_mp = state
        .mount_handle
        .lock()
        .unwrap()
        .as_ref()
        .filter(|h| h.status().mounted)
        .map(|h| h.status().mount_point)
        .filter(|s| !s.is_empty());

    let mp = match existing_mp {
        Some(mp) => mp,
        None => {
            let status = remount_storage(state, None).await?;
            if !status.mounted || status.mount_point.is_empty() {
                return Err(status
                    .error
                    .unwrap_or_else(|| "Could not mount DeskSplice drive".to_string()));
            }
            status.mount_point
        }
    };

    let mut target = PathBuf::from(mp);
    if let Some(sub) = subpath {
        for seg in sub.split(['/', '\\']).filter(|s| !s.is_empty()) {
            target.push(seg);
        }
    }
    open_path_in_os(&target)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn open_remote_viewer(
    addr: String,
    window_id: Option<u32>,
    monitor_index: Option<u32>,
    borderless: bool,
    fullscreen: bool,
    fps: u8,
    quality: u8,
    fingerprint: Option<String>,
    reverse_scroll: Option<bool>,
) -> Result<(), String> {
    let bin = locate_viewer_binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("view")
        .arg(&addr)
        .arg("--fps")
        .arg(fps.clamp(15, 60).to_string())
        .arg("--quality")
        .arg(quality.clamp(30, 95).to_string());
    if let Some(id) = window_id {
        cmd.arg("--window").arg(id.to_string());
    } else if let Some(idx) = monitor_index {
        cmd.arg("--monitor").arg(idx.to_string());
    }
    if borderless {
        cmd.arg("--borderless");
    }
    if fullscreen {
        cmd.arg("--fullscreen");
    }
    if reverse_scroll.unwrap_or(false) {
        cmd.arg("--reverse-scroll");
    }
    if let Some(fp) = fingerprint.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--fingerprint").arg(fp);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch viewer ({}): {e}", bin.display()))
}

fn main() {
    // Enforce single instance so duplicate DeskSplice processes never create duplicate Z:/Y: drives.
    let single_instance_listener = match std::net::TcpListener::bind(SINGLE_INSTANCE_ADDR) {
        Ok(listener) => listener,
        Err(_) => {
            if let Ok(mut stream) = std::net::TcpStream::connect(SINGLE_INSTANCE_ADDR) {
                use std::io::Write;
                let _ = stream.write_all(b"SHOW");
            }
            return;
        }
    };

    let device_id = DeviceId::random();
    let name = default_device_name();
    let identity = DeviceIdentity::load_or_generate(&AppConfig::dir(), &name)
        .expect("failed to load or generate device identity");
    let fingerprint = identity.fingerprint.clone();
    let host_running = Arc::new(Mutex::new(false));
    let lan_peers: Arc<Mutex<HashMap<String, LanPeerDto>>> = Arc::new(Mutex::new(HashMap::new()));
    let incoming_clients: Arc<Mutex<HashMap<String, IncomingClientEntry>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let initial_cfg = AppConfig::load();
    let storage_host =
        tauri::async_runtime::block_on(async { StorageHost::new(initial_cfg.shares.clone()) });
    let storage_mesh = StorageMesh::new();
    let mount_handle: Arc<Mutex<Option<MountHandle>>> = Arc::new(Mutex::new(None));

    if initial_cfg.storage_mount_enabled {
        let mesh_for_mount = storage_mesh.clone();
        let mount_slot = mount_handle.clone();
        let preferred = initial_cfg.storage_mount_point.clone();
        tauri::async_runtime::spawn(async move {
            let handle = MountHandle::mount_native(mesh_for_mount, preferred).await;
            *mount_slot.lock().unwrap() = Some(handle);
        });
    }

    let initial_info = PeerInfo {
        id: device_id,
        name: name.clone(),
        os: OsKind::current(),
        displays: vec![primary_display()],
    };
    let hub = tauri::async_runtime::block_on(async {
        HubController::start(initial_info.clone())
    });
    let storage_ctrl = tauri::async_runtime::block_on(async {
        StorageController::start(initial_info, storage_mesh.clone())
    });

    let discovery = LanDiscovery::new().ok();
    if let Some(disc) = &discovery {
        let _ = disc.advertise(&device_id.to_string(), &name, DEFAULT_PORT, &fingerprint);
        if let Ok(mut rx) = disc.browse() {
            let peers_map = lan_peers.clone();
            let self_id = device_id.to_string();
            tauri::async_runtime::spawn(async move {
                while let Some(peer) = rx.recv().await {
                    if peer.device_id == self_id || peer.addresses.is_empty() {
                        continue;
                    }
                    let Some(ip) = select_best_lan_ip(&peer.addresses, cached_local_lan_ip()) else {
                        continue;
                    };
                    let socket_addr = SocketAddr::new(ip, peer.port);
                    let clean_name = peer
                        .name
                        .split('.')
                        .next()
                        .unwrap_or(&peer.name)
                        .to_string();
                    if !peer.fingerprint.trim().is_empty() {
                        AppConfig::save_observed_fingerprint(socket_addr, &peer.fingerprint);
                        AppConfig::update_peer_addr_by_fingerprint(&peer.fingerprint, socket_addr);
                    }
                    peers_map.lock().unwrap().insert(
                        peer.device_id.clone(),
                        LanPeerDto {
                            name: clean_name,
                            device_id: peer.device_id,
                            addr: socket_addr.to_string(),
                            fingerprint: peer.fingerprint,
                        },
                    );
                }
            });
        }
    }

    let host_flag = host_running.clone();
    let host_name = name.clone();
    let incoming_map = incoming_clients.clone();
    let next_incoming_id = Arc::new(AtomicU64::new(1));
    let host_storage = storage_host.clone();
    tauri::async_runtime::spawn(async move {
        let bind_addr: SocketAddr = ([0, 0, 0, 0], DEFAULT_PORT).into();
        let Ok(server) = QuicServer::bind(bind_addr, &identity) else {
            return;
        };
        *host_flag.lock().unwrap() = true;
        while let Ok(session) = server.accept().await {
            let remote_addr = session.remote_addr().to_string();
            let id = format!("in-{}", next_incoming_id.fetch_add(1, Ordering::Relaxed));
            let local_info = PeerInfo {
                id: device_id,
                name: host_name.clone(),
                os: OsKind::current(),
                displays: vec![primary_display()],
            };
            let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<HostSessionEvent>();
            let map_for_events = incoming_map.clone();
            let id_for_events = id.clone();
            tauri::async_runtime::spawn(async move {
                while let Some(ev) = ev_rx.recv().await {
                    let mut guard = map_for_events.lock().unwrap();
                    match ev {
                        HostSessionEvent::PeerIdentified {
                            name,
                            os,
                            storage_only,
                        } => {
                            if storage_only {
                                guard.remove(&id_for_events);
                            } else if let Some(entry) = guard.get_mut(&id_for_events) {
                                entry.dto.name = name;
                                entry.dto.os = format!("{os:?}");
                            }
                        }
                        HostSessionEvent::StreamingChanged(active) => {
                            if let Some(entry) = guard.get_mut(&id_for_events) {
                                entry.dto.streaming = active;
                            }
                        }
                    }
                }
            });

            let map_for_cleanup = incoming_map.clone();
            let id_for_cleanup = id.clone();
            let sess_storage_host = host_storage.clone();
            let handle = tauri::async_runtime::spawn(async move {
                let _ = run_host_session_with_storage_host(
                    session,
                    local_info,
                    ev_tx,
                    sess_storage_host,
                )
                .await;
                map_for_cleanup.lock().unwrap().remove(&id_for_cleanup);
            });

            incoming_map.lock().unwrap().insert(
                id.clone(),
                IncomingClientEntry {
                    dto: IncomingClientDto {
                        id,
                        name: remote_addr.clone(),
                        addr: remote_addr,
                        os: "Connecting...".into(),
                        streaming: false,
                    },
                    abort: handle,
                },
            );
        }
    });

    let auto_hub = hub.clone();
    tauri::async_runtime::spawn(async move {
        use std::time::{Duration, Instant};
        let mut backoff_by_addr: HashMap<SocketAddr, (Instant, Duration)> = HashMap::new();
        loop {
            let woke_from_disconnect = tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => false,
                _ = auto_hub.notified_disconnect() => true,
            };
            if woke_from_disconnect {
                backoff_by_addr.clear();
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let connected = auto_hub.connected_peers();
            let now = Instant::now();
            let mut join_set = tokio::task::JoinSet::new();

            for peer in AppConfig::load().peers {
                if !peer.auto_connect {
                    backoff_by_addr.remove(&peer.addr);
                    continue;
                }
                if connected.contains_key(&peer.edge) {
                    backoff_by_addr.remove(&peer.addr);
                    continue;
                }
                if let Some((next_try_at, _)) = backoff_by_addr.get(&peer.addr)
                    && now < *next_try_at
                {
                    continue;
                }
                let fp = if peer.fingerprint.trim().is_empty() {
                    None
                } else {
                    Some(peer.fingerprint.clone())
                };
                join_set.spawn(async move {
                    let res = QuicClient::connect(peer.addr, fp).await;
                    (peer, res)
                });
            }

            while let Some(Ok((peer, res))) = join_set.join_next().await {
                match res {
                    Ok(session) => {
                        if let Some(observed_fp) = session.peer_fingerprint() {
                            AppConfig::save_observed_fingerprint(peer.addr, observed_fp);
                        }
                        backoff_by_addr.remove(&peer.addr);
                        auto_hub.attach(
                            peer.edge,
                            peer.addr.to_string(),
                            session,
                            peer.swap_cmd_ctrl,
                            peer.reverse_scroll,
                            peer.allow_elevated,
                        );
                    }
                    Err(_) => {
                        let next_backoff = backoff_by_addr
                            .get(&peer.addr)
                            .map(|(_, prev)| (*prev * 2).min(Duration::from_secs(8)))
                            .unwrap_or_else(|| Duration::from_millis(300));
                        backoff_by_addr.insert(peer.addr, (Instant::now() + next_backoff, next_backoff));
                    }
                }
            }
        }
    });

    let auto_storage = storage_ctrl.clone();
    tauri::async_runtime::spawn(async move {
        use std::time::{Duration, Instant};
        let mut backoff_by_addr: HashMap<SocketAddr, (Instant, Duration)> = HashMap::new();
        loop {
            let woke_from_trigger = tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => false,
                _ = auto_storage.notified_reconnect_trigger() => true,
            };
            if woke_from_trigger {
                backoff_by_addr.clear();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let now = Instant::now();
            let mut join_set = tokio::task::JoinSet::new();

            for peer in AppConfig::load().peers {
                let should_connect = peer.auto_connect_storage || auto_storage.is_desired(&peer.name);
                if !should_connect || auto_storage.is_connected(&peer.name) {
                    backoff_by_addr.remove(&peer.addr);
                    continue;
                }
                if let Some((next_try_at, _)) = backoff_by_addr.get(&peer.addr)
                    && now < *next_try_at
                {
                    continue;
                }
                let fp = if peer.fingerprint.trim().is_empty() {
                    None
                } else {
                    Some(peer.fingerprint.clone())
                };
                join_set.spawn(async move {
                    let res = QuicClient::connect(peer.addr, fp).await;
                    (peer, res)
                });
            }

            while let Some(Ok((peer, res))) = join_set.join_next().await {
                match res {
                    Ok(session) => {
                        if let Some(observed_fp) = session.peer_fingerprint() {
                            AppConfig::save_observed_fingerprint(peer.addr, observed_fp);
                        }
                        backoff_by_addr.remove(&peer.addr);
                        auto_storage.attach(peer.name, peer.addr.to_string(), session);
                    }
                    Err(_) => {
                        let next_backoff = backoff_by_addr
                            .get(&peer.addr)
                            .map(|(_, prev)| (*prev * 2).min(Duration::from_secs(8)))
                            .unwrap_or_else(|| Duration::from_millis(300));
                        backoff_by_addr.insert(peer.addr, (Instant::now() + next_backoff, next_backoff));
                    }
                }
            }
        }
    });

    let state = AppState {
        device_id,
        name,
        port: DEFAULT_PORT,
        fingerprint,
        host_running,
        lan_peers,
        incoming_clients,
        hub,
        storage_ctrl,
        storage_host,
        storage_mesh,
        mount_handle: mount_handle.clone(),
        _discovery: discovery,
    };

    let mount_for_quit = mount_handle;

    tauri::Builder::default()
        .manage(state)
        .on_window_event(|window, event| {
            if window.label() == "main" {
                match event {
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        api.prevent_close();
                        window.state::<AppState>().hub.set_thumbnails_enabled(false);
                        let _ = window.hide();
                    }
                    tauri::WindowEvent::Focused(true) => {
                        window.state::<AppState>().hub.set_thumbnails_enabled(true);
                    }
                    _ => {}
                }
            }
        })
        .setup(move |app| {
            // Wake main window when a second launch signals our single-instance listener.
            let app_handle = app.handle().clone();
            std::thread::spawn(move || {
                for stream in single_instance_listener.incoming() {
                    if stream.is_ok() {
                        if let Some(win) = app_handle.get_webview_window("main") {
                            app_handle.state::<AppState>().hub.set_thumbnails_enabled(true);
                            let _ = win.show();
                            let _ = win.unminimize();
                            let _ = win.set_focus();
                        }
                    }
                }
            });

            let show = MenuItem::with_id(app, "show", "Open DeskSplice", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let quit_mount = mount_for_quit.clone();
            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .menu(&menu)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(win) = app.get_webview_window("main") {
                            app.state::<AppState>().hub.set_thumbnails_enabled(true);
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                    "quit" => {
                        if let Some(mut handle) = quit_mount.lock().unwrap().take() {
                            handle.unmount();
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            relaunch_as_admin,
            set_peer_elevated,
            save_stream_settings,
            disconnect_incoming,
            get_peer_thumbnails,
            add_from_invite,
            open_permission_settings,
            list_lan_peers,
            list_trusted_peers,
            save_trusted_peer,
            remove_trusted_peer,
            connect_peer,
            disconnect_edge,
            list_remote_monitors,
            list_remote_windows,
            send_file_to_peer,
            pick_and_send_file,
            open_downloads_folder,
            open_remote_viewer,
            get_storage_status,
            connect_storage_peer,
            disconnect_storage_peer,
            set_storage_auto_connect,
            refresh_remote_shares,
            pick_and_add_share,
            remove_share,
            toggle_share_readonly,
            remount_storage,
            unmount_storage,
            open_mounted_storage
        ])
        .run(tauri::generate_context!())
        .expect("error while running DeskSplice");
}
