use desksplice_net::InputChannel;
use desksplice_protocol::{
    FileKind, STORAGE_MAX_CHUNK_BYTES, ShareInfo, StorageAttr, StorageDirEntry, StorageErrorCode,
    StorageEvent, StorageRequest, StorageResponse,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

const ATTR_TTL: Duration = Duration::from_secs(20);
const DIR_TTL: Duration = Duration::from_secs(15);
const READ_BLOCK_SIZE: u64 = 512 * 1024;
const READ_CACHE_BUDGET_BYTES: usize = 64 * 1024 * 1024;
const STORAGE_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const STORAGE_SYNC_TIMEOUT: Duration = Duration::from_secs(5);
const DISCONNECT_GRACE_PERIOD: Duration = Duration::from_secs(30);
const RPC_RECONNECT_WAIT: Duration = Duration::from_secs(12);

#[derive(Debug, Error)]
pub enum VfsError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("not a directory: {0}")]
    NotDirectory(String),
    #[error("is a directory: {0}")]
    IsDirectory(String),
    #[error("directory not empty: {0}")]
    NotEmpty(String),
    #[error("read-only filesystem: {0}")]
    ReadOnly(String),
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("io error: {0}")]
    Io(String),
}

impl VfsError {
    pub fn from_code(code: StorageErrorCode, msg: String) -> Self {
        match code {
            StorageErrorCode::NotFound => Self::NotFound(msg),
            StorageErrorCode::PermissionDenied => Self::PermissionDenied(msg),
            StorageErrorCode::AlreadyExists => Self::AlreadyExists(msg),
            StorageErrorCode::NotDirectory => Self::NotDirectory(msg),
            StorageErrorCode::IsDirectory => Self::IsDirectory(msg),
            StorageErrorCode::NotEmpty => Self::NotEmpty(msg),
            StorageErrorCode::ReadOnly => Self::ReadOnly(msg),
            StorageErrorCode::InvalidPath => Self::InvalidPath(msg),
            StorageErrorCode::Io => Self::Io(msg),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerStorageStatus {
    Syncing,
    Ready,
    Reconnecting,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemotePeerShares {
    pub peer_name: String,
    pub shares: Vec<ShareInfo>,
    pub status: PeerStorageStatus,
    pub error: Option<String>,
    pub last_synced_ms: Option<u64>,
}

struct CachedAttr {
    attr: Option<StorageAttr>,
    expires_at: Instant,
}

struct CachedDir {
    entries: Vec<StorageDirEntry>,
    expires_at: Instant,
}

struct CachedBlock {
    data: Arc<Vec<u8>>,
    eof: bool,
    last_used: Instant,
    expires_at: Instant,
}

#[derive(Default)]
struct PeerCache {
    attrs: HashMap<(String, String), CachedAttr>,
    dirs: HashMap<(String, String), CachedDir>,
    blocks: HashMap<(String, String, u64), CachedBlock>,
    block_bytes_total: usize,
}

impl PeerCache {
    fn key(share: &str, path: &str) -> (String, String) {
        (
            share.to_ascii_lowercase(),
            path.trim_matches('/').to_ascii_lowercase(),
        )
    }

    fn get_attr(&self, share: &str, path: &str) -> Option<Option<StorageAttr>> {
        let entry = self.attrs.get(&Self::key(share, path))?;
        if Instant::now() <= entry.expires_at {
            Some(entry.attr.clone())
        } else {
            None
        }
    }

    fn put_attr(&mut self, share: &str, path: &str, attr: Option<StorageAttr>) {
        if self.attrs.len() > 32_768 {
            let now = Instant::now();
            self.attrs.retain(|_, v| v.expires_at > now);
        }
        self.attrs.insert(
            Self::key(share, path),
            CachedAttr {
                attr,
                expires_at: Instant::now() + ATTR_TTL,
            },
        );
    }

    fn get_dir(&self, share: &str, path: &str) -> Option<Vec<StorageDirEntry>> {
        let entry = self.dirs.get(&Self::key(share, path))?;
        if Instant::now() <= entry.expires_at {
            Some(entry.entries.clone())
        } else {
            None
        }
    }

    fn put_dir(&mut self, share: &str, path: &str, entries: Vec<StorageDirEntry>) {
        if self.dirs.len() > 4096 {
            let now = Instant::now();
            self.dirs.retain(|_, v| v.expires_at > now);
        }
        let now = Instant::now();
        let norm_parent = path.trim_matches('/');
        for entry in &entries {
            let child_path = if norm_parent.is_empty() {
                entry.name.clone()
            } else {
                format!("{norm_parent}/{}", entry.name)
            };
            self.attrs.insert(
                Self::key(share, &child_path),
                CachedAttr {
                    attr: Some(entry.attr.clone()),
                    expires_at: now + ATTR_TTL,
                },
            );
        }
        self.dirs.insert(
            Self::key(share, norm_parent),
            CachedDir {
                entries,
                expires_at: now + DIR_TTL,
            },
        );
    }

    fn get_block(&mut self, share: &str, path: &str, block_idx: u64) -> Option<(Arc<Vec<u8>>, bool)> {
        let now = Instant::now();
        let (sk, pk) = Self::key(share, path);
        let key = (sk, pk, block_idx);
        let entry = self.blocks.get_mut(&key)?;
        if now > entry.expires_at {
            if let Some(removed) = self.blocks.remove(&key) {
                self.block_bytes_total = self.block_bytes_total.saturating_sub(removed.data.len());
            }
            return None;
        }
        entry.last_used = now;
        Some((entry.data.clone(), entry.eof))
    }

    fn put_block(&mut self, share: &str, path: &str, block_idx: u64, data: Vec<u8>, eof: bool) {
        if data.len() > READ_CACHE_BUDGET_BYTES {
            return;
        }
        let now = Instant::now();
        let (sk, pk) = Self::key(share, path);
        let key = (sk, pk, block_idx);
        if let Some(old) = self.blocks.remove(&key) {
            self.block_bytes_total = self.block_bytes_total.saturating_sub(old.data.len());
        }
        while self.block_bytes_total + data.len() > READ_CACHE_BUDGET_BYTES {
            let oldest_key = self
                .blocks
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone());
            let Some(k) = oldest_key else {
                break;
            };
            if let Some(removed) = self.blocks.remove(&k) {
                self.block_bytes_total = self.block_bytes_total.saturating_sub(removed.data.len());
            }
        }
        self.block_bytes_total += data.len();
        self.blocks.insert(
            key,
            CachedBlock {
                data: Arc::new(data),
                eof,
                last_used: now,
                expires_at: now + ATTR_TTL,
            },
        );
    }

    fn invalidate(&mut self, share: &str, path: &str) {
        let share_key = share.to_ascii_lowercase();
        let norm = path.trim_matches('/').to_ascii_lowercase();
        let key = (share_key.clone(), norm.clone());
        self.attrs.remove(&key);
        self.dirs.remove(&key);
        let mut removed_bytes = 0usize;
        self.blocks.retain(|(s, p, _), v| {
            if s == &share_key && p == &norm {
                removed_bytes += v.data.len();
                false
            } else {
                true
            }
        });
        self.block_bytes_total = self.block_bytes_total.saturating_sub(removed_bytes);

        // Invalidate parent directory listing so newly added/removed files appear immediately.
        let parent = parent_path(&norm).to_string();
        let parent_key = (share_key.clone(), parent);
        self.dirs.remove(&parent_key);
        self.attrs.remove(&parent_key);

        // If a directory was removed/renamed, drop cached descendants as well.
        if !norm.is_empty() {
            let prefix = format!("{norm}/");
            self.attrs
                .retain(|(s, p), _| !(s == &share_key && p.starts_with(&prefix)));
            self.dirs
                .retain(|(s, p), _| !(s == &share_key && p.starts_with(&prefix)));
            let mut desc_removed_bytes = 0usize;
            self.blocks.retain(|(s, p, _), v| {
                if s == &share_key && p.starts_with(&prefix) {
                    desc_removed_bytes += v.data.len();
                    false
                } else {
                    true
                }
            });
            self.block_bytes_total = self.block_bytes_total.saturating_sub(desc_removed_bytes);
        }
    }

    fn clear(&mut self) {
        self.attrs.clear();
        self.dirs.clear();
        self.blocks.clear();
        self.block_bytes_total = 0;
    }
}

struct PeerSessionHandle {
    session_id: u64,
    channel: InputChannel,
    verified: bool,
}

struct ConnectedPeer {
    peer_name: String,
    sessions: Vec<PeerSessionHandle>,
    shares: Vec<ShareInfo>,
    status: PeerStorageStatus,
    error: Option<String>,
    last_synced_ms: Option<u64>,
    disconnected_at: Option<Instant>,
    cache: PeerCache,
}

impl ConnectedPeer {
    fn active_session(&self) -> Option<(u64, InputChannel)> {
        self.sessions
            .iter()
            .rev()
            .find(|s| s.verified && !s.channel.is_closed())
            .or_else(|| self.sessions.iter().rev().find(|s| !s.channel.is_closed()))
            .or_else(|| self.sessions.last())
            .map(|s| (s.session_id, s.channel.clone()))
    }

    fn active_channel(&self) -> Option<InputChannel> {
        self.active_session().map(|(_, ch)| ch)
    }

    fn has_live_session(&self) -> bool {
        self.sessions.iter().any(|s| !s.channel.is_closed())
    }

    fn has_verified_session(&self) -> bool {
        self.sessions.iter().any(|s| s.verified && !s.channel.is_closed())
    }
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct PrefetchGuard {
    inflight: Arc<Mutex<HashSet<(String, String, String, u64)>>>,
    key: (String, String, String, u64),
}

impl Drop for PrefetchGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inflight.lock() {
            guard.remove(&self.key);
        }
    }
}

#[derive(Clone, Default)]
pub struct StorageMesh {
    peers: Arc<RwLock<HashMap<String, ConnectedPeer>>>,
    reconnect_notify: Arc<Notify>,
    prefetch_inflight: Arc<Mutex<HashSet<(String, String, String, u64)>>>,
}

enum ResolvedPath<'a> {
    Root,
    Peer(&'a str),
    Share {
        peer: &'a str,
        share: &'a str,
        rel: &'a str,
    },
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn rpc_list_shares_with_timeout(channel: &InputChannel) -> Result<Vec<ShareInfo>, String> {
    match tokio::time::timeout(
        STORAGE_SYNC_TIMEOUT,
        channel.storage_rpc(&StorageRequest::ListShares),
    )
    .await
    {
        Ok(Ok(StorageResponse::Shares(list))) => Ok(list),
        Ok(Ok(StorageResponse::Err { message, .. })) => Err(message),
        Ok(Ok(_)) => Err("unexpected response to ListShares".into()),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err("timed out waiting for peer storage service".into()),
    }
}

impl StorageMesh {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach an established peer session (e.g. Hub connection). If `shares` is non-empty,
    /// the session is marked verified immediately; otherwise a background sync with retries
    /// probes `ListShares` over QUIC and records Ready or Error state without clobbering
    /// an already-verified session for the same peer.
    pub fn attach_peer(&self, peer_name: String, channel: InputChannel, shares: Vec<ShareInfo>) -> u64 {
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let clean = sanitize_segment(&peer_name);
        let key = clean.to_ascii_lowercase();
        let has_initial = !shares.is_empty();
        info!(
            "storage mesh attached peer '{}' (session {session_id}) with {} initial share(s)",
            clean,
            shares.len()
        );

        {
            let mut guard = self.peers.write().unwrap();
            let entry = guard.entry(key.clone()).or_insert_with(|| ConnectedPeer {
                peer_name: clean.clone(),
                sessions: Vec::new(),
                shares: Vec::new(),
                status: PeerStorageStatus::Syncing,
                error: None,
                last_synced_ms: None,
                disconnected_at: None,
                cache: PeerCache::default(),
            });
            entry.peer_name = clean.clone();
            entry.disconnected_at = None;
            entry.sessions.push(PeerSessionHandle {
                session_id,
                channel: channel.clone(),
                verified: has_initial,
            });
            if has_initial {
                entry.shares = shares;
                entry.status = PeerStorageStatus::Ready;
                entry.error = None;
                entry.last_synced_ms = Some(now_unix_ms());
                entry.cache.clear();
            } else if !entry.has_verified_session() {
                entry.status = PeerStorageStatus::Syncing;
                entry.error = None;
            }
        }
        self.reconnect_notify.notify_waiters();

        if !has_initial && tokio::runtime::Handle::try_current().is_ok() {
            let mesh = self.clone();
            tokio::spawn(async move {
                mesh.sync_attached_session(&clean, session_id, channel).await;
            });
        }
        session_id
    }

    /// Probe an incoming session before attaching it to `StorageMesh`.
    /// Auxiliary connections (screen viewer, window picker, one-shot file transfer) do not run
    /// `StorageHost::serve_peer` and will fail this probe, preventing them from hijacking or
    /// polluting the peer's storage entry.
    pub async fn probe_and_attach_peer(
        &self,
        peer_name: String,
        channel: InputChannel,
        initial_shares: Option<Vec<ShareInfo>>,
    ) -> Result<u64, String> {
        let list = match rpc_list_shares_with_timeout(&channel).await {
            Ok(list) => list,
            Err(err) => {
                if let Some(shares) = initial_shares {
                    // Fallback if control-channel ShareList already arrived, though RPC probe failed.
                    warn!(
                        "storage RPC probe failed for incoming peer '{peer_name}' ({err}); keeping control-channel share list"
                    );
                    let sid = self.attach_peer(peer_name.clone(), channel, shares);
                    self.set_peer_error(
                        &peer_name,
                        format!("Storage RPC unreachable ({err})"),
                    );
                    return Ok(sid);
                }
                debug!(
                    "ignoring non-storage incoming session from '{peer_name}' (probe failed: {err})"
                );
                return Err(err);
            }
        };

        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let clean = sanitize_segment(&peer_name);
        let key = clean.to_ascii_lowercase();
        info!(
            "storage mesh verified incoming peer '{}' (session {session_id}) with {} share(s)",
            clean,
            list.len()
        );

        {
            let mut guard = self.peers.write().unwrap();
            let entry = guard.entry(key).or_insert_with(|| ConnectedPeer {
                peer_name: clean.clone(),
                sessions: Vec::new(),
                shares: Vec::new(),
                status: PeerStorageStatus::Ready,
                error: None,
                last_synced_ms: None,
                disconnected_at: None,
                cache: PeerCache::default(),
            });
            entry.peer_name = clean;
            entry.disconnected_at = None;
            entry.sessions.push(PeerSessionHandle {
                session_id,
                channel,
                verified: true,
            });
            entry.shares = list;
            entry.status = PeerStorageStatus::Ready;
            entry.error = None;
            entry.last_synced_ms = Some(now_unix_ms());
            entry.cache.clear();
        }
        self.reconnect_notify.notify_waiters();
        Ok(session_id)
    }

    async fn sync_attached_session(&self, peer_name: &str, session_id: u64, channel: InputChannel) {
        let backoffs = [
            Duration::from_millis(0),
            Duration::from_millis(400),
            Duration::from_millis(1000),
        ];
        let mut last_err = String::new();
        for delay in backoffs {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            // Stop retrying if the session was already detached.
            if !self.has_session(peer_name, session_id) {
                return;
            }
            match rpc_list_shares_with_timeout(&channel).await {
                Ok(list) => {
                    self.mark_session_synced(peer_name, session_id, list);
                    return;
                }
                Err(err) => {
                    warn!(
                        "storage ListShares sync attempt failed for '{peer_name}' (session {session_id}): {err}"
                    );
                    last_err = err;
                }
            }
        }

        // All sync attempts failed.
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        let mut guard = self.peers.write().unwrap();
        if let Some(peer) = guard.get_mut(&key) {
            if peer.sessions.iter().any(|s| s.session_id != session_id && s.verified) {
                // Another verified session exists for this peer; drop the broken one quietly.
                peer.sessions.retain(|s| s.session_id != session_id);
                info!(
                    "dropped unverified session {session_id} for '{peer_name}' (healthy session remains)"
                );
            } else if peer.sessions.iter().any(|s| s.session_id == session_id) {
                peer.status = PeerStorageStatus::Error;
                peer.error = Some(format!("Failed to sync shared folders: {last_err}"));
            }
        }
    }

    fn has_session(&self, peer_name: &str, session_id: u64) -> bool {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        self.peers
            .read()
            .unwrap()
            .get(&key)
            .is_some_and(|p| p.sessions.iter().any(|s| s.session_id == session_id))
    }

    fn mark_session_synced(&self, peer_name: &str, session_id: u64, shares: Vec<ShareInfo>) {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        let updated = {
            let mut guard = self.peers.write().unwrap();
            if let Some(peer) = guard.get_mut(&key) {
                if let Some(sess) = peer.sessions.iter_mut().find(|s| s.session_id == session_id) {
                    sess.verified = true;
                } else {
                    return;
                }
                info!(
                    "storage mesh synced '{}' (session {session_id}): {} share(s)",
                    peer.peer_name,
                    shares.len()
                );
                peer.shares = shares;
                peer.status = PeerStorageStatus::Ready;
                peer.error = None;
                peer.disconnected_at = None;
                peer.last_synced_ms = Some(now_unix_ms());
                peer.cache.clear();
                true
            } else {
                false
            }
        };
        if updated {
            self.reconnect_notify.notify_waiters();
        }
    }

    fn set_peer_error(&self, peer_name: &str, msg: String) {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        if let Some(peer) = self.peers.write().unwrap().get_mut(&key) {
            peer.status = PeerStorageStatus::Error;
            peer.error = Some(msg);
        }
    }

    pub fn update_peer_shares(&self, peer_name: &str, shares: Vec<ShareInfo>) {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        let updated = {
            let mut guard = self.peers.write().unwrap();
            if let Some(peer) = guard.get_mut(&key) {
                if let Some(last) = peer.sessions.last_mut() {
                    last.verified = true;
                }
                peer.shares = shares;
                peer.status = PeerStorageStatus::Ready;
                peer.error = None;
                peer.disconnected_at = None;
                peer.last_synced_ms = Some(now_unix_ms());
                peer.cache.clear();
                true
            } else {
                false
            }
        };
        if updated {
            self.reconnect_notify.notify_waiters();
        }
    }

    pub fn update_peer_shares_for_session(
        &self,
        peer_name: &str,
        session_id: u64,
        shares: Vec<ShareInfo>,
    ) {
        self.mark_session_synced(peer_name, session_id, shares);
    }

    pub fn apply_event(&self, peer_name: &str, event: StorageEvent) {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        let mut guard = self.peers.write().unwrap();
        let Some(peer) = guard.get_mut(&key) else {
            return;
        };
        match event {
            StorageEvent::SharesUpdated(shares) => {
                debug!("peer '{}' updated shares ({} total)", peer.peer_name, shares.len());
                peer.shares = shares;
                peer.status = PeerStorageStatus::Ready;
                peer.error = None;
                peer.last_synced_ms = Some(now_unix_ms());
                peer.cache.clear();
            }
            StorageEvent::Invalidated { share, path } => {
                peer.cache.invalidate(&share.to_ascii_lowercase(), &path);
            }
        }
    }

    pub fn detach_peer(&self, peer_name: &str) {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        if let Some(removed) = self.peers.write().unwrap().remove(&key) {
            info!("storage mesh detached peer '{}'", removed.peer_name);
        }
    }

    pub fn detach_peer_session(&self, peer_name: &str, session_id: u64) {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        let should_notify = {
            let mut guard = self.peers.write().unwrap();
            let should_remove = if let Some(peer) = guard.get_mut(&key) {
                let before = peer.sessions.len();
                peer.sessions.retain(|s| s.session_id != session_id);
                if peer.sessions.len() != before {
                    info!(
                        "storage mesh detached session {session_id} for '{}' ({} session(s) remaining)",
                        peer.peer_name,
                        peer.sessions.len()
                    );
                }
                peer.sessions.is_empty()
            } else {
                false
            };
            if should_remove {
                guard.remove(&key);
                true
            } else {
                false
            }
        };
        if should_notify {
            self.reconnect_notify.notify_waiters();
        }
    }

    pub fn mark_session_disconnected(&self, peer_name: &str, session_id: u64) {
        self.mark_session_disconnected_with_grace(peer_name, session_id, DISCONNECT_GRACE_PERIOD);
    }

    pub fn mark_session_disconnected_with_grace(
        &self,
        peer_name: &str,
        session_id: u64,
        grace: Duration,
    ) {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        let mut start_grace_timer = false;
        let mut removed = false;
        {
            let mut guard = self.peers.write().unwrap();
            let action = if let Some(peer) = guard.get_mut(&key) {
                let before = peer.sessions.len();
                peer.sessions.retain(|s| s.session_id != session_id);
                if peer.sessions.len() != before {
                    info!(
                        "storage mesh session {session_id} interrupted for '{}' ({} session(s) remaining)",
                        peer.peer_name,
                        peer.sessions.len()
                    );
                }
                if peer.has_live_session() {
                    peer.disconnected_at = None;
                    if peer.has_verified_session() {
                        peer.status = PeerStorageStatus::Ready;
                        peer.error = None;
                    }
                    0
                } else if peer.shares.is_empty() {
                    1
                } else {
                    if peer.disconnected_at.is_none() {
                        peer.disconnected_at = Some(Instant::now());
                    }
                    peer.status = PeerStorageStatus::Reconnecting;
                    peer.error = Some("Connection interrupted — reconnecting...".into());
                    2
                }
            } else {
                0
            };

            if action == 1 {
                guard.remove(&key);
                removed = true;
            } else if action == 2 {
                start_grace_timer = true;
            }
        }

        if removed {
            self.reconnect_notify.notify_waiters();
        } else if start_grace_timer && tokio::runtime::Handle::try_current().is_ok() {
            let mesh = self.clone();
            let key_clone = key.clone();
            tokio::spawn(async move {
                tokio::time::sleep(grace).await;
                let removed_after_grace = {
                    let mut guard = mesh.peers.write().unwrap();
                    let expired = guard.get(&key_clone).is_some_and(|peer| {
                        !peer.has_live_session()
                            && peer
                                .disconnected_at
                                .is_some_and(|t| t.elapsed() >= grace)
                    });
                    if expired {
                        if let Some(p) = guard.remove(&key_clone) {
                            info!(
                                "storage mesh grace period expired for '{}' — detaching",
                                p.peer_name
                            );
                        }
                        true
                    } else {
                        false
                    }
                };
                if removed_after_grace {
                    mesh.reconnect_notify.notify_waiters();
                }
            });
        }
    }

    pub fn list_remote_peers(&self) -> Vec<RemotePeerShares> {
        let guard = self.peers.read().unwrap();
        let mut out: Vec<_> = guard
            .values()
            .map(|p| RemotePeerShares {
                peer_name: p.peer_name.clone(),
                shares: p.shares.clone(),
                status: p.status,
                error: p.error.clone(),
                last_synced_ms: p.last_synced_ms,
            })
            .collect();
        out.sort_by(|a, b| a.peer_name.cmp(&b.peer_name));
        out
    }

    /// Actively re-query `ListShares` over QUIC for a single connected peer.
    pub async fn refresh_peer(&self, peer_name: &str) -> Result<Vec<ShareInfo>, VfsError> {
        let ch = self.peer_channel(peer_name)?;
        match rpc_list_shares_with_timeout(&ch).await {
            Ok(list) => {
                self.update_peer_shares(peer_name, list.clone());
                Ok(list)
            }
            Err(err) => {
                self.set_peer_error(peer_name, format!("Refresh failed: {err}"));
                Err(VfsError::Io(err))
            }
        }
    }

    /// Actively refresh shares from every connected peer.
    pub async fn refresh_all_peers(&self) -> Vec<RemotePeerShares> {
        let names: Vec<String> = self
            .peers
            .read()
            .unwrap()
            .values()
            .map(|p| p.peer_name.clone())
            .collect();
        for name in names {
            let _ = self.refresh_peer(&name).await;
        }
        self.list_remote_peers()
    }

    /// Verify live end-to-end access to a specific remote share before opening it in Finder/Explorer.
    pub async fn verify_share_access(&self, peer_name: &str, share_id: &str) -> Result<(), VfsError> {
        let resp = self
            .rpc(
                peer_name,
                StorageRequest::ReadDir {
                    share: share_id.to_string(),
                    path: String::new(),
                },
            )
            .await?;
        match resp {
            StorageResponse::DirEntries(entries) => {
                let peer_key = sanitize_segment(peer_name).to_ascii_lowercase();
                if let Some(p) = self.peers.write().unwrap().get_mut(&peer_key) {
                    p.cache.put_dir(&share_id.to_ascii_lowercase(), "", entries);
                    p.status = PeerStorageStatus::Ready;
                    p.error = None;
                    p.last_synced_ms = Some(now_unix_ms());
                }
                Ok(())
            }
            StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
            _ => Err(VfsError::Io("unexpected response verifying share access".into())),
        }
    }

    fn peer_channel(&self, peer_name: &str) -> Result<InputChannel, VfsError> {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        self.peers
            .read()
            .unwrap()
            .get(&key)
            .and_then(|p| p.active_channel())
            .ok_or_else(|| VfsError::NotFound(format!("peer '{peer_name}' is offline")))
    }

    async fn wait_for_channel(&self, peer_name: &str) -> Result<(u64, InputChannel), VfsError> {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        let deadline = Instant::now() + RPC_RECONNECT_WAIT;
        loop {
            let notified = self.reconnect_notify.notified();
            {
                let guard = self.peers.read().unwrap();
                let Some(peer) = guard.get(&key) else {
                    return Err(VfsError::NotFound(format!("peer '{peer_name}' is offline")));
                };
                if let Some((sid, ch)) = peer.active_session()
                    && !ch.is_closed()
                {
                    return Ok((sid, ch));
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(VfsError::Io(format!(
                    "peer '{peer_name}' reconnecting timed out after {}s",
                    RPC_RECONNECT_WAIT.as_secs()
                )));
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return Err(VfsError::Io(format!(
                    "peer '{peer_name}' reconnecting timed out after {}s",
                    RPC_RECONNECT_WAIT.as_secs()
                )));
            }
        }
    }

    async fn rpc(&self, peer_name: &str, req: StorageRequest) -> Result<StorageResponse, VfsError> {
        let mut last_err = String::new();
        for attempt in 0..2 {
            let (sid, ch) = self.wait_for_channel(peer_name).await?;
            match tokio::time::timeout(STORAGE_RPC_TIMEOUT, ch.storage_rpc(&req)).await {
                Ok(Ok(resp)) => return Ok(resp),
                Ok(Err(e)) => {
                    last_err = format!("Storage RPC error: {e}");
                    if ch.is_closed() {
                        self.mark_session_disconnected(peer_name, sid);
                    }
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        continue;
                    }
                }
                Err(_) => {
                    last_err = format!(
                        "Storage request to '{peer_name}' timed out after {}s",
                        STORAGE_RPC_TIMEOUT.as_secs()
                    );
                    warn!("{last_err}");
                    if ch.is_closed() {
                        self.mark_session_disconnected(peer_name, sid);
                    }
                    if attempt == 0 {
                        continue;
                    }
                }
            }
        }
        self.set_peer_error(peer_name, last_err.clone());
        Err(VfsError::Io(last_err))
    }

    pub async fn stat(&self, path: &str) -> Result<StorageAttr, VfsError> {
        let clean = path.trim_matches('/');
        if is_virtual_os_noise(clean) {
            return Err(VfsError::NotFound(clean.to_string()));
        }
        match parse_mesh_path(clean) {
            ResolvedPath::Root => Ok(virtual_dir_attr()),
            ResolvedPath::Peer(peer) => {
                let key = peer.to_ascii_lowercase();
                let exists = self.peers.read().unwrap().contains_key(&key);
                if exists {
                    Ok(virtual_dir_attr())
                } else {
                    Err(VfsError::NotFound(peer.to_string()))
                }
            }
            ResolvedPath::Share { peer, share, rel } => {
                let peer_key = peer.to_ascii_lowercase();
                let share_key = share.to_ascii_lowercase();
                if rel.is_empty() {
                    let guard = self.peers.read().unwrap();
                    let Some(p) = guard.get(&peer_key) else {
                        return Err(VfsError::NotFound(peer.to_string()));
                    };
                    if let Some(s) = p
                        .shares
                        .iter()
                        .find(|s| s.id.eq_ignore_ascii_case(share) || s.name.eq_ignore_ascii_case(share))
                    {
                        let mut attr = virtual_dir_attr();
                        attr.readonly = s.read_only;
                        return Ok(attr);
                    }
                    return Err(VfsError::NotFound(share.to_string()));
                }

                if let Some(cached) = self
                    .peers
                    .read()
                    .unwrap()
                    .get(&peer_key)
                    .and_then(|p| p.cache.get_attr(&share_key, rel))
                {
                    return cached.ok_or_else(|| VfsError::NotFound(clean.to_string()));
                }

                let resp = self
                    .rpc(
                        peer,
                        StorageRequest::Stat {
                            share: share.to_string(),
                            path: rel.to_string(),
                        },
                    )
                    .await?;
                match resp {
                    StorageResponse::Attr(attr) => {
                        if let Some(p) = self.peers.write().unwrap().get_mut(&peer_key) {
                            p.cache.put_attr(&share_key, rel, Some(attr.clone()));
                        }
                        Ok(attr)
                    }
                    StorageResponse::Err {
                        code: StorageErrorCode::NotFound,
                        message,
                    } => {
                        if let Some(p) = self.peers.write().unwrap().get_mut(&peer_key) {
                            p.cache.put_attr(&share_key, rel, None);
                        }
                        Err(VfsError::NotFound(message))
                    }
                    StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
                    _ => Err(VfsError::Io("unexpected stat response".into())),
                }
            }
        }
    }

    pub async fn readdir(&self, path: &str) -> Result<Vec<StorageDirEntry>, VfsError> {
        let clean = path.trim_matches('/');
        match parse_mesh_path(clean) {
            ResolvedPath::Root => {
                let guard = self.peers.read().unwrap();
                let mut entries: Vec<_> = guard
                    .values()
                    .map(|p| StorageDirEntry {
                        name: p.peer_name.clone(),
                        attr: virtual_dir_attr(),
                    })
                    .collect();
                entries.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(entries)
            }
            ResolvedPath::Peer(peer) => {
                let key = peer.to_ascii_lowercase();
                let guard = self.peers.read().unwrap();
                let Some(p) = guard.get(&key) else {
                    return Err(VfsError::NotFound(peer.to_string()));
                };
                let mut entries: Vec<_> = p
                    .shares
                    .iter()
                    .map(|s| {
                        let mut attr = virtual_dir_attr();
                        attr.readonly = s.read_only;
                        StorageDirEntry {
                            name: s.id.clone(),
                            attr,
                        }
                    })
                    .collect();
                entries.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(entries)
            }
            ResolvedPath::Share { peer, share, rel } => {
                let peer_key = peer.to_ascii_lowercase();
                let share_key = share.to_ascii_lowercase();
                if let Some(cached) = self
                    .peers
                    .read()
                    .unwrap()
                    .get(&peer_key)
                    .and_then(|p| p.cache.get_dir(&share_key, rel))
                {
                    return Ok(cached);
                }

                let resp = self
                    .rpc(
                        peer,
                        StorageRequest::ReadDir {
                            share: share.to_string(),
                            path: rel.to_string(),
                        },
                    )
                    .await?;
                match resp {
                    StorageResponse::DirEntries(entries) => {
                        if let Some(p) = self.peers.write().unwrap().get_mut(&peer_key) {
                            p.cache.put_dir(&share_key, rel, entries.clone());
                        }
                        Ok(entries)
                    }
                    StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
                    _ => Err(VfsError::Io("unexpected readdir response".into())),
                }
            }
        }
    }

    fn maybe_prefetch_block(&self, peer: &str, share: &str, rel: &str, block_idx: u64) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let peer_key = peer.to_ascii_lowercase();
        let share_key = share.to_ascii_lowercase();
        let rel_key = rel.trim_matches('/').to_ascii_lowercase();
        let already_cached = self
            .peers
            .write()
            .unwrap()
            .get_mut(&peer_key)
            .and_then(|p| p.cache.get_block(&share_key, rel, block_idx))
            .is_some();
        if already_cached {
            return;
        }
        let inflight_key = (peer_key.clone(), share_key.clone(), rel_key, block_idx);
        {
            let mut guard = self.prefetch_inflight.lock().unwrap();
            if !guard.insert(inflight_key.clone()) {
                return;
            }
        }
        let mesh = self.clone();
        let peer_owned = peer.to_string();
        let share_owned = share.to_string();
        let rel_owned = rel.to_string();
        let inflight = self.prefetch_inflight.clone();
        tokio::spawn(async move {
            let _guard = PrefetchGuard {
                inflight,
                key: inflight_key,
            };
            let req = StorageRequest::Read {
                share: share_owned,
                path: rel_owned.clone(),
                offset: block_idx * READ_BLOCK_SIZE,
                len: READ_BLOCK_SIZE as u32,
            };
            if let Ok(StorageResponse::Data { data, eof }) = mesh.rpc(&peer_owned, req).await
                && let Some(p) = mesh.peers.write().unwrap().get_mut(&peer_key)
            {
                p.cache.put_block(&share_key, &rel_owned, block_idx, data, eof);
            }
        });
    }

    pub async fn read(&self, path: &str, offset: u64, len: u32) -> Result<(Vec<u8>, bool), VfsError> {
        let clean = path.trim_matches('/');
        let ResolvedPath::Share { peer, share, rel } = parse_mesh_path(clean) else {
            return Err(VfsError::IsDirectory(clean.to_string()));
        };
        if rel.is_empty() {
            return Err(VfsError::IsDirectory(clean.to_string()));
        }

        let peer_key = peer.to_ascii_lowercase();
        let share_key = share.to_ascii_lowercase();
        let block_idx = offset / READ_BLOCK_SIZE;
        let block_off = (offset % READ_BLOCK_SIZE) as usize;

        let cached = self
            .peers
            .write()
            .unwrap()
            .get_mut(&peer_key)
            .and_then(|p| p.cache.get_block(&share_key, rel, block_idx));
        if let Some((block, block_eof)) = cached {
            if block_off >= block.len() {
                return Ok((Vec::new(), block_eof));
            }
            let slice_end = block_off.saturating_add(len as usize).min(block.len());
            let eof = block_eof && slice_end >= block.len();
            if !block_eof && slice_end == block.len() {
                self.maybe_prefetch_block(peer, share, rel, block_idx + 1);
            }
            return Ok((block[block_off..slice_end].to_vec(), eof));
        }

        let resp = self
            .rpc(
                peer,
                StorageRequest::Read {
                    share: share.to_string(),
                    path: rel.to_string(),
                    offset: block_idx * READ_BLOCK_SIZE,
                    len: READ_BLOCK_SIZE as u32,
                },
            )
            .await?;
        match resp {
            StorageResponse::Data { data, eof: block_eof } => {
                if let Some(p) = self.peers.write().unwrap().get_mut(&peer_key) {
                    p.cache
                        .put_block(&share_key, rel, block_idx, data.clone(), block_eof);
                }
                if !block_eof && block_idx > 0 {
                    self.maybe_prefetch_block(peer, share, rel, block_idx + 1);
                }
                if block_off >= data.len() {
                    return Ok((Vec::new(), block_eof));
                }
                let slice_end = block_off.saturating_add(len as usize).min(data.len());
                let eof = block_eof && slice_end >= data.len();
                Ok((data[block_off..slice_end].to_vec(), eof))
            }
            StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
            _ => Err(VfsError::Io("unexpected read response".into())),
        }
    }

    pub async fn read_all(&self, path: &str) -> Result<Vec<u8>, VfsError> {
        let mut out = Vec::new();
        let mut offset = 0u64;
        loop {
            let (chunk, eof) = self.read(path, offset, STORAGE_MAX_CHUNK_BYTES).await?;
            offset += chunk.len() as u64;
            out.extend_from_slice(&chunk);
            if eof || chunk.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn write(
        &self,
        path: &str,
        offset: u64,
        data: &[u8],
        truncate: bool,
    ) -> Result<(u32, StorageAttr), VfsError> {
        let clean = path.trim_matches('/');
        let ResolvedPath::Share { peer, share, rel } = parse_mesh_path(clean) else {
            return Err(VfsError::ReadOnly("cannot write at mesh root".into()));
        };
        if rel.is_empty() {
            return Err(VfsError::IsDirectory(clean.to_string()));
        }

        let mut total_written = 0u32;
        let mut cur_offset = offset;
        let mut last_attr = None;
        let mut first = true;

        if data.is_empty() {
            let resp = self
                .rpc(
                    peer,
                    StorageRequest::Write {
                        share: share.to_string(),
                        path: rel.to_string(),
                        offset: cur_offset,
                        data: Vec::new(),
                        truncate,
                    },
                )
                .await?;
            match resp {
                StorageResponse::Written { bytes, attr } => {
                    total_written = bytes;
                    last_attr = Some(attr);
                }
                StorageResponse::Err { code, message } => {
                    return Err(VfsError::from_code(code, message));
                }
                _ => return Err(VfsError::Io("unexpected write response".into())),
            }
        } else {
            for chunk in data.chunks(STORAGE_MAX_CHUNK_BYTES as usize) {
                let resp = self
                    .rpc(
                        peer,
                        StorageRequest::Write {
                            share: share.to_string(),
                            path: rel.to_string(),
                            offset: cur_offset,
                            data: chunk.to_vec(),
                            truncate: first && truncate,
                        },
                    )
                    .await?;
                first = false;
                match resp {
                    StorageResponse::Written { bytes, attr } => {
                        total_written = total_written.saturating_add(bytes);
                        cur_offset = cur_offset.saturating_add(bytes as u64);
                        last_attr = Some(attr);
                    }
                    StorageResponse::Err { code, message } => {
                        return Err(VfsError::from_code(code, message));
                    }
                    _ => return Err(VfsError::Io("unexpected write response".into())),
                }
            }
        }

        if let Some(p) = self.peers.write().unwrap().get_mut(&peer.to_ascii_lowercase()) {
            let sk = share.to_ascii_lowercase();
            p.cache.invalidate(&sk, rel);
            if let Some(attr) = &last_attr {
                p.cache.put_attr(&sk, rel, Some(attr.clone()));
            }
        }
        Ok((
            total_written,
            last_attr.unwrap_or_else(virtual_dir_attr),
        ))
    }

    pub async fn create_file(&self, path: &str, truncate: bool) -> Result<StorageAttr, VfsError> {
        let clean = path.trim_matches('/');
        let ResolvedPath::Share { peer, share, rel } = parse_mesh_path(clean) else {
            return Err(VfsError::ReadOnly("cannot create files at mesh root".into()));
        };
        let resp = self
            .rpc(
                peer,
                StorageRequest::CreateFile {
                    share: share.to_string(),
                    path: rel.to_string(),
                    truncate,
                },
            )
            .await?;
        match resp {
            StorageResponse::Attr(attr) => {
                if let Some(p) = self.peers.write().unwrap().get_mut(&peer.to_ascii_lowercase()) {
                    let sk = share.to_ascii_lowercase();
                    p.cache.invalidate(&sk, rel);
                    p.cache.put_attr(&sk, rel, Some(attr.clone()));
                }
                Ok(attr)
            }
            StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
            _ => Err(VfsError::Io("unexpected create response".into())),
        }
    }

    pub async fn mkdir(&self, path: &str) -> Result<StorageAttr, VfsError> {
        let clean = path.trim_matches('/');
        let ResolvedPath::Share { peer, share, rel } = parse_mesh_path(clean) else {
            return Err(VfsError::ReadOnly("cannot create folders at mesh root".into()));
        };
        let resp = self
            .rpc(
                peer,
                StorageRequest::MkDir {
                    share: share.to_string(),
                    path: rel.to_string(),
                },
            )
            .await?;
        match resp {
            StorageResponse::Attr(attr) => {
                if let Some(p) = self.peers.write().unwrap().get_mut(&peer.to_ascii_lowercase()) {
                    let sk = share.to_ascii_lowercase();
                    p.cache.invalidate(&sk, rel);
                    p.cache.put_attr(&sk, rel, Some(attr.clone()));
                }
                Ok(attr)
            }
            StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
            _ => Err(VfsError::Io("unexpected mkdir response".into())),
        }
    }

    pub async fn remove(&self, path: &str, recursive: bool) -> Result<(), VfsError> {
        let clean = path.trim_matches('/');
        let ResolvedPath::Share { peer, share, rel } = parse_mesh_path(clean) else {
            return Err(VfsError::ReadOnly("cannot remove mesh root or peer".into()));
        };
        let resp = self
            .rpc(
                peer,
                StorageRequest::Remove {
                    share: share.to_string(),
                    path: rel.to_string(),
                    recursive,
                },
            )
            .await?;
        match resp {
            StorageResponse::Ok => {
                if let Some(p) = self.peers.write().unwrap().get_mut(&peer.to_ascii_lowercase()) {
                    p.cache.invalidate(&share.to_ascii_lowercase(), rel);
                }
                Ok(())
            }
            StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
            _ => Err(VfsError::Io("unexpected remove response".into())),
        }
    }

    pub async fn rename(&self, from: &str, to: &str, overwrite: bool) -> Result<(), VfsError> {
        let from_clean = from.trim_matches('/');
        let to_clean = to.trim_matches('/');
        let (
            ResolvedPath::Share {
                peer: p1,
                share: s1,
                rel: r1,
            },
            ResolvedPath::Share {
                peer: p2,
                share: s2,
                rel: r2,
            },
        ) = (parse_mesh_path(from_clean), parse_mesh_path(to_clean))
        else {
            return Err(VfsError::ReadOnly("cannot rename mesh root or peer".into()));
        };
        if !p1.eq_ignore_ascii_case(p2) || !s1.eq_ignore_ascii_case(s2) {
            return Err(VfsError::PermissionDenied(
                "cross-share rename is not supported directly".into(),
            ));
        }
        let resp = self
            .rpc(
                p1,
                StorageRequest::Rename {
                    share: s1.to_string(),
                    from: r1.to_string(),
                    to: r2.to_string(),
                    overwrite,
                },
            )
            .await?;
        match resp {
            StorageResponse::Ok => {
                if let Some(p) = self.peers.write().unwrap().get_mut(&p1.to_ascii_lowercase()) {
                    let sk = s1.to_ascii_lowercase();
                    p.cache.invalidate(&sk, r1);
                    p.cache.invalidate(&sk, r2);
                }
                Ok(())
            }
            StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
            _ => Err(VfsError::Io("unexpected rename response".into())),
        }
    }

    pub async fn truncate(&self, path: &str, size: u64) -> Result<StorageAttr, VfsError> {
        let clean = path.trim_matches('/');
        let ResolvedPath::Share { peer, share, rel } = parse_mesh_path(clean) else {
            return Err(VfsError::ReadOnly("cannot truncate mesh root".into()));
        };
        let resp = self
            .rpc(
                peer,
                StorageRequest::Truncate {
                    share: share.to_string(),
                    path: rel.to_string(),
                    size,
                },
            )
            .await?;
        match resp {
            StorageResponse::Attr(attr) => {
                if let Some(p) = self.peers.write().unwrap().get_mut(&peer.to_ascii_lowercase()) {
                    let sk = share.to_ascii_lowercase();
                    p.cache.invalidate(&sk, rel);
                    p.cache.put_attr(&sk, rel, Some(attr.clone()));
                }
                Ok(attr)
            }
            StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
            _ => Err(VfsError::Io("unexpected truncate response".into())),
        }
    }

    pub async fn set_modified(&self, path: &str, modified_ms: u64) -> Result<StorageAttr, VfsError> {
        let clean = path.trim_matches('/');
        let ResolvedPath::Share { peer, share, rel } = parse_mesh_path(clean) else {
            return Ok(virtual_dir_attr());
        };
        let resp = self
            .rpc(
                peer,
                StorageRequest::SetModified {
                    share: share.to_string(),
                    path: rel.to_string(),
                    modified_ms,
                },
            )
            .await?;
        match resp {
            StorageResponse::Attr(attr) => {
                if let Some(p) = self.peers.write().unwrap().get_mut(&peer.to_ascii_lowercase()) {
                    p.cache.put_attr(&share.to_ascii_lowercase(), rel, Some(attr.clone()));
                }
                Ok(attr)
            }
            StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
            _ => Err(VfsError::Io("unexpected set_modified response".into())),
        }
    }

    pub async fn readlink(&self, path: &str) -> Result<String, VfsError> {
        let clean = path.trim_matches('/');
        let ResolvedPath::Share { peer, share, rel } = parse_mesh_path(clean) else {
            return Err(VfsError::InvalidPath(clean.to_string()));
        };
        let resp = self
            .rpc(
                peer,
                StorageRequest::ReadLink {
                    share: share.to_string(),
                    path: rel.to_string(),
                },
            )
            .await?;
        match resp {
            StorageResponse::LinkTarget(t) => Ok(t),
            StorageResponse::Err { code, message } => Err(VfsError::from_code(code, message)),
            _ => Err(VfsError::Io("unexpected readlink response".into())),
        }
    }

    pub fn fs_stats(&self) -> (u64, u64) {
        let guard = self.peers.read().unwrap();
        let mut total = 0u64;
        let mut free = 0u64;
        for peer in guard.values() {
            for share in &peer.shares {
                total = total.saturating_add(share.total_bytes);
                free = free.saturating_add(share.free_bytes);
            }
        }
        if total == 0 {
            total = 1024 * 1024 * 1024 * 1024;
            free = 512 * 1024 * 1024 * 1024;
        }
        (total, free)
    }
}

fn parse_mesh_path(clean: &str) -> ResolvedPath<'_> {
    if clean.is_empty() {
        return ResolvedPath::Root;
    }
    let Some((peer, rest)) = clean.split_once('/') else {
        return ResolvedPath::Peer(clean);
    };
    if rest.is_empty() {
        return ResolvedPath::Peer(peer);
    }
    match rest.split_once('/') {
        Some((share, rel)) => ResolvedPath::Share { peer, share, rel },
        None => ResolvedPath::Share {
            peer,
            share: rest,
            rel: "",
        },
    }
}

fn parent_path(rel: &str) -> &str {
    match rel.rsplit_once('/') {
        Some((p, _)) => p,
        None => "",
    }
}

fn sanitize_segment(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "Peer".to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_virtual_os_noise(clean: &str) -> bool {
    // Block macOS Spotlight/Finder indexing probes at the virtual root or peer root.
    if clean.is_empty() {
        return false;
    }
    let depth = clean.split('/').count();
    if depth <= 2 {
        let last = clean.rsplit('/').next().unwrap_or("");
        return matches!(
            last,
            ".Spotlight-V100"
                | ".fseventsd"
                | ".Trashes"
                | ".metadata_never_index"
                | ".DS_Store"
                | "desktop.ini"
                | "autorun.inf"
                | "AutoRun.inf"
        ) || last.starts_with("._");
    }
    false
}

fn virtual_dir_attr() -> StorageAttr {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    StorageAttr {
        kind: FileKind::Directory,
        size: 0,
        modified_ms: now,
        created_ms: now,
        readonly: true,
        executable: true,
    }
}
