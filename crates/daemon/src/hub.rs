use crate::session::{check_edge_cross, entry_point};
use desksplice_net::{IncomingStream, InputChannel, PeerSession};
use desksplice_platform::{
    CaptureEvent, CaptureHandle, SystemClipboard, start_input_capture, virtual_desktop_bounds,
};
use desksplice_protocol::{ControlMessage, InputEvent, KeyCode, OsKind, PeerInfo, ScreenEdge};
use desksplice_storage::{StorageHost, StorageMesh};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::{info, warn};

const CLIPBOARD_POLL_MS: u64 = 300;
const PING_INTERVAL_SECS: u64 = 3;
const THUMBNAIL_INTERVAL_SECS: u64 = 5;
const THUMBNAIL_MAX_WIDTH: u32 = 320;

struct AttachedPeer {
    addr: String,
    peer_name: Arc<Mutex<Option<String>>>,
    storage_session_id: Option<u64>,
    remote_os: Option<OsKind>,
    swap_cmd_ctrl: bool,
    reverse_scroll: bool,
    control_tx: mpsc::UnboundedSender<ControlMessage>,
    input: InputChannel,
    reader_task: tokio::task::JoinHandle<()>,
    storage_host_task: Option<tokio::task::JoinHandle<()>>,
    storage_events_task: Option<tokio::task::JoinHandle<()>>,
}

enum HubCommand {
    Attach {
        edge: ScreenEdge,
        addr: String,
        session: PeerSession,
        swap_cmd_ctrl: bool,
        reverse_scroll: bool,
        allow_elevated: bool,
    },
    UpdateOptions {
        edge: ScreenEdge,
        swap_cmd_ctrl: bool,
        reverse_scroll: bool,
    },
    SetElevatedControl {
        edge: ScreenEdge,
        allow: bool,
    },
    Detach {
        edge: ScreenEdge,
    },
    PeerControl {
        edge: ScreenEdge,
        msg: ControlMessage,
    },
    PeerDisconnected {
        edge: ScreenEdge,
    },
}

#[derive(Clone)]
pub struct HubController {
    cmd_tx: mpsc::UnboundedSender<HubCommand>,
    connected: Arc<Mutex<HashMap<ScreenEdge, String>>>,
    latencies: Arc<Mutex<HashMap<ScreenEdge, u64>>>,
    thumbnails: Arc<Mutex<HashMap<ScreenEdge, Vec<u8>>>>,
}

impl HubController {
    pub fn start(local_info: PeerInfo) -> Self {
        Self::start_with_storage(local_info, None, None)
    }

    pub fn start_with_storage(
        local_info: PeerInfo,
        storage_host: Option<StorageHost>,
        storage_mesh: Option<StorageMesh>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let connected = Arc::new(Mutex::new(HashMap::new()));
        let latencies = Arc::new(Mutex::new(HashMap::new()));
        let thumbnails = Arc::new(Mutex::new(HashMap::new()));
        let controller = Self {
            cmd_tx: cmd_tx.clone(),
            connected: connected.clone(),
            latencies: latencies.clone(),
            thumbnails: thumbnails.clone(),
        };
        tokio::spawn(run_hub_loop(
            local_info,
            cmd_tx,
            cmd_rx,
            connected,
            latencies,
            thumbnails,
            storage_host,
            storage_mesh,
        ));
        controller
    }

    pub fn attach(
        &self,
        edge: ScreenEdge,
        addr: String,
        session: PeerSession,
        swap_cmd_ctrl: bool,
        reverse_scroll: bool,
        allow_elevated: bool,
    ) {
        let _ = self.cmd_tx.send(HubCommand::Attach {
            edge,
            addr,
            session,
            swap_cmd_ctrl,
            reverse_scroll,
            allow_elevated,
        });
    }

    pub fn set_allow_elevated(&self, edge: ScreenEdge, allow: bool) {
        let _ = self
            .cmd_tx
            .send(HubCommand::SetElevatedControl { edge, allow });
    }

    pub fn update_peer_options(
        &self,
        edge: ScreenEdge,
        swap_cmd_ctrl: bool,
        reverse_scroll: bool,
    ) {
        let _ = self.cmd_tx.send(HubCommand::UpdateOptions {
            edge,
            swap_cmd_ctrl,
            reverse_scroll,
        });
    }

    pub fn detach(&self, edge: ScreenEdge) {
        let _ = self.cmd_tx.send(HubCommand::Detach { edge });
    }

    pub fn connected_peers(&self) -> HashMap<ScreenEdge, String> {
        self.connected.lock().unwrap().clone()
    }

    pub fn peer_latencies(&self) -> HashMap<ScreenEdge, u64> {
        self.latencies.lock().unwrap().clone()
    }

    pub fn peer_thumbnails(&self) -> HashMap<ScreenEdge, Vec<u8>> {
        self.thumbnails.lock().unwrap().clone()
    }
}

async fn run_hub_loop(
    local_info: PeerInfo,
    cmd_tx: mpsc::UnboundedSender<HubCommand>,
    mut cmd_rx: mpsc::UnboundedReceiver<HubCommand>,
    connected_snapshot: Arc<Mutex<HashMap<ScreenEdge, String>>>,
    latencies_snapshot: Arc<Mutex<HashMap<ScreenEdge, u64>>>,
    thumbnails_snapshot: Arc<Mutex<HashMap<ScreenEdge, Vec<u8>>>>,
    storage_host: Option<StorageHost>,
    storage_mesh: Option<StorageMesh>,
) {
    let local_display = virtual_desktop_bounds();
    let mut clipboard = SystemClipboard::new().ok();
    let mut last_clipboard = clipboard
        .as_mut()
        .and_then(|cb| cb.get_text().ok())
        .unwrap_or_default();
    let mut last_image_hash: Option<u64> = None;

    let (capture_handle, mut capture_rx): (Option<CaptureHandle>, mpsc::UnboundedReceiver<CaptureEvent>) =
        match start_input_capture() {
            Ok((handle, rx)) => (Some(handle), rx),
            Err(err) => {
                warn!("hub input capture unavailable ({err})");
                let (_tx, rx) = mpsc::unbounded_channel();
                (None, rx)
            }
        };

    let mut peers: HashMap<ScreenEdge, AttachedPeer> = HashMap::new();
    let mut active_edge: Option<ScreenEdge> = None;
    let mut clip_tick = tokio::time::interval(Duration::from_millis(CLIPBOARD_POLL_MS));
    let mut ping_tick = tokio::time::interval(Duration::from_secs(PING_INTERVAL_SECS));
    let mut thumb_tick = tokio::time::interval(Duration::from_secs(THUMBNAIL_INTERVAL_SECS));

    loop {
        tokio::select! {
            _ = ping_tick.tick() => {
                let ts = now_ms();
                for peer in peers.values() {
                    let _ = peer.control_tx.send(ControlMessage::Ping(ts));
                }
            }
            _ = thumb_tick.tick() => {
                for peer in peers.values() {
                    let _ = peer.control_tx.send(ControlMessage::RequestThumbnail {
                        max_width: THUMBNAIL_MAX_WIDTH,
                    });
                }
            }
            _ = clip_tick.tick() => {
                if peers.is_empty() {
                    continue;
                }
                if let Some(cb) = clipboard.as_mut() {
                    if let Ok(text) = cb.get_text()
                        && text != last_clipboard
                    {
                        last_clipboard = text.clone();
                        for peer in peers.values() {
                            let _ = peer.control_tx.send(ControlMessage::ClipboardText(text.clone()));
                        }
                    } else if let Ok((width, height, png)) = cb.get_image_png()
                        && png.len() < 3_500_000
                    {
                        let hash = hash_bytes(&png);
                        if last_image_hash != Some(hash) {
                            last_image_hash = Some(hash);
                            for peer in peers.values() {
                                let _ = peer.control_tx.send(ControlMessage::ClipboardImage {
                                    width,
                                    height,
                                    png: png.clone(),
                                });
                            }
                        }
                    }
                }
            }
            Some(cap) = capture_rx.recv() => {
                match cap {
                    CaptureEvent::CursorMoved { x, y, dx, dy } if active_edge.is_none() => {
                        let bounds = virtual_desktop_bounds();
                        for (&edge, peer) in &peers {
                            if let Some(pos) = check_edge_cross(bounds, edge, x, y, dx, dy)
                                && let Some(handle) = &capture_handle
                            {
                                handle.set_grabbed(true);
                                active_edge = Some(edge);
                                info!("hub switched to {} via {edge:?}", peer.addr);
                                let _ = peer.control_tx.send(ControlMessage::EnterScreen {
                                    edge: edge.opposite(),
                                    normalized_pos: pos,
                                });
                                break;
                            }
                        }
                    }
                    CaptureEvent::Input(ev) => {
                        if let Some(edge) = active_edge
                            && let Some(peer) = peers.get(&edge)
                        {
                            let mapped = remap_input_event(
                                ev,
                                local_info.os,
                                peer.remote_os,
                                peer.swap_cmd_ctrl,
                                peer.reverse_scroll,
                            );
                            let _ = peer.input.send(&mapped);
                        }
                    }
                    CaptureEvent::EmergencyRelease => {
                        if let Some(edge) = active_edge.take()
                            && let Some(peer) = peers.get(&edge)
                        {
                            let _ = peer.control_tx.send(ControlMessage::LeaveScreen);
                        }
                    }
                    _ => {}
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    HubCommand::Attach {
                        edge,
                        addr,
                        session,
                        swap_cmd_ctrl,
                        reverse_scroll,
                        allow_elevated,
                    } => {
                        if let Some(old) = peers.remove(&edge) {
                            old.reader_task.abort();
                            if let Some(t) = old.storage_host_task {
                                t.abort();
                            }
                            if let Some(t) = old.storage_events_task {
                                t.abort();
                            }
                            if let (Some(mesh), Some(name), Some(sid)) = (
                                &storage_mesh,
                                old.peer_name.lock().unwrap().clone(),
                                old.storage_session_id,
                            ) {
                                mesh.detach_peer_session(&name, sid);
                            }
                        }
                        let (mut control, input) = session.split();
                        let (peer_tx, mut peer_rx) = mpsc::unbounded_channel::<ControlMessage>();
                        let _ = peer_tx.send(ControlMessage::Hello(local_info.clone()));
                        let _ = peer_tx.send(ControlMessage::SetElevatedControl(allow_elevated));
                        let _ = peer_tx.send(ControlMessage::ListShares);
                        if let Some(host) = &storage_host {
                            let _ = peer_tx.send(ControlMessage::ShareList(host.list_shares_info()));
                        }
                        let hub_tx = cmd_tx.clone();
                        let peer_name_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

                        let storage_host_task = storage_host
                            .as_ref()
                            .map(|host| host.serve_peer(input.clone()));

                        let storage_events_task = storage_mesh.as_ref().map(|mesh| {
                            let ev_input = input.clone();
                            let ev_mesh = mesh.clone();
                            let ev_name = peer_name_slot.clone();
                            tokio::spawn(async move {
                                while let Ok(stream) = ev_input.accept_stream().await {
                                    if let IncomingStream::StorageEvents(mut ev_rx) = stream {
                                        let m = ev_mesh.clone();
                                        let n = ev_name.clone();
                                        tokio::spawn(async move {
                                            while let Ok(ev) = ev_rx.recv_event().await {
                                                if let Some(peer_name) = n.lock().unwrap().clone() {
                                                    m.apply_event(&peer_name, ev);
                                                }
                                            }
                                        });
                                    }
                                }
                            })
                        });

                        let reader_task = tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    Some(out_msg) = peer_rx.recv() => {
                                        if control.send(&out_msg).await.is_err() {
                                            break;
                                        }
                                    }
                                    incoming = control.recv() => {
                                        match incoming {
                                            Ok(msg) => {
                                                let _ = hub_tx.send(HubCommand::PeerControl { edge, msg });
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                }
                            }
                            let _ = hub_tx.send(HubCommand::PeerDisconnected { edge });
                        });

                        peers.insert(edge, AttachedPeer {
                            addr: addr.clone(),
                            peer_name: peer_name_slot,
                            storage_session_id: None,
                            remote_os: None,
                            swap_cmd_ctrl,
                            reverse_scroll,
                            control_tx: peer_tx,
                            input,
                            reader_task,
                            storage_host_task,
                            storage_events_task,
                        });
                        connected_snapshot.lock().unwrap().insert(edge, addr);
                    }
                    HubCommand::UpdateOptions {
                        edge,
                        swap_cmd_ctrl,
                        reverse_scroll,
                    } => {
                        if let Some(peer) = peers.get_mut(&edge) {
                            peer.swap_cmd_ctrl = swap_cmd_ctrl;
                            peer.reverse_scroll = reverse_scroll;
                        }
                    }
                    HubCommand::SetElevatedControl { edge, allow } => {
                        if let Some(peer) = peers.get(&edge) {
                            let _ = peer.control_tx.send(ControlMessage::SetElevatedControl(allow));
                        }
                    }
                    HubCommand::Detach { edge } | HubCommand::PeerDisconnected { edge } => {
                        if let Some(old) = peers.remove(&edge) {
                            old.reader_task.abort();
                            if let Some(t) = old.storage_host_task {
                                t.abort();
                            }
                            if let Some(t) = old.storage_events_task {
                                t.abort();
                            }
                            if let (Some(mesh), Some(name), Some(sid)) = (
                                &storage_mesh,
                                old.peer_name.lock().unwrap().clone(),
                                old.storage_session_id,
                            ) {
                                mesh.detach_peer_session(&name, sid);
                            }
                        }
                        connected_snapshot.lock().unwrap().remove(&edge);
                        latencies_snapshot.lock().unwrap().remove(&edge);
                        thumbnails_snapshot.lock().unwrap().remove(&edge);
                        if active_edge == Some(edge) {
                            active_edge = None;
                            if let Some(handle) = &capture_handle {
                                handle.set_grabbed(false);
                            }
                        }
                    }
                    HubCommand::PeerControl { edge, msg } => {
                        match msg {
                            ControlMessage::Hello(info) => {
                                if let Some(peer) = peers.get_mut(&edge) {
                                    peer.remote_os = Some(info.os);
                                    *peer.peer_name.lock().unwrap() = Some(info.name.clone());
                                    if let Some(mesh) = &storage_mesh {
                                        peer.storage_session_id = Some(mesh.attach_peer(
                                            info.name,
                                            peer.input.clone(),
                                            Vec::new(),
                                        ));
                                        let _ = peer.control_tx.send(ControlMessage::ListShares);
                                    }
                                    let _ = peer.control_tx.send(ControlMessage::Ping(now_ms()));
                                    let _ = peer.control_tx.send(ControlMessage::RequestThumbnail {
                                        max_width: THUMBNAIL_MAX_WIDTH,
                                    });
                                }
                            }
                            ControlMessage::ListShares => {
                                if let Some(peer) = peers.get(&edge) {
                                    let shares = storage_host
                                        .as_ref()
                                        .map(|h| h.list_shares_info())
                                        .unwrap_or_default();
                                    let _ = peer.control_tx.send(ControlMessage::ShareList(shares));
                                }
                            }
                            ControlMessage::ShareList(shares) => {
                                if let (Some(mesh), Some(peer)) = (&storage_mesh, peers.get(&edge))
                                    && let Some(name) = peer.peer_name.lock().unwrap().clone()
                                {
                                    mesh.update_peer_shares(&name, shares);
                                }
                            }
                            ControlMessage::LeaveScreen if active_edge == Some(edge) => {
                                active_edge = None;
                                if let Some(handle) = &capture_handle {
                                    handle.set_grabbed(false);
                                    let (x, y) = entry_point(local_display, edge, 0.5);
                                    handle.warp_cursor(x, y);
                                }
                            }
                            ControlMessage::ClipboardText(text) => {
                                last_clipboard = text.clone();
                                if let Some(cb) = clipboard.as_mut() {
                                    let _ = cb.set_text(&text);
                                }
                                for (&other_edge, peer) in &peers {
                                    if other_edge != edge {
                                        let _ = peer.control_tx.send(ControlMessage::ClipboardText(text.clone()));
                                    }
                                }
                            }
                            ControlMessage::ClipboardImage { width, height, png } => {
                                last_image_hash = Some(hash_bytes(&png));
                                if let Some(cb) = clipboard.as_mut() {
                                    let _ = cb.set_image_png(&png);
                                }
                                for (&other_edge, peer) in &peers {
                                    if other_edge != edge {
                                        let _ = peer.control_tx.send(ControlMessage::ClipboardImage {
                                            width,
                                            height,
                                            png: png.clone(),
                                        });
                                    }
                                }
                            }
                            ControlMessage::Ping(seq) => {
                                if let Some(peer) = peers.get(&edge) {
                                    let _ = peer.control_tx.send(ControlMessage::Pong(seq));
                                }
                            }
                            ControlMessage::Pong(sent_ms) => {
                                let rtt = now_ms().saturating_sub(sent_ms);
                                latencies_snapshot.lock().unwrap().insert(edge, rtt);
                            }
                            ControlMessage::Thumbnail { jpeg, .. } => {
                                thumbnails_snapshot.lock().unwrap().insert(edge, jpeg);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

pub fn remap_input_event(
    ev: InputEvent,
    local_os: OsKind,
    remote_os: Option<OsKind>,
    swap_cmd_ctrl: bool,
    reverse_scroll: bool,
) -> InputEvent {
    let ev = if reverse_scroll {
        match ev {
            InputEvent::MouseScroll { dx, dy } => InputEvent::MouseScroll { dx: -dx, dy: -dy },
            other => other,
        }
    } else {
        ev
    };
    if !swap_cmd_ctrl {
        return ev;
    }
    let Some(remote_os) = remote_os else {
        return ev;
    };
    if (local_os == OsKind::MacOs) == (remote_os == OsKind::MacOs) {
        return ev;
    }
    match ev {
        InputEvent::Key {
            code: KeyCode::Meta,
            pressed,
        } => InputEvent::Key {
            code: KeyCode::Control,
            pressed,
        },
        InputEvent::Key {
            code: KeyCode::Control,
            pressed,
        } => InputEvent::Key {
            code: KeyCode::Meta,
            pressed,
        },
        other => other,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_cmd_and_ctrl_between_macos_and_windows_only() {
        let meta = InputEvent::Key { code: KeyCode::Meta, pressed: true };
        let ctrl = InputEvent::Key { code: KeyCode::Control, pressed: false };
        let char_c = InputEvent::Key { code: KeyCode::Char('c'), pressed: true };
        let scroll = InputEvent::MouseScroll { dx: 1, dy: -3 };

        assert_eq!(remap_input_event(meta.clone(), OsKind::MacOs, Some(OsKind::Windows), true, false), InputEvent::Key { code: KeyCode::Control, pressed: true });
        assert_eq!(remap_input_event(ctrl.clone(), OsKind::Windows, Some(OsKind::MacOs), true, false), InputEvent::Key { code: KeyCode::Meta, pressed: false });
        assert_eq!(remap_input_event(meta.clone(), OsKind::MacOs, Some(OsKind::Linux), true, false), InputEvent::Key { code: KeyCode::Control, pressed: true });
        assert_eq!(remap_input_event(meta.clone(), OsKind::MacOs, Some(OsKind::MacOs), true, false), meta);
        assert_eq!(remap_input_event(ctrl.clone(), OsKind::Windows, Some(OsKind::Linux), true, false), ctrl);
        assert_eq!(remap_input_event(meta.clone(), OsKind::MacOs, Some(OsKind::Windows), false, false), meta);
        assert_eq!(remap_input_event(meta.clone(), OsKind::MacOs, None, true, false), meta);
        assert_eq!(remap_input_event(char_c.clone(), OsKind::MacOs, Some(OsKind::Windows), true, false), char_c);
        assert_eq!(remap_input_event(scroll.clone(), OsKind::MacOs, Some(OsKind::Windows), true, true), InputEvent::MouseScroll { dx: -1, dy: 3 });
        assert_eq!(remap_input_event(scroll.clone(), OsKind::MacOs, Some(OsKind::Windows), true, false), scroll);
    }
}
