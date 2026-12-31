use desksplice_net::{IncomingStream, InputChannel, PeerSession};
use desksplice_protocol::{ControlMessage, PeerInfo, ShareInfo, StorageEvent};
use desksplice_storage::StorageMesh;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, mpsc};
use tracing::info;

const PING_INTERVAL_SECS: u64 = 5;

#[derive(Debug, Clone, Serialize)]
pub struct StoragePeerConnInfo {
    pub peer_name: String,
    pub addr: String,
    pub remote_name: Option<String>,
    pub connected: bool,
    pub reconnecting: bool,
    pub latency_ms: Option<u64>,
}

struct AttachedStoragePeer {
    peer_name: String,
    remote_name: Arc<Mutex<Option<String>>>,
    pending_shares: Arc<Mutex<Option<Vec<ShareInfo>>>>,
    storage_session_id: Option<u64>,
    control_tx: mpsc::UnboundedSender<ControlMessage>,
    input: InputChannel,
    reader_task: tokio::task::JoinHandle<()>,
    events_task: tokio::task::JoinHandle<()>,
}

enum StorageCmd {
    Attach {
        peer_name: String,
        addr: String,
        session: PeerSession,
    },
    Disconnect {
        peer_name: String,
    },
    PeerControl {
        key: String,
        msg: ControlMessage,
    },
    PeerDisconnected {
        key: String,
    },
}

#[derive(Clone)]
pub struct StorageController {
    cmd_tx: mpsc::UnboundedSender<StorageCmd>,
    connections: Arc<Mutex<HashMap<String, StoragePeerConnInfo>>>,
    desired: Arc<Mutex<HashSet<String>>>,
    disconnect_notify: Arc<Notify>,
    wake_notify: Arc<Notify>,
}

fn peer_key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl StorageController {
    pub fn start(mut local_info: PeerInfo, storage_mesh: StorageMesh) -> Self {
        // Empty displays signals a lightweight storage-only session to remote hosts
        // while staying 100% wire-compatible with older versions.
        local_info.displays.clear();

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let connections = Arc::new(Mutex::new(HashMap::new()));
        let desired = Arc::new(Mutex::new(HashSet::new()));
        let disconnect_notify = Arc::new(Notify::new());
        let wake_notify = Arc::new(Notify::new());

        tokio::spawn(run_storage_loop(
            local_info,
            storage_mesh,
            cmd_tx.clone(),
            cmd_rx,
            connections.clone(),
            desired.clone(),
            disconnect_notify.clone(),
        ));

        Self {
            cmd_tx,
            connections,
            desired,
            disconnect_notify,
            wake_notify,
        }
    }

    pub fn attach(&self, peer_name: String, addr: String, session: PeerSession) {
        self.desired.lock().unwrap().insert(peer_key(&peer_name));
        let _ = self.cmd_tx.send(StorageCmd::Attach {
            peer_name,
            addr,
            session,
        });
    }

    pub fn disconnect(&self, peer_name: &str) {
        self.desired.lock().unwrap().remove(&peer_key(peer_name));
        let _ = self.cmd_tx.send(StorageCmd::Disconnect {
            peer_name: peer_name.to_string(),
        });
    }

    pub fn is_desired(&self, peer_name: &str) -> bool {
        self.desired.lock().unwrap().contains(&peer_key(peer_name))
    }

    pub fn is_connected(&self, peer_name: &str) -> bool {
        self.connections
            .lock()
            .unwrap()
            .get(&peer_key(peer_name))
            .is_some_and(|c| c.connected)
    }

    pub fn wake_reconnect(&self) {
        self.wake_notify.notify_waiters();
    }

    pub async fn notified_reconnect_trigger(&self) {
        tokio::select! {
            _ = self.disconnect_notify.notified() => {}
            _ = self.wake_notify.notified() => {}
        }
    }

    pub fn connection_statuses(&self) -> HashMap<String, StoragePeerConnInfo> {
        self.connections.lock().unwrap().clone()
    }
}

async fn run_storage_loop(
    local_info: PeerInfo,
    storage_mesh: StorageMesh,
    cmd_tx: mpsc::UnboundedSender<StorageCmd>,
    mut cmd_rx: mpsc::UnboundedReceiver<StorageCmd>,
    connections: Arc<Mutex<HashMap<String, StoragePeerConnInfo>>>,
    desired: Arc<Mutex<HashSet<String>>>,
    disconnect_notify: Arc<Notify>,
) {
    let mut peers: HashMap<String, AttachedStoragePeer> = HashMap::new();
    let mut ping_tick = tokio::time::interval(Duration::from_secs(PING_INTERVAL_SECS));

    loop {
        tokio::select! {
            _ = ping_tick.tick() => {
                let ts = now_ms();
                for peer in peers.values() {
                    let _ = peer.control_tx.send(ControlMessage::Ping(ts));
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    StorageCmd::Attach {
                        peer_name,
                        addr,
                        session,
                    } => {
                        let key = peer_key(&peer_name);
                        if let Some(old) = peers.remove(&key) {
                            old.reader_task.abort();
                            old.events_task.abort();
                            old.input.close("replaced");
                            if let (Some(name), Some(sid)) = (
                                old.remote_name.lock().unwrap().clone(),
                                old.storage_session_id,
                            ) {
                                storage_mesh.detach_peer_session(&name, sid);
                            }
                        }

                        let (mut control, input) = session.split();
                        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ControlMessage>();
                        let _ = out_tx.send(ControlMessage::Hello(local_info.clone()));
                        let _ = out_tx.send(ControlMessage::ListShares);

                        let remote_name: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
                        let pending_shares: Arc<Mutex<Option<Vec<ShareInfo>>>> =
                            Arc::new(Mutex::new(None));

                        let ev_input = input.clone();
                        let ev_mesh = storage_mesh.clone();
                        let ev_name = remote_name.clone();
                        let ev_pending = pending_shares.clone();
                        let events_task = tokio::spawn(async move {
                            while let Ok(stream) = ev_input.accept_stream().await {
                                if let IncomingStream::StorageEvents(mut ev_rx) = stream {
                                    while let Ok(ev) = ev_rx.recv_event().await {
                                        if let Some(name) = ev_name.lock().unwrap().clone() {
                                            ev_mesh.apply_event(&name, ev);
                                        } else if let StorageEvent::SharesUpdated(shares) = ev {
                                            *ev_pending.lock().unwrap() = Some(shares);
                                        }
                                    }
                                }
                            }
                        });

                        let loop_tx = cmd_tx.clone();
                        let key_for_reader = key.clone();
                        let reader_task = tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    Some(out_msg) = out_rx.recv() => {
                                        if control.send(&out_msg).await.is_err() {
                                            break;
                                        }
                                    }
                                    incoming = control.recv() => {
                                        match incoming {
                                            Ok(msg) => {
                                                let _ = loop_tx.send(StorageCmd::PeerControl {
                                                    key: key_for_reader.clone(),
                                                    msg,
                                                });
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                }
                            }
                            let _ = loop_tx.send(StorageCmd::PeerDisconnected {
                                key: key_for_reader,
                            });
                        });

                        info!("storage connection attached to '{peer_name}' ({addr})");
                        connections.lock().unwrap().insert(
                            key.clone(),
                            StoragePeerConnInfo {
                                peer_name: peer_name.clone(),
                                addr,
                                remote_name: None,
                                connected: true,
                                reconnecting: false,
                                latency_ms: None,
                            },
                        );
                        peers.insert(
                            key,
                            AttachedStoragePeer {
                                peer_name,
                                remote_name,
                                pending_shares,
                                storage_session_id: None,
                                control_tx: out_tx,
                                input,
                                reader_task,
                                events_task,
                            },
                        );
                    }
                    StorageCmd::Disconnect { peer_name } => {
                        let key = peer_key(&peer_name);
                        if let Some(old) = peers.remove(&key) {
                            old.reader_task.abort();
                            old.events_task.abort();
                            old.input.close("detached");
                            if let (Some(name), Some(sid)) = (
                                old.remote_name.lock().unwrap().clone(),
                                old.storage_session_id,
                            ) {
                                storage_mesh.detach_peer_session(&name, sid);
                            }
                            info!("storage connection detached from '{}'", old.peer_name);
                        }
                        connections.lock().unwrap().remove(&key);
                    }
                    StorageCmd::PeerDisconnected { key } => {
                        let is_still_desired = desired.lock().unwrap().contains(&key);
                        if let Some(old) = peers.remove(&key) {
                            old.reader_task.abort();
                            old.events_task.abort();
                            old.input.close("disconnected");
                            let remote = old.remote_name.lock().unwrap().clone();
                            let had_session = old.storage_session_id.is_some();
                            if let (Some(name), Some(sid)) = (remote.clone(), old.storage_session_id) {
                                storage_mesh.mark_session_disconnected(&name, sid);
                            }
                            if is_still_desired || had_session {
                                if let Some(info) = connections.lock().unwrap().get_mut(&key) {
                                    info.connected = false;
                                    info.reconnecting = true;
                                    info.latency_ms = None;
                                }
                            } else {
                                connections.lock().unwrap().remove(&key);
                            }
                            info!("storage connection interrupted for '{}'", old.peer_name);
                        }
                        disconnect_notify.notify_waiters();
                    }
                    StorageCmd::PeerControl { key, msg } => match msg {
                        ControlMessage::Hello(info) => {
                            if let Some(peer) = peers.get_mut(&key) {
                                *peer.remote_name.lock().unwrap() = Some(info.name.clone());
                                let initial_shares =
                                    peer.pending_shares.lock().unwrap().take().unwrap_or_default();
                                let sid = storage_mesh.attach_peer(
                                    info.name.clone(),
                                    peer.input.clone(),
                                    initial_shares,
                                );
                                peer.storage_session_id = Some(sid);
                                if let Some(conn_info) = connections.lock().unwrap().get_mut(&key) {
                                    conn_info.remote_name = Some(info.name);
                                }
                                let _ = peer.control_tx.send(ControlMessage::ListShares);
                                let _ = peer.control_tx.send(ControlMessage::Ping(now_ms()));
                            }
                        }
                        ControlMessage::ShareList(shares) => {
                            if let Some(peer) = peers.get(&key) {
                                if let Some(name) = peer.remote_name.lock().unwrap().clone() {
                                    if let Some(sid) = peer.storage_session_id {
                                        storage_mesh.update_peer_shares_for_session(&name, sid, shares);
                                    } else {
                                        storage_mesh.update_peer_shares(&name, shares);
                                    }
                                } else {
                                    *peer.pending_shares.lock().unwrap() = Some(shares);
                                }
                            }
                        }
                        ControlMessage::Ping(seq) => {
                            if let Some(peer) = peers.get(&key) {
                                let _ = peer.control_tx.send(ControlMessage::Pong(seq));
                            }
                        }
                        ControlMessage::Pong(sent_ms) => {
                            let rtt = now_ms().saturating_sub(sent_ms);
                            if let Some(conn_info) = connections.lock().unwrap().get_mut(&key) {
                                conn_info.latency_ms = Some(rtt);
                            }
                        }
                        _ => {}
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{HostSessionEvent, run_host_session_with_storage_host};
    use desksplice_net::{DeviceIdentity, QuicClient, QuicServer};
    use desksplice_protocol::{DeviceId, OsKind};
    use desksplice_storage::{ShareConfig, StorageHost};

    #[tokio::test]
    async fn storage_controller_connects_lightweight_reads_and_disconnects_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "desksplice-storage-conn-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), b"storage-only-ok").unwrap();

        let identity = DeviceIdentity::generate("mac-host").unwrap();
        let fp = identity.fingerprint.clone();
        let server = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
        let addr = server.local_addr().unwrap();

        let host = StorageHost::new(vec![ShareConfig {
            id: "Projects".into(),
            name: "Projects".into(),
            path: dir.clone(),
            read_only: false,
        }]);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<HostSessionEvent>();

        let host_for_srv = host.clone();
        let srv_task = tokio::spawn(async move {
            let session = server.accept().await.unwrap();
            let host_info = PeerInfo {
                id: DeviceId::random(),
                name: "MacHost".into(),
                os: OsKind::MacOs,
                displays: vec![],
            };
            let _ = run_host_session_with_storage_host(session, host_info, ev_tx, host_for_srv)
                .await;
            drop(server);
        });

        let mesh = StorageMesh::new();
        let local_info = PeerInfo {
            id: DeviceId::random(),
            name: "WinClient".into(),
            os: OsKind::Windows,
            displays: vec![desksplice_protocol::DisplayRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }],
        };
        let ctrl = StorageController::start(local_info, mesh.clone());

        let client = QuicClient::connect(addr, Some(fp)).await.unwrap();
        ctrl.attach("MacPair".into(), addr.to_string(), client);

        // Host must recognize the incoming session as storage_only = true.
        let mut saw_storage_only = false;
        let ev_res = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = ev_rx.recv().await {
                if let HostSessionEvent::PeerIdentified { storage_only, .. } = ev {
                    saw_storage_only = storage_only;
                    break;
                }
            }
        })
        .await;
        assert!(ev_res.is_ok(), "timed out waiting for PeerIdentified");
        assert!(saw_storage_only, "expected storage_only=true on host");

        // Wait briefly for ShareList sync, then read file over dedicated storage connection.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(ctrl.is_connected("MacPair"));
        assert_eq!(host.active_peer_count(), 1);
        let data = mesh.read_all("MacHost/Projects/notes.txt").await.unwrap();
        assert_eq!(data, b"storage-only-ok");

        // Explicit disconnect detaches immediately and tears down host peer count.
        ctrl.disconnect("MacPair");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!ctrl.is_connected("MacPair"));
        assert!(!ctrl.is_desired("MacPair"));
        assert!(mesh.list_remote_peers().is_empty());
        assert_eq!(host.active_peer_count(), 0);

        srv_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
