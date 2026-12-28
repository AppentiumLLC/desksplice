use desksplice_net::InputChannel;
use desksplice_protocol::{
    FileKind, STORAGE_MAX_CHUNK_BYTES, ShareInfo, StorageAttr, StorageDirEntry, StorageErrorCode,
    StorageEvent, StorageRequest, StorageResponse,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tracing::{debug, info};

const ATTR_TTL: Duration = Duration::from_secs(20);
const DIR_TTL: Duration = Duration::from_secs(15);
const SMALL_FILE_MAX_BYTES: usize = 256 * 1024;
const SMALL_FILE_CACHE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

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

#[derive(Debug, Clone)]
pub struct RemotePeerShares {
    pub peer_name: String,
    pub shares: Vec<ShareInfo>,
}

struct CachedAttr {
    attr: Option<StorageAttr>,
    expires_at: Instant,
}

struct CachedDir {
    entries: Vec<StorageDirEntry>,
    expires_at: Instant,
}

struct CachedFile {
    bytes: Arc<Vec<u8>>,
    last_used: Instant,
}

#[derive(Default)]
struct PeerCache {
    attrs: HashMap<(String, String), CachedAttr>,
    dirs: HashMap<(String, String), CachedDir>,
    files: HashMap<(String, String), CachedFile>,
    file_bytes_total: usize,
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

    fn get_file(&mut self, share: &str, path: &str) -> Option<Arc<Vec<u8>>> {
        let entry = self.files.get_mut(&Self::key(share, path))?;
        entry.last_used = Instant::now();
        Some(entry.bytes.clone())
    }

    fn put_file(&mut self, share: &str, path: &str, data: Vec<u8>) {
        if data.len() > SMALL_FILE_MAX_BYTES {
            return;
        }
        let key = Self::key(share, path);
        if let Some(old) = self.files.remove(&key) {
            self.file_bytes_total = self.file_bytes_total.saturating_sub(old.bytes.len());
        }
        while self.file_bytes_total + data.len() > SMALL_FILE_CACHE_BUDGET_BYTES {
            let oldest_key = self
                .files
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone());
            let Some(k) = oldest_key else {
                break;
            };
            if let Some(removed) = self.files.remove(&k) {
                self.file_bytes_total = self.file_bytes_total.saturating_sub(removed.bytes.len());
            }
        }
        self.file_bytes_total += data.len();
        self.files.insert(
            key,
            CachedFile {
                bytes: Arc::new(data),
                last_used: Instant::now(),
            },
        );
    }

    fn invalidate(&mut self, share: &str, path: &str) {
        let share_key = share.to_ascii_lowercase();
        let norm = path.trim_matches('/').to_ascii_lowercase();
        let key = (share_key.clone(), norm.clone());
        self.attrs.remove(&key);
        self.dirs.remove(&key);
        if let Some(removed) = self.files.remove(&key) {
            self.file_bytes_total = self.file_bytes_total.saturating_sub(removed.bytes.len());
        }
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
            let mut removed_bytes = 0usize;
            self.files.retain(|(s, p), v| {
                if s == &share_key && p.starts_with(&prefix) {
                    removed_bytes += v.bytes.len();
                    false
                } else {
                    true
                }
            });
            self.file_bytes_total = self.file_bytes_total.saturating_sub(removed_bytes);
        }
    }

    fn clear(&mut self) {
        self.attrs.clear();
        self.dirs.clear();
        self.files.clear();
        self.file_bytes_total = 0;
    }
}

struct ConnectedPeer {
    session_id: u64,
    peer_name: String,
    channel: InputChannel,
    shares: Vec<ShareInfo>,
    cache: PeerCache,
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Default)]
pub struct StorageMesh {
    peers: Arc<RwLock<HashMap<String, ConnectedPeer>>>,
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

impl StorageMesh {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach_peer(&self, peer_name: String, channel: InputChannel, shares: Vec<ShareInfo>) -> u64 {
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let clean = sanitize_segment(&peer_name);
        let key = clean.to_ascii_lowercase();
        let needs_fetch = shares.is_empty();
        info!(
            "storage mesh attached peer '{}' (session {session_id}) with {} share(s)",
            clean,
            shares.len()
        );
        self.peers.write().unwrap().insert(
            key,
            ConnectedPeer {
                session_id,
                peer_name: clean.clone(),
                channel: channel.clone(),
                shares,
                cache: PeerCache::default(),
            },
        );
        if needs_fetch && tokio::runtime::Handle::try_current().is_ok() {
            let mesh = self.clone();
            tokio::spawn(async move {
                if let Ok(StorageResponse::Shares(list)) =
                    channel.storage_rpc(&StorageRequest::ListShares).await
                {
                    mesh.update_peer_shares(&clean, list);
                }
            });
        }
        session_id
    }

    pub fn update_peer_shares(&self, peer_name: &str, shares: Vec<ShareInfo>) {
        let key = sanitize_segment(peer_name).to_ascii_lowercase();
        if let Some(peer) = self.peers.write().unwrap().get_mut(&key) {
            peer.shares = shares;
            peer.cache.clear();
        }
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
        let mut guard = self.peers.write().unwrap();
        if guard.get(&key).is_some_and(|p| p.session_id == session_id) {
            if let Some(removed) = guard.remove(&key) {
                info!(
                    "storage mesh detached peer '{}' (session {session_id})",
                    removed.peer_name
                );
            }
        }
    }

    pub fn list_remote_peers(&self) -> Vec<RemotePeerShares> {
        let guard = self.peers.read().unwrap();
        let mut out: Vec<_> = guard
            .values()
            .map(|p| RemotePeerShares {
                peer_name: p.peer_name.clone(),
                shares: p.shares.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.peer_name.cmp(&b.peer_name));
        out
    }

    fn peer_channel(&self, peer_name: &str) -> Result<InputChannel, VfsError> {
        let key = peer_name.to_ascii_lowercase();
        self.peers
            .read()
            .unwrap()
            .get(&key)
            .map(|p| p.channel.clone())
            .ok_or_else(|| VfsError::NotFound(format!("peer '{peer_name}' is offline")))
    }

    async fn rpc(&self, peer_name: &str, req: StorageRequest) -> Result<StorageResponse, VfsError> {
        let ch = self.peer_channel(peer_name)?;
        ch.storage_rpc(&req)
            .await
            .map_err(|e| VfsError::Io(e.to_string()))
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

        // Fast path: serve from small-file RAM cache if present.
        if let Some(cached) = self
            .peers
            .write()
            .unwrap()
            .get_mut(&peer_key)
            .and_then(|p| p.cache.get_file(&share_key, rel))
        {
            let start = (offset as usize).min(cached.len());
            let end = start.saturating_add(len as usize).min(cached.len());
            let eof = end >= cached.len();
            return Ok((cached[start..end].to_vec(), eof));
        }

        let capped = len.min(STORAGE_MAX_CHUNK_BYTES);
        let resp = self
            .rpc(
                peer,
                StorageRequest::Read {
                    share: share.to_string(),
                    path: rel.to_string(),
                    offset,
                    len: capped,
                },
            )
            .await?;
        match resp {
            StorageResponse::Data { data, eof } => {
                if offset == 0 && eof && data.len() <= SMALL_FILE_MAX_BYTES {
                    if let Some(p) = self.peers.write().unwrap().get_mut(&peer_key) {
                        p.cache.put_file(&share_key, rel, data.clone());
                    }
                }
                Ok((data, eof))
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
