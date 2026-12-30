use desksplice_net::{IncomingBiStream, InputChannel};
use desksplice_protocol::{
    FileKind, STORAGE_MAX_CHUNK_BYTES, ShareInfo, StorageAttr, StorageDirEntry, StorageErrorCode,
    StorageEvent, StorageRequest, StorageResponse,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

const DEFAULT_VIRTUAL_TOTAL_BYTES: u64 = 1024 * 1024 * 1024 * 1024; // 1 TiB fallback
const DEFAULT_VIRTUAL_FREE_BYTES: u64 = 512 * 1024 * 1024 * 1024; // 512 GiB fallback
const WATCH_POLL_INTERVAL_MS: u64 = 1500;
const MAX_WATCHED_DIRS: usize = 64;
const READ_HANDLE_TTL: Duration = Duration::from_secs(2);
const MAX_READ_HANDLES: usize = 32;
const WRITE_INVALIDATION_MIN_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareConfig {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalShareStatus {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    pub read_only: bool,
    pub accessible: bool,
    pub error: Option<String>,
}

/// Validates that a local share path exists, is a directory, and is readable by this process.
/// Unlike `Path::exists()`, this distinguishes permission errors (e.g. macOS TCC / Removable
/// Volumes / Full Disk Access) from missing/unmounted drives.
pub fn validate_share_path(path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| format_share_path_error(path, &e))?;
    if !meta.is_dir() {
        return Err(format!(
            "'{}' is not a directory",
            path.display()
        ));
    }
    std::fs::read_dir(path).map_err(|e| format_share_path_error(path, &e))?;
    Ok(())
}

fn format_share_path_error(path: &Path, err: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::NotFound => format!(
            "Drive or folder not found at '{}' (is the disk connected and mounted?)",
            path.display()
        ),
        ErrorKind::PermissionDenied => {
            if cfg!(target_os = "macos") {
                format!(
                    "Permission denied for '{}' — grant DeskSplice access in System Settings → Privacy & Security → Files and Folders / Full Disk Access",
                    path.display()
                )
            } else {
                format!("Permission denied accessing '{}'", path.display())
            }
        }
        _ => format!("Cannot access '{}': {err}", path.display()),
    }
}

struct ActivePeerGuard(Arc<AtomicUsize>);

impl Drop for ActivePeerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ShareConfig {
    pub fn sanitize_id(raw: &str) -> String {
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
            "Share".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

#[derive(Clone)]
pub struct StorageHost {
    shares: Arc<RwLock<Vec<ShareConfig>>>,
    events_tx: broadcast::Sender<StorageEvent>,
    watched_dirs: Arc<Mutex<HashMap<(String, String), (PathBuf, u64)>>>,
    active_peers: Arc<AtomicUsize>,
    read_handles: Arc<Mutex<HashMap<PathBuf, (Arc<std::fs::File>, Instant)>>>,
    last_invalidation: Arc<Mutex<HashMap<(String, String), Instant>>>,
}

impl StorageHost {
    pub fn new(initial_shares: Vec<ShareConfig>) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        let host = Self {
            shares: Arc::new(RwLock::new(initial_shares)),
            events_tx,
            watched_dirs: Arc::new(Mutex::new(HashMap::new())),
            active_peers: Arc::new(AtomicUsize::new(0)),
            read_handles: Arc::new(Mutex::new(HashMap::new())),
            last_invalidation: Arc::new(Mutex::new(HashMap::new())),
        };
        host.spawn_external_change_watcher();
        host
    }

    fn get_or_open_read_handle(&self, path: &Path) -> Result<Arc<std::fs::File>, std::io::Error> {
        let now = Instant::now();
        {
            let mut guard = self.read_handles.lock().unwrap();
            if let Some((file, last_used)) = guard.get_mut(path) {
                if now.duration_since(*last_used) < READ_HANDLE_TTL {
                    *last_used = now;
                    return Ok(file.clone());
                }
                guard.remove(path);
            }
        }

        let file = Arc::new(std::fs::File::open(path)?);
        let mut guard = self.read_handles.lock().unwrap();
        guard.retain(|_, (_, t)| now.duration_since(*t) < READ_HANDLE_TTL);
        if guard.len() >= MAX_READ_HANDLES {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(path.to_path_buf(), (file.clone(), now));
        Ok(file)
    }

    fn evict_read_handles(&self, path: &Path) {
        let mut guard = self.read_handles.lock().unwrap();
        guard.retain(|k, _| k != path && !k.starts_with(path));
    }

    fn emit_write_invalidation(&self, share_id: String, norm: String) {
        let now = Instant::now();
        let should_emit = {
            let mut guard = self.last_invalidation.lock().unwrap();
            let key = (share_id.clone(), norm.clone());
            match guard.get(&key) {
                Some(prev) if now.duration_since(*prev) < WRITE_INVALIDATION_MIN_INTERVAL => false,
                _ => {
                    guard.insert(key, now);
                    true
                }
            }
        };
        if should_emit {
            let _ = self.events_tx.send(StorageEvent::Invalidated {
                share: share_id,
                path: norm,
            });
        }
    }

    pub fn set_shares(&self, shares: Vec<ShareConfig>) {
        *self.shares.write().unwrap() = shares;
        let list = self.list_shares_info();
        let _ = self.events_tx.send(StorageEvent::SharesUpdated(list));
    }

    pub fn shares(&self) -> Vec<ShareConfig> {
        self.shares.read().unwrap().clone()
    }

    pub fn shares_status(&self) -> Vec<LocalShareStatus> {
        let shares = self.shares.read().unwrap().clone();
        shares
            .into_iter()
            .map(|s| match validate_share_path(&s.path) {
                Ok(()) => LocalShareStatus {
                    id: s.id,
                    name: s.name,
                    path: s.path,
                    read_only: s.read_only,
                    accessible: true,
                    error: None,
                },
                Err(err) => LocalShareStatus {
                    id: s.id,
                    name: s.name,
                    path: s.path,
                    read_only: s.read_only,
                    accessible: false,
                    error: Some(err),
                },
            })
            .collect()
    }

    pub fn active_peer_count(&self) -> usize {
        self.active_peers.load(Ordering::SeqCst)
    }

    pub fn list_shares_info(&self) -> Vec<ShareInfo> {
        let shares = self.shares.read().unwrap().clone();
        shares
            .into_iter()
            .filter_map(|s| match validate_share_path(&s.path) {
                Ok(()) => Some(ShareInfo {
                    id: s.id,
                    name: s.name,
                    read_only: s.read_only,
                    total_bytes: DEFAULT_VIRTUAL_TOTAL_BYTES,
                    free_bytes: DEFAULT_VIRTUAL_FREE_BYTES,
                }),
                Err(reason) => {
                    warn!("skipping inaccessible share '{}' ({}): {reason}", s.name, s.id);
                    None
                }
            })
            .collect()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StorageEvent> {
        self.events_tx.subscribe()
    }

    pub fn event_subscriber_count(&self) -> usize {
        self.events_tx.receiver_count()
    }

    fn spawn_external_change_watcher(&self) {
        let watched = self.watched_dirs.clone();
        let events_tx = self.events_tx.clone();
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(WATCH_POLL_INTERVAL_MS));
            loop {
                tick.tick().await;
                let snapshot: Vec<((String, String), PathBuf, u64)> = {
                    watched
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(k, (p, m))| (k.clone(), p.clone(), *m))
                        .collect()
                };
                if snapshot.is_empty() {
                    continue;
                }
                for ((share, rel), abs_path, prev_mtime) in snapshot {
                    let cur_mtime = std::fs::metadata(&abs_path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .map(system_time_to_ms)
                        .unwrap_or(0);
                    if cur_mtime != prev_mtime {
                        if let Some(entry) = watched.lock().unwrap().get_mut(&(share.clone(), rel.clone()))
                        {
                            entry.1 = cur_mtime;
                        }
                        let _ = events_tx.send(StorageEvent::Invalidated { share, path: rel });
                    }
                }
            }
        });
    }

    fn track_watched_dir(&self, share: &str, rel_path: &str, abs_path: &Path) {
        let mtime = std::fs::metadata(abs_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .map(system_time_to_ms)
            .unwrap_or(0);
        let mut guard = self.watched_dirs.lock().unwrap();
        if guard.len() >= MAX_WATCHED_DIRS && !guard.contains_key(&(share.to_string(), rel_path.to_string()))
        {
            if let Some(first_key) = guard.keys().next().cloned() {
                guard.remove(&first_key);
            }
        }
        guard.insert(
            (share.to_string(), rel_path.to_string()),
            (abs_path.to_path_buf(), mtime),
        );
    }

    /// Spawn background RPC server + invalidation event pusher on an established peer connection.
    pub fn serve_peer(&self, channel: InputChannel) -> tokio::task::JoinHandle<()> {
        let host = self.clone();
        host.active_peers.fetch_add(1, Ordering::SeqCst);
        let peer_guard = ActivePeerGuard(host.active_peers.clone());
        tokio::spawn(async move {
            let _peer_guard = peer_guard;
            // Event push task
            let event_channel = channel.clone();
            let event_host = host.clone();
            let event_task = tokio::spawn(async move {
                let mut rx = event_host.subscribe();
                let mut sender = match event_channel.open_storage_events_sender().await {
                    Ok(s) => s,
                    Err(err) => {
                        warn!("storage event stream open failed: {err}");
                        return;
                    }
                };
                let initial = StorageEvent::SharesUpdated(event_host.list_shares_info());
                if let Err(err) = sender.send_event(&initial).await {
                    warn!("initial storage shares event send failed: {err}");
                    return;
                }
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if let Err(err) = sender.send_event(&ev).await {
                                warn!("storage event send failed: {err}");
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let refresh = StorageEvent::SharesUpdated(event_host.list_shares_info());
                            if let Err(err) = sender.send_event(&refresh).await {
                                warn!("storage lagged refresh send failed: {err}");
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            let _event_guard = AbortOnDrop(event_task);

            // Concurrent bidirectional RPC accept loop
            loop {
                match channel.accept_bi_stream().await {
                    Ok(IncomingBiStream::StorageRpc(mut rpc)) => {
                        let host_for_req = host.clone();
                        tokio::spawn(async move {
                            match rpc.recv_request().await {
                                Ok(req) => {
                                    let resp = host_for_req.handle_request(req).await;
                                    if let Err(err) = rpc.send_response(&resp).await {
                                        debug!("storage rpc send_response failed: {err}");
                                    }
                                }
                                Err(err) => {
                                    debug!("storage rpc recv_request failed: {err}");
                                }
                            }
                        });
                    }
                    Err(err) => {
                        debug!("storage rpc accept loop ended: {err}");
                        break;
                    }
                }
            }

            info!("storage host peer loop ended");
        })
    }

    pub async fn handle_request(&self, req: StorageRequest) -> StorageResponse {
        match req {
            StorageRequest::ListShares => StorageResponse::Shares(self.list_shares_info()),
            StorageRequest::Stat { share, path } => self.handle_stat(&share, &path).await,
            StorageRequest::ReadDir { share, path } => self.handle_readdir(&share, &path).await,
            StorageRequest::Read {
                share,
                path,
                offset,
                len,
            } => self.handle_read(&share, &path, offset, len).await,
            StorageRequest::Write {
                share,
                path,
                offset,
                data,
                truncate,
            } => self.handle_write(&share, &path, offset, &data, truncate).await,
            StorageRequest::CreateFile {
                share,
                path,
                truncate,
            } => self.handle_create_file(&share, &path, truncate).await,
            StorageRequest::MkDir { share, path } => self.handle_mkdir(&share, &path).await,
            StorageRequest::Remove {
                share,
                path,
                recursive,
            } => self.handle_remove(&share, &path, recursive).await,
            StorageRequest::Rename {
                share,
                from,
                to,
                overwrite,
            } => self.handle_rename(&share, &from, &to, overwrite).await,
            StorageRequest::Truncate { share, path, size } => {
                self.handle_truncate(&share, &path, size).await
            }
            StorageRequest::SetModified {
                share,
                path,
                modified_ms,
            } => self.handle_set_modified(&share, &path, modified_ms).await,
            StorageRequest::ReadLink { share, path } => self.handle_readlink(&share, &path).await,
            StorageRequest::StatFs { share } => self.handle_statfs(&share).await,
        }
    }

    fn resolve_share(&self, share_id: &str) -> Result<ShareConfig, StorageResponse> {
        self.shares
            .read()
            .unwrap()
            .iter()
            .find(|s| s.id.eq_ignore_ascii_case(share_id) || s.name.eq_ignore_ascii_case(share_id))
            .cloned()
            .ok_or_else(|| err_resp(StorageErrorCode::NotFound, format!("unknown share: {share_id}")))
    }

    fn resolve_path(
        &self,
        share_id: &str,
        rel_path: &str,
        require_writable: bool,
    ) -> Result<(ShareConfig, PathBuf, String), StorageResponse> {
        let share = self.resolve_share(share_id)?;
        if require_writable && share.read_only {
            return Err(err_resp(
                StorageErrorCode::ReadOnly,
                format!("share '{}' is read-only", share.name),
            ));
        }
        let normalized = normalize_rel_path(rel_path).ok_or_else(|| {
            err_resp(
                StorageErrorCode::InvalidPath,
                format!("invalid relative path: {rel_path}"),
            )
        })?;
        let full = if normalized.is_empty() {
            share.path.clone()
        } else {
            let mut p = share.path.clone();
            for part in normalized.split('/') {
                p.push(part);
            }
            p
        };
        Ok((share, full, normalized))
    }

    async fn handle_stat(&self, share: &str, path: &str) -> StorageResponse {
        let (cfg, full, _) = match self.resolve_path(share, path, false) {
            Ok(v) => v,
            Err(e) => return e,
        };
        match tokio::fs::symlink_metadata(&full).await {
            Ok(meta) => StorageResponse::Attr(metadata_to_attr(&meta, cfg.read_only)),
            Err(e) => io_err_resp(e),
        }
    }

    async fn handle_readdir(&self, share: &str, path: &str) -> StorageResponse {
        let (cfg, full, norm) = match self.resolve_path(share, path, false) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let mut rd = match tokio::fs::read_dir(&full).await {
            Ok(rd) => rd,
            Err(e) => return io_err_resp(e),
        };
        self.track_watched_dir(&cfg.id, &norm, &full);
        let mut entries = Vec::new();
        while let Ok(Some(entry)) = rd.next_entry().await {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if is_os_volume_clutter(&name) {
                continue;
            }
            if let Ok(meta) = tokio::fs::symlink_metadata(entry.path()).await {
                entries.push(StorageDirEntry {
                    name,
                    attr: metadata_to_attr(&meta, cfg.read_only),
                });
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        StorageResponse::DirEntries(entries)
    }

    async fn handle_read(&self, share: &str, path: &str, offset: u64, len: u32) -> StorageResponse {
        let (_, full, _) = match self.resolve_path(share, path, false) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let host = self.clone();
        let capped = len.min(STORAGE_MAX_CHUNK_BYTES) as usize;
        let res = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, bool), std::io::Error> {
            let file = host.get_or_open_read_handle(&full)?;
            let file_len = file.metadata()?.len();
            if offset >= file_len {
                return Ok((Vec::new(), true));
            }
            let mut buf = vec![0u8; capped];
            let mut total = 0usize;
            while total < capped {
                let n = read_file_at(&file, &mut buf[total..], offset + total as u64)?;
                if n == 0 {
                    break;
                }
                total += n;
            }
            buf.truncate(total);
            let eof = offset.saturating_add(total as u64) >= file_len;
            Ok((buf, eof))
        })
        .await;
        match res {
            Ok(Ok((data, eof))) => StorageResponse::Data { data, eof },
            Ok(Err(e)) => io_err_resp(e),
            Err(e) => err_resp(StorageErrorCode::Io, e.to_string()),
        }
    }

    async fn handle_write(
        &self,
        share: &str,
        path: &str,
        offset: u64,
        data: &[u8],
        truncate: bool,
    ) -> StorageResponse {
        let (cfg, full, norm) = match self.resolve_path(share, path, true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        self.evict_read_handles(&full);
        let mut opts = tokio::fs::OpenOptions::new();
        opts.create(true).write(true);
        if truncate {
            opts.truncate(true);
        }
        let mut file = match opts.open(&full).await {
            Ok(f) => f,
            Err(e) => return io_err_resp(e),
        };
        if offset > 0
            && let Err(e) = file.seek(SeekFrom::Start(offset)).await
        {
            return io_err_resp(e);
        }
        if let Err(e) = file.write_all(data).await {
            return io_err_resp(e);
        }
        let meta = match file.metadata().await {
            Ok(m) => m,
            Err(e) => return io_err_resp(e),
        };
        self.emit_write_invalidation(cfg.id, norm);
        StorageResponse::Written {
            bytes: data.len() as u32,
            attr: metadata_to_attr(&meta, cfg.read_only),
        }
    }

    async fn handle_create_file(&self, share: &str, path: &str, truncate: bool) -> StorageResponse {
        let (cfg, full, norm) = match self.resolve_path(share, path, true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        self.evict_read_handles(&full);
        let mut opts = tokio::fs::OpenOptions::new();
        opts.create(true).write(true);
        if truncate {
            opts.truncate(true);
        }
        let file = match opts.open(&full).await {
            Ok(f) => f,
            Err(e) => return io_err_resp(e),
        };
        let meta = match file.metadata().await {
            Ok(m) => m,
            Err(e) => return io_err_resp(e),
        };
        let _ = self.events_tx.send(StorageEvent::Invalidated {
            share: cfg.id,
            path: norm,
        });
        StorageResponse::Attr(metadata_to_attr(&meta, cfg.read_only))
    }

    async fn handle_mkdir(&self, share: &str, path: &str) -> StorageResponse {
        let (cfg, full, norm) = match self.resolve_path(share, path, true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if let Err(e) = tokio::fs::create_dir(&full).await {
            return io_err_resp(e);
        }
        let meta = match tokio::fs::symlink_metadata(&full).await {
            Ok(m) => m,
            Err(e) => return io_err_resp(e),
        };
        let _ = self.events_tx.send(StorageEvent::Invalidated {
            share: cfg.id,
            path: norm,
        });
        StorageResponse::Attr(metadata_to_attr(&meta, cfg.read_only))
    }

    async fn handle_remove(&self, share: &str, path: &str, recursive: bool) -> StorageResponse {
        let (cfg, full, norm) = match self.resolve_path(share, path, true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if norm.is_empty() {
            return err_resp(StorageErrorCode::PermissionDenied, "cannot remove share root");
        }
        self.evict_read_handles(&full);
        let meta = match tokio::fs::symlink_metadata(&full).await {
            Ok(m) => m,
            Err(e) => return io_err_resp(e),
        };
        let res = if meta.is_dir() {
            if recursive {
                tokio::fs::remove_dir_all(&full).await
            } else {
                tokio::fs::remove_dir(&full).await
            }
        } else {
            tokio::fs::remove_file(&full).await
        };
        match res {
            Ok(()) => {
                let _ = self.events_tx.send(StorageEvent::Invalidated {
                    share: cfg.id,
                    path: norm,
                });
                StorageResponse::Ok
            }
            Err(e) => io_err_resp(e),
        }
    }

    async fn handle_rename(
        &self,
        share: &str,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> StorageResponse {
        let (cfg, src, src_norm) = match self.resolve_path(share, from, true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let (_, dst, dst_norm) = match self.resolve_path(share, to, true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        self.evict_read_handles(&src);
        self.evict_read_handles(&dst);
        if !overwrite && dst.exists() {
            return err_resp(StorageErrorCode::AlreadyExists, "destination already exists");
        }
        if overwrite && dst.exists() && dst != src {
            let _ = if dst.is_dir() {
                tokio::fs::remove_dir_all(&dst).await
            } else {
                tokio::fs::remove_file(&dst).await
            };
        }
        match tokio::fs::rename(&src, &dst).await {
            Ok(()) => {
                let _ = self.events_tx.send(StorageEvent::Invalidated {
                    share: cfg.id.clone(),
                    path: src_norm,
                });
                let _ = self.events_tx.send(StorageEvent::Invalidated {
                    share: cfg.id,
                    path: dst_norm,
                });
                StorageResponse::Ok
            }
            Err(e) => io_err_resp(e),
        }
    }

    async fn handle_truncate(&self, share: &str, path: &str, size: u64) -> StorageResponse {
        let (cfg, full, norm) = match self.resolve_path(share, path, true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        self.evict_read_handles(&full);
        let file = match tokio::fs::OpenOptions::new().write(true).open(&full).await {
            Ok(f) => f,
            Err(e) => return io_err_resp(e),
        };
        if let Err(e) = file.set_len(size).await {
            return io_err_resp(e);
        }
        let meta = match file.metadata().await {
            Ok(m) => m,
            Err(e) => return io_err_resp(e),
        };
        let _ = self.events_tx.send(StorageEvent::Invalidated {
            share: cfg.id,
            path: norm,
        });
        StorageResponse::Attr(metadata_to_attr(&meta, cfg.read_only))
    }

    async fn handle_set_modified(
        &self,
        share: &str,
        path: &str,
        modified_ms: u64,
    ) -> StorageResponse {
        let (cfg, full, norm) = match self.resolve_path(share, path, true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        self.evict_read_handles(&full);
        let ts = UNIX_EPOCH + Duration::from_millis(modified_ms);
        let res = tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new().write(true).open(&full)?;
            file.set_modified(ts)?;
            file.metadata()
        })
        .await;
        match res {
            Ok(Ok(meta)) => {
                let _ = self.events_tx.send(StorageEvent::Invalidated {
                    share: cfg.id,
                    path: norm,
                });
                StorageResponse::Attr(metadata_to_attr(&meta, cfg.read_only))
            }
            Ok(Err(e)) => io_err_resp(e),
            Err(e) => err_resp(StorageErrorCode::Io, e.to_string()),
        }
    }

    async fn handle_readlink(&self, share: &str, path: &str) -> StorageResponse {
        let (_, full, _) = match self.resolve_path(share, path, false) {
            Ok(v) => v,
            Err(e) => return e,
        };
        match tokio::fs::read_link(&full).await {
            Ok(target) => {
                if target.is_absolute() {
                    return err_resp(
                        StorageErrorCode::PermissionDenied,
                        "absolute symlinks are not exposed",
                    );
                }
                let s = target.to_string_lossy().replace('\\', "/");
                StorageResponse::LinkTarget(s)
            }
            Err(e) => io_err_resp(e),
        }
    }

    async fn handle_statfs(&self, share: &str) -> StorageResponse {
        if let Err(e) = self.resolve_share(share) {
            return e;
        }
        StorageResponse::FsStats {
            total_bytes: DEFAULT_VIRTUAL_TOTAL_BYTES,
            free_bytes: DEFAULT_VIRTUAL_FREE_BYTES,
        }
    }
}

pub fn normalize_rel_path(raw: &str) -> Option<String> {
    if raw.contains('\0') {
        return None;
    }
    let replaced = raw.replace('\\', "/");
    let trimmed = replaced.trim_matches('/');
    if trimmed.is_empty() {
        return Some(String::new());
    }
    let mut parts = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(os) => {
                let s = os.to_str()?;
                if s.is_empty() || s.contains(':') {
                    return None;
                }
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

fn metadata_to_attr(meta: &std::fs::Metadata, share_read_only: bool) -> StorageAttr {
    let ft = meta.file_type();
    let kind = if ft.is_symlink() {
        FileKind::Symlink
    } else if ft.is_dir() {
        FileKind::Directory
    } else {
        FileKind::File
    };
    let modified_ms = meta.modified().map(system_time_to_ms).unwrap_or(0);
    let created_ms = meta
        .created()
        .map(system_time_to_ms)
        .unwrap_or(modified_ms);
    let readonly = share_read_only || meta.permissions().readonly();
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    };
    #[cfg(not(unix))]
    let executable = kind == FileKind::Directory;

    StorageAttr {
        kind,
        size: if kind == FileKind::Directory { 0 } else { meta.len() },
        modified_ms,
        created_ms,
        readonly,
        executable,
    }
}

fn is_os_volume_clutter(name: &str) -> bool {
    matches!(
        name,
        ".Spotlight-V100"
            | ".fseventsd"
            | ".Trashes"
            | ".DocumentRevisions-V100"
            | ".TemporaryItems"
            | ".VolumeIcon.icns"
            | "$RECYCLE.BIN"
            | "System Volume Information"
    )
}

fn read_file_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Read, Seek};
        let mut cloned = file.try_clone()?;
        cloned.seek(SeekFrom::Start(offset))?;
        cloned.read(buf)
    }
}

fn system_time_to_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn err_resp(code: StorageErrorCode, message: impl Into<String>) -> StorageResponse {
    StorageResponse::Err {
        code,
        message: message.into(),
    }
}

fn io_err_resp(err: std::io::Error) -> StorageResponse {
    use std::io::ErrorKind;
    let code = match err.kind() {
        ErrorKind::NotFound => StorageErrorCode::NotFound,
        ErrorKind::PermissionDenied => StorageErrorCode::PermissionDenied,
        ErrorKind::AlreadyExists => StorageErrorCode::AlreadyExists,
        ErrorKind::NotADirectory => StorageErrorCode::NotDirectory,
        ErrorKind::IsADirectory => StorageErrorCode::IsDirectory,
        ErrorKind::DirectoryNotEmpty => StorageErrorCode::NotEmpty,
        _ => {
            warn!("storage io error: {err}");
            StorageErrorCode::Io
        }
    };
    err_resp(code, err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_path_traversal() {
        assert_eq!(normalize_rel_path(""), Some("".into()));
        assert_eq!(normalize_rel_path("/a/b/c/"), Some("a/b/c".into()));
        assert_eq!(normalize_rel_path(r"a\b\c"), Some("a/b/c".into()));
        assert_eq!(normalize_rel_path("../secret"), None);
        assert_eq!(normalize_rel_path("a/../../secret"), None);
        assert_eq!(normalize_rel_path("C:/Windows"), None);
    }

    #[tokio::test]
    async fn host_crud_operations_work() {
        let dir = std::env::temp_dir().join(format!(
            "desksplice-storage-host-{}",
            system_time_to_ms(SystemTime::now())
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let host = StorageHost::new(vec![ShareConfig {
            id: "code".into(),
            name: "Code".into(),
            path: dir.clone(),
            read_only: false,
        }]);

        assert!(matches!(
            host.handle_request(StorageRequest::MkDir {
                share: "code".into(),
                path: "flutter_app".into(),
            })
            .await,
            StorageResponse::Attr(_)
        ));

        assert!(matches!(
            host.handle_request(StorageRequest::Write {
                share: "code".into(),
                path: "flutter_app/main.dart".into(),
                offset: 0,
                data: b"void main() {}".to_vec(),
                truncate: true,
            })
            .await,
            StorageResponse::Written { bytes: 14, .. }
        ));

        match host
            .handle_request(StorageRequest::Read {
                share: "code".into(),
                path: "flutter_app/main.dart".into(),
                offset: 0,
                len: 64,
            })
            .await
        {
            StorageResponse::Data { data, eof } => {
                assert_eq!(data, b"void main() {}");
                assert!(eof);
            }
            other => panic!("unexpected response: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
