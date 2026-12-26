use crate::session::{check_edge_cross, entry_point};
use onedesktop_net::{InputChannel, PeerSession};
use onedesktop_platform::{
    CaptureEvent, CaptureHandle, SystemClipboard, primary_display, start_input_capture,
};
use onedesktop_protocol::{ControlMessage, PeerInfo, ScreenEdge};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

const CLIPBOARD_POLL_MS: u64 = 300;

struct AttachedPeer {
    addr: String,
    control_tx: mpsc::UnboundedSender<ControlMessage>,
    input: InputChannel,
    reader_task: tokio::task::JoinHandle<()>,
}

enum HubCommand {
    Attach {
        edge: ScreenEdge,
        addr: String,
        session: PeerSession,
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
}

impl HubController {
    pub fn start(local_info: PeerInfo) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let connected = Arc::new(Mutex::new(HashMap::new()));
        let controller = Self {
            cmd_tx: cmd_tx.clone(),
            connected: connected.clone(),
        };
        tokio::spawn(run_hub_loop(local_info, cmd_tx, cmd_rx, connected));
        controller
    }

    pub fn attach(&self, edge: ScreenEdge, addr: String, session: PeerSession) {
        let _ = self.cmd_tx.send(HubCommand::Attach {
            edge,
            addr,
            session,
        });
    }

    pub fn detach(&self, edge: ScreenEdge) {
        let _ = self.cmd_tx.send(HubCommand::Detach { edge });
    }

    pub fn connected_peers(&self) -> HashMap<ScreenEdge, String> {
        self.connected.lock().unwrap().clone()
    }
}

async fn run_hub_loop(
    local_info: PeerInfo,
    cmd_tx: mpsc::UnboundedSender<HubCommand>,
    mut cmd_rx: mpsc::UnboundedReceiver<HubCommand>,
    connected_snapshot: Arc<Mutex<HashMap<ScreenEdge, String>>>,
) {
    let local_display = primary_display();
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

    loop {
        tokio::select! {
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
                        for (&edge, peer) in &peers {
                            if let Some(pos) = check_edge_cross(local_display, edge, x, y, dx, dy)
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
                            let _ = peer.input.send(&ev);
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
                    HubCommand::Attach { edge, addr, session } => {
                        if let Some(old) = peers.remove(&edge) {
                            old.reader_task.abort();
                        }
                        let (mut control, input) = session.split();
                        let (peer_tx, mut peer_rx) = mpsc::unbounded_channel::<ControlMessage>();
                        let _ = peer_tx.send(ControlMessage::Hello(local_info.clone()));
                        let hub_tx = cmd_tx.clone();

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
                            control_tx: peer_tx,
                            input,
                            reader_task,
                        });
                        connected_snapshot.lock().unwrap().insert(edge, addr);
                    }
                    HubCommand::Detach { edge } | HubCommand::PeerDisconnected { edge } => {
                        if let Some(old) = peers.remove(&edge) {
                            old.reader_task.abort();
                        }
                        connected_snapshot.lock().unwrap().remove(&edge);
                        if active_edge == Some(edge) {
                            active_edge = None;
                            if let Some(handle) = &capture_handle {
                                handle.set_grabbed(false);
                            }
                        }
                    }
                    HubCommand::PeerControl { edge, msg } => {
                        match msg {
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
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}
