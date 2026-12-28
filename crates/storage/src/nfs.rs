use crate::mesh::{StorageMesh, VfsError};
use desksplice_protocol::{FileKind, StorageAttr};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

const RPC_CALL: u32 = 0;
const RPC_REPLY: u32 = 1;
const MSG_ACCEPTED: u32 = 0;
const ACCEPT_SUCCESS: u32 = 0;
const ACCEPT_PROG_UNAVAIL: u32 = 1;
const ACCEPT_PROC_UNAVAIL: u32 = 3;

const PROG_NFS: u32 = 100_003;
const PROG_MOUNT: u32 = 100_005;

const NFS3_OK: u32 = 0;
const NFS3ERR_PERM: u32 = 1;
const NFS3ERR_NOENT: u32 = 2;
const NFS3ERR_IO: u32 = 5;
const NFS3ERR_ACCES: u32 = 13;
const NFS3ERR_EXIST: u32 = 17;
const NFS3ERR_NOTDIR: u32 = 20;
const NFS3ERR_ISDIR: u32 = 21;
const NFS3ERR_INVAL: u32 = 22;
const NFS3ERR_ROFS: u32 = 30;
const NFS3ERR_NOTEMPTY: u32 = 66;
const NFS3ERR_STALE: u32 = 70;

const NF3REG: u32 = 1;
const NF3DIR: u32 = 2;
const NF3LNK: u32 = 5;

const WRITE_VERF: [u8; 8] = *b"DSPLICE1";
const FILE_SYNC: u32 = 2;

#[derive(Default)]
struct InodeTable {
    next_id: AtomicU64,
    id_to_path: RwLock<HashMap<u64, String>>,
    path_to_id: RwLock<HashMap<String, u64>>,
}

impl InodeTable {
    fn new() -> Self {
        let mut id_to_path = HashMap::new();
        let mut path_to_id = HashMap::new();
        id_to_path.insert(1, String::new());
        path_to_id.insert(String::new(), 1);
        Self {
            next_id: AtomicU64::new(2),
            id_to_path: RwLock::new(id_to_path),
            path_to_id: RwLock::new(path_to_id),
        }
    }

    fn id_for_path(&self, path: &str) -> u64 {
        let clean = path.trim_matches('/').to_string();
        if let Some(&id) = self.path_to_id.read().unwrap().get(&clean) {
            return id;
        }
        let mut p2i = self.path_to_id.write().unwrap();
        if let Some(&id) = p2i.get(&clean) {
            return id;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        p2i.insert(clean.clone(), id);
        self.id_to_path.write().unwrap().insert(id, clean);
        id
    }

    fn path_for_id(&self, id: u64) -> Option<String> {
        self.id_to_path.read().unwrap().get(&id).cloned()
    }

    fn rename_path(&self, from: &str, to: &str) {
        let old_clean = from.trim_matches('/').to_string();
        let new_clean = to.trim_matches('/').to_string();
        let mut p2i = self.path_to_id.write().unwrap();
        if let Some(id) = p2i.remove(&old_clean) {
            p2i.insert(new_clean.clone(), id);
            self.id_to_path.write().unwrap().insert(id, new_clean);
        }
    }
}

pub struct NfsServer {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl NfsServer {
    pub async fn start(mesh: StorageMesh) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let inodes = Arc::new(InodeTable::new());
        info!("embedded NFSv3 server listening on {addr}");
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let mesh_clone = mesh.clone();
                        let inodes_clone = inodes.clone();
                        tokio::spawn(async move {
                            if let Err(err) = handle_tcp_client(stream, mesh_clone, inodes_clone).await {
                                debug!("nfs connection closed: {err}");
                            }
                        });
                    }
                    Err(err) => {
                        warn!("nfs accept error: {err}");
                        break;
                    }
                }
            }
        });
        Ok(Self { addr, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn stop(self) {
        self.task.abort();
    }
}

impl Drop for NfsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_tcp_client(
    mut stream: TcpStream,
    mesh: StorageMesh,
    inodes: Arc<InodeTable>,
) -> Result<(), std::io::Error> {
    loop {
        let record = match read_rpc_record(&mut stream).await {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(e) => return Err(e),
        };
        let reply = process_rpc_call(&record, &mesh, &inodes).await;
        write_rpc_record(&mut stream, &reply).await?;
    }
    Ok(())
}

async fn read_rpc_record(stream: &mut TcpStream) -> Result<Option<Vec<u8>>, std::io::Error> {
    let mut record = Vec::new();
    loop {
        let mut hdr = [0u8; 4];
        match stream.read_exact(&mut hdr).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && record.is_empty() => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        let val = u32::from_be_bytes(hdr);
        let last = (val & 0x8000_0000) != 0;
        let len = (val & 0x7FFF_FFFF) as usize;
        if len > 8 * 1024 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "rpc fragment too large",
            ));
        }
        let start = record.len();
        record.resize(start + len, 0);
        stream.read_exact(&mut record[start..]).await?;
        if last {
            break;
        }
    }
    Ok(Some(record))
}

async fn write_rpc_record(stream: &mut TcpStream, payload: &[u8]) -> Result<(), std::io::Error> {
    let hdr = (0x8000_0000u32 | (payload.len() as u32)).to_be_bytes();
    stream.write_all(&hdr).await?;
    stream.write_all(payload).await?;
    stream.flush().await
}

async fn process_rpc_call(record: &[u8], mesh: &StorageMesh, inodes: &InodeTable) -> Vec<u8> {
    let mut dec = XdrDec::new(record);
    let xid = dec.u32().unwrap_or(0);
    let msg_type = dec.u32().unwrap_or(99);
    let _rpcvers = dec.u32().unwrap_or(0);
    let prog = dec.u32().unwrap_or(0);
    let _vers = dec.u32().unwrap_or(0);
    let proc_num = dec.u32().unwrap_or(0);
    // Skip cred and verf opaque_auth
    let _ = dec.skip_auth();
    let _ = dec.skip_auth();

    let mut enc = XdrEnc::new();
    enc.u32(xid);
    enc.u32(RPC_REPLY);
    enc.u32(MSG_ACCEPTED);
    // Null verifier
    enc.u32(0);
    enc.u32(0);

    if msg_type != RPC_CALL {
        enc.u32(ACCEPT_PROC_UNAVAIL);
        return enc.into_bytes();
    }

    match prog {
        PROG_MOUNT => handle_mount(proc_num, &mut dec, &mut enc),
        PROG_NFS => handle_nfs(proc_num, &mut dec, &mut enc, mesh, inodes).await,
        _ => enc.u32(ACCEPT_PROG_UNAVAIL),
    }
    enc.into_bytes()
}

fn handle_mount(proc_num: u32, dec: &mut XdrDec<'_>, enc: &mut XdrEnc) {
    match proc_num {
        0 => enc.u32(ACCEPT_SUCCESS), // NULL
        1 => {
            // MNT
            let _dirpath = dec.string().unwrap_or_default();
            enc.u32(ACCEPT_SUCCESS);
            enc.u32(0); // MNT3_OK
            enc.opaque(&1u64.to_be_bytes()); // root fh
            enc.u32(1); // 1 auth flavor
            enc.u32(0); // AUTH_NONE
        }
        3 => {
            // UMNT
            let _dirpath = dec.string().unwrap_or_default();
            enc.u32(ACCEPT_SUCCESS);
        }
        5 => {
            // EXPORT
            enc.u32(ACCEPT_SUCCESS);
            enc.u32(1); // entry follows
            enc.string("/");
            enc.u32(0); // no groups
            enc.u32(0); // no next entry
        }
        _ => enc.u32(ACCEPT_PROC_UNAVAIL),
    }
}

async fn handle_nfs(
    proc_num: u32,
    dec: &mut XdrDec<'_>,
    enc: &mut XdrEnc,
    mesh: &StorageMesh,
    inodes: &InodeTable,
) {
    match proc_num {
        0 => enc.u32(ACCEPT_SUCCESS), // NULL
        1 => {
            // GETATTR
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let Some(path) = inodes.path_for_id(fh) else {
                enc.u32(NFS3ERR_STALE);
                return;
            };
            match mesh.stat(&path).await {
                Ok(attr) => {
                    enc.u32(NFS3_OK);
                    enc.fattr3(fh, &attr);
                }
                Err(e) => enc.u32(vfs_to_nfs_err(&e)),
            }
        }
        2 => {
            // SETATTR
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let Some(path) = inodes.path_for_id(fh) else {
                enc.u32(NFS3ERR_STALE);
                return;
            };
            let sattr = dec.sattr3();
            let _guard = dec.u32().unwrap_or(0);
            if _guard != 0 {
                let _ = dec.u32();
                let _ = dec.u32();
            }
            if let Some(new_size) = sattr.size
                && let Err(e) = mesh.truncate(&path, new_size).await
            {
                enc.u32(vfs_to_nfs_err(&e));
                enc.wcc_none();
                return;
            }
            if let Some(mtime_ms) = sattr.mtime_ms {
                let _ = mesh.set_modified(&path, mtime_ms).await;
            }
            match mesh.stat(&path).await {
                Ok(attr) => {
                    enc.u32(NFS3_OK);
                    enc.wcc_post(fh, &attr);
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.wcc_none();
                }
            }
        }
        3 => {
            // LOOKUP
            enc.u32(ACCEPT_SUCCESS);
            let Some((dir_fh, name)) = dec.diropargs() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let Some(dir_path) = inodes.path_for_id(dir_fh) else {
                enc.u32(NFS3ERR_STALE);
                return;
            };
            let target_path = join_child(&dir_path, &name);
            let dir_attr = mesh.stat(&dir_path).await.ok();
            match mesh.stat(&target_path).await {
                Ok(attr) => {
                    let child_fh = inodes.id_for_path(&target_path);
                    enc.u32(NFS3_OK);
                    enc.fh(child_fh);
                    enc.post_op_attr(Some((child_fh, &attr)));
                    enc.post_op_attr(dir_attr.as_ref().map(|a| (dir_fh, a)));
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.post_op_attr(dir_attr.as_ref().map(|a| (dir_fh, a)));
                }
            }
        }
        4 => {
            // ACCESS
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let requested = dec.u32().unwrap_or(0x3F);
            let Some(path) = inodes.path_for_id(fh) else {
                enc.u32(NFS3ERR_STALE);
                return;
            };
            match mesh.stat(&path).await {
                Ok(attr) => {
                    let allowed = if attr.readonly {
                        requested & 0x23 // READ | LOOKUP | EXECUTE
                    } else {
                        requested
                    };
                    enc.u32(NFS3_OK);
                    enc.post_op_attr(Some((fh, &attr)));
                    enc.u32(allowed);
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.post_op_attr(None);
                }
            }
        }
        5 => {
            // READLINK
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let Some(path) = inodes.path_for_id(fh) else {
                enc.u32(NFS3ERR_STALE);
                return;
            };
            let attr = mesh.stat(&path).await.ok();
            match mesh.readlink(&path).await {
                Ok(target) => {
                    enc.u32(NFS3_OK);
                    enc.post_op_attr(attr.as_ref().map(|a| (fh, a)));
                    enc.string(&target);
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.post_op_attr(attr.as_ref().map(|a| (fh, a)));
                }
            }
        }
        6 => {
            // READ
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let offset = dec.u64().unwrap_or(0);
            let count = dec.u32().unwrap_or(0);
            let Some(path) = inodes.path_for_id(fh) else {
                enc.u32(NFS3ERR_STALE);
                return;
            };
            match mesh.read(&path, offset, count).await {
                Ok((data, eof)) => {
                    let attr = mesh.stat(&path).await.ok();
                    enc.u32(NFS3_OK);
                    enc.post_op_attr(attr.as_ref().map(|a| (fh, a)));
                    enc.u32(data.len() as u32);
                    enc.u32(u32::from(eof));
                    enc.opaque(&data);
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.post_op_attr(None);
                }
            }
        }
        7 => {
            // WRITE
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let offset = dec.u64().unwrap_or(0);
            let _count = dec.u32().unwrap_or(0);
            let _stable = dec.u32().unwrap_or(FILE_SYNC);
            let data = dec.opaque().unwrap_or_default();
            let Some(path) = inodes.path_for_id(fh) else {
                enc.u32(NFS3ERR_STALE);
                enc.wcc_none();
                return;
            };
            match mesh.write(&path, offset, &data, false).await {
                Ok((written, attr)) => {
                    enc.u32(NFS3_OK);
                    enc.wcc_post(fh, &attr);
                    enc.u32(written);
                    enc.u32(FILE_SYNC);
                    enc.raw(&WRITE_VERF);
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.wcc_none();
                }
            }
        }
        8 => {
            // CREATE
            enc.u32(ACCEPT_SUCCESS);
            let Some((dir_fh, name)) = dec.diropargs() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let mode = dec.u32().unwrap_or(0);
            let sattr = if mode == 2 {
                let _ = dec.raw_bytes(8);
                Sattr3::default()
            } else {
                dec.sattr3()
            };
            let Some(dir_path) = inodes.path_for_id(dir_fh) else {
                enc.u32(NFS3ERR_STALE);
                enc.wcc_none();
                return;
            };
            let target = join_child(&dir_path, &name);
            let truncate = sattr.size == Some(0) || mode == 0;
            match mesh.create_file(&target, truncate).await {
                Ok(attr) => {
                    let fh = inodes.id_for_path(&target);
                    let dir_attr = mesh.stat(&dir_path).await.ok();
                    enc.u32(NFS3_OK);
                    enc.u32(1); // fh follows
                    enc.fh(fh);
                    enc.post_op_attr(Some((fh, &attr)));
                    enc.wcc_opt(dir_attr.as_ref().map(|a| (dir_fh, a)));
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.wcc_none();
                }
            }
        }
        9 => {
            // MKDIR
            enc.u32(ACCEPT_SUCCESS);
            let Some((dir_fh, name)) = dec.diropargs() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let _sattr = dec.sattr3();
            let Some(dir_path) = inodes.path_for_id(dir_fh) else {
                enc.u32(NFS3ERR_STALE);
                enc.wcc_none();
                return;
            };
            let target = join_child(&dir_path, &name);
            match mesh.mkdir(&target).await {
                Ok(attr) => {
                    let fh = inodes.id_for_path(&target);
                    let dir_attr = mesh.stat(&dir_path).await.ok();
                    enc.u32(NFS3_OK);
                    enc.u32(1);
                    enc.fh(fh);
                    enc.post_op_attr(Some((fh, &attr)));
                    enc.wcc_opt(dir_attr.as_ref().map(|a| (dir_fh, a)));
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.wcc_none();
                }
            }
        }
        12 | 13 => {
            // REMOVE / RMDIR
            enc.u32(ACCEPT_SUCCESS);
            let Some((dir_fh, name)) = dec.diropargs() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let Some(dir_path) = inodes.path_for_id(dir_fh) else {
                enc.u32(NFS3ERR_STALE);
                enc.wcc_none();
                return;
            };
            let target = join_child(&dir_path, &name);
            match mesh.remove(&target, false).await {
                Ok(()) => {
                    let dir_attr = mesh.stat(&dir_path).await.ok();
                    enc.u32(NFS3_OK);
                    enc.wcc_opt(dir_attr.as_ref().map(|a| (dir_fh, a)));
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.wcc_none();
                }
            }
        }
        14 => {
            // RENAME
            enc.u32(ACCEPT_SUCCESS);
            let Some((from_fh, from_name)) = dec.diropargs() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let Some((to_fh, to_name)) = dec.diropargs() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let (Some(from_dir), Some(to_dir)) = (inodes.path_for_id(from_fh), inodes.path_for_id(to_fh))
            else {
                enc.u32(NFS3ERR_STALE);
                enc.wcc_none();
                enc.wcc_none();
                return;
            };
            let from_path = join_child(&from_dir, &from_name);
            let to_path = join_child(&to_dir, &to_name);
            match mesh.rename(&from_path, &to_path, true).await {
                Ok(()) => {
                    inodes.rename_path(&from_path, &to_path);
                    let from_attr = mesh.stat(&from_dir).await.ok();
                    let to_attr = mesh.stat(&to_dir).await.ok();
                    enc.u32(NFS3_OK);
                    enc.wcc_opt(from_attr.as_ref().map(|a| (from_fh, a)));
                    enc.wcc_opt(to_attr.as_ref().map(|a| (to_fh, a)));
                }
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.wcc_none();
                    enc.wcc_none();
                }
            }
        }
        16 | 17 => {
            // READDIR (16) / READDIRPLUS (17)
            let is_plus = proc_num == 17;
            enc.u32(ACCEPT_SUCCESS);
            let Some(dir_fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let cookie = dec.u64().unwrap_or(0);
            let _cookieverf = dec.raw_bytes(8);
            let _dircount = if is_plus { dec.u32().unwrap_or(65536) } else { 0 };
            let maxcount = dec.u32().unwrap_or(65536).max(1024) as usize;

            let Some(dir_path) = inodes.path_for_id(dir_fh) else {
                enc.u32(NFS3ERR_STALE);
                enc.post_op_attr(None);
                return;
            };
            let dir_attr = mesh.stat(&dir_path).await.ok();
            let entries = match mesh.readdir(&dir_path).await {
                Ok(e) => e,
                Err(e) => {
                    enc.u32(vfs_to_nfs_err(&e));
                    enc.post_op_attr(dir_attr.as_ref().map(|a| (dir_fh, a)));
                    return;
                }
            };

            enc.u32(NFS3_OK);
            enc.post_op_attr(dir_attr.as_ref().map(|a| (dir_fh, a)));
            enc.raw(&[0u8; 8]); // cookieverf

            let mut eof = true;
            let start_len = enc.len();
            for (idx, entry) in entries.iter().enumerate() {
                let entry_cookie = (idx as u64) + 1;
                if entry_cookie <= cookie {
                    continue;
                }
                let child_path = join_child(&dir_path, &entry.name);
                let child_fh = inodes.id_for_path(&child_path);

                let approx_size = 64 + entry.name.len() + if is_plus { 112 } else { 0 };
                if enc.len() - start_len + approx_size + 16 > maxcount {
                    eof = false;
                    break;
                }
                enc.u32(1); // entry follows
                enc.u64(child_fh);
                enc.string(&entry.name);
                enc.u64(entry_cookie);
                if is_plus {
                    enc.post_op_attr(Some((child_fh, &entry.attr)));
                    enc.u32(1); // fh follows
                    enc.fh(child_fh);
                }
            }
            enc.u32(0); // end of list
            enc.u32(u32::from(eof));
        }
        18 => {
            // FSSTAT
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let attr = inodes
                .path_for_id(fh)
                .map(|p| async move { mesh.stat(&p).await.ok() });
            let attr = match attr {
                Some(fut) => fut.await,
                None => None,
            };
            let (total, free) = mesh.fs_stats();
            enc.u32(NFS3_OK);
            enc.post_op_attr(attr.as_ref().map(|a| (fh, a)));
            enc.u64(total); // tbytes
            enc.u64(free); // fbytes
            enc.u64(free); // abytes
            enc.u64(1_000_000); // tfiles
            enc.u64(900_000); // ffiles
            enc.u64(900_000); // afiles
            enc.u32(0); // invarsec
        }
        19 => {
            // FSINFO
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let attr = match inodes.path_for_id(fh) {
                Some(p) => mesh.stat(&p).await.ok(),
                None => None,
            };
            enc.u32(NFS3_OK);
            enc.post_op_attr(attr.as_ref().map(|a| (fh, a)));
            enc.u32(65536); // rtmax
            enc.u32(65536); // rtpref
            enc.u32(4096); // rtmult
            enc.u32(65536); // wtmax
            enc.u32(65536); // wtpref
            enc.u32(4096); // wtmult
            enc.u32(65536); // dtpref
            enc.u64(u64::MAX); // maxfilesize
            enc.u32(0); // time_delta.seconds
            enc.u32(1_000_000); // time_delta.nseconds
            enc.u32(0x001B); // FSF3_LINK | FSF3_SYMLINK | FSF3_HOMOGENEOUS | FSF3_CANSETTIME
        }
        20 => {
            // PATHCONF
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let attr = match inodes.path_for_id(fh) {
                Some(p) => mesh.stat(&p).await.ok(),
                None => None,
            };
            enc.u32(NFS3_OK);
            enc.post_op_attr(attr.as_ref().map(|a| (fh, a)));
            enc.u32(1024); // linkmax
            enc.u32(255); // name_max
            enc.u32(1); // no_trunc
            enc.u32(1); // chown_restricted
            enc.u32(0); // case_insensitive
            enc.u32(1); // case_preserving
        }
        21 => {
            // COMMIT
            enc.u32(ACCEPT_SUCCESS);
            let Some(fh) = dec.fh() else {
                enc.u32(NFS3ERR_INVAL);
                return;
            };
            let _offset = dec.u64();
            let _count = dec.u32();
            let attr = match inodes.path_for_id(fh) {
                Some(p) => mesh.stat(&p).await.ok(),
                None => None,
            };
            enc.u32(NFS3_OK);
            enc.wcc_opt(attr.as_ref().map(|a| (fh, a)));
            enc.raw(&WRITE_VERF);
        }
        _ => enc.u32(ACCEPT_PROC_UNAVAIL),
    }
}

fn join_child(dir: &str, name: &str) -> String {
    if name == "." {
        return dir.to_string();
    }
    if name == ".." {
        return match dir.rsplit_once('/') {
            Some((p, _)) => p.to_string(),
            None => String::new(),
        };
    }
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn vfs_to_nfs_err(err: &VfsError) -> u32 {
    match err {
        VfsError::NotFound(_) => NFS3ERR_NOENT,
        VfsError::PermissionDenied(_) => NFS3ERR_ACCES,
        VfsError::AlreadyExists(_) => NFS3ERR_EXIST,
        VfsError::NotDirectory(_) => NFS3ERR_NOTDIR,
        VfsError::IsDirectory(_) => NFS3ERR_ISDIR,
        VfsError::NotEmpty(_) => NFS3ERR_NOTEMPTY,
        VfsError::ReadOnly(_) => NFS3ERR_ROFS,
        VfsError::InvalidPath(_) => NFS3ERR_INVAL,
        VfsError::Io(_) => NFS3ERR_IO,
    }
}

#[derive(Default)]
struct Sattr3 {
    size: Option<u64>,
    mtime_ms: Option<u64>,
}

struct XdrDec<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> XdrDec<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn u32(&mut self) -> Option<u32> {
        if self.pos + 4 > self.buf.len() {
            return None;
        }
        let v = u32::from_be_bytes(self.buf[self.pos..self.pos + 4].try_into().ok()?);
        self.pos += 4;
        Some(v)
    }

    fn u64(&mut self) -> Option<u64> {
        if self.pos + 8 > self.buf.len() {
            return None;
        }
        let v = u64::from_be_bytes(self.buf[self.pos..self.pos + 8].try_into().ok()?);
        self.pos += 8;
        Some(v)
    }

    fn raw_bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Some(s)
    }

    fn opaque(&mut self) -> Option<Vec<u8>> {
        let len = self.u32()? as usize;
        let padded = (len + 3) & !3;
        if self.pos + padded > self.buf.len() {
            return None;
        }
        let out = self.buf[self.pos..self.pos + len].to_vec();
        self.pos += padded;
        Some(out)
    }

    fn string(&mut self) -> Option<String> {
        let bytes = self.opaque()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn skip_auth(&mut self) -> Option<()> {
        let _flavor = self.u32()?;
        let _body = self.opaque()?;
        Some(())
    }

    fn fh(&mut self) -> Option<u64> {
        let bytes = self.opaque()?;
        if bytes.len() != 8 {
            return None;
        }
        Some(u64::from_be_bytes(bytes.try_into().ok()?))
    }

    fn diropargs(&mut self) -> Option<(u64, String)> {
        let fh = self.fh()?;
        let name = self.string()?;
        Some((fh, name))
    }

    fn sattr3(&mut self) -> Sattr3 {
        let mut out = Sattr3::default();
        if self.u32().unwrap_or(0) != 0 {
            let _ = self.u32(); // mode
        }
        if self.u32().unwrap_or(0) != 0 {
            let _ = self.u32(); // uid
        }
        if self.u32().unwrap_or(0) != 0 {
            let _ = self.u32(); // gid
        }
        if self.u32().unwrap_or(0) != 0 {
            out.size = self.u64();
        }
        let set_atime = self.u32().unwrap_or(0);
        if set_atime == 2 {
            let _ = self.u32();
            let _ = self.u32();
        }
        let set_mtime = self.u32().unwrap_or(0);
        if set_mtime == 2 {
            let sec = self.u32().unwrap_or(0) as u64;
            let nsec = self.u32().unwrap_or(0) as u64;
            out.mtime_ms = Some(sec * 1000 + nsec / 1_000_000);
        }
        out
    }
}

struct XdrEnc {
    buf: Vec<u8>,
}

impl XdrEnc {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
        }
    }

    fn len(&self) -> usize {
        self.buf.len()
    }

    fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn opaque(&mut self, bytes: &[u8]) {
        self.u32(bytes.len() as u32);
        self.buf.extend_from_slice(bytes);
        let pad = (4 - (bytes.len() % 4)) % 4;
        for _ in 0..pad {
            self.buf.push(0);
        }
    }

    fn string(&mut self, s: &str) {
        self.opaque(s.as_bytes());
    }

    fn fh(&mut self, id: u64) {
        self.opaque(&id.to_be_bytes());
    }

    fn fattr3(&mut self, fileid: u64, attr: &StorageAttr) {
        let ftype = match attr.kind {
            FileKind::File => NF3REG,
            FileKind::Directory => NF3DIR,
            FileKind::Symlink => NF3LNK,
        };
        let mode = match attr.kind {
            FileKind::Directory => {
                if attr.readonly {
                    0o555
                } else {
                    0o777
                }
            }
            FileKind::Symlink => 0o777,
            FileKind::File => {
                if attr.readonly {
                    if attr.executable { 0o555 } else { 0o444 }
                } else if attr.executable {
                    0o777
                } else {
                    0o666
                }
            }
        };
        let nlink = if attr.kind == FileKind::Directory { 2 } else { 1 };
        let m_sec = (attr.modified_ms / 1000) as u32;
        let m_nsec = ((attr.modified_ms % 1000) * 1_000_000) as u32;
        let c_sec = (attr.created_ms / 1000) as u32;
        let c_nsec = ((attr.created_ms % 1000) * 1_000_000) as u32;

        self.u32(ftype);
        self.u32(mode);
        self.u32(nlink);
        self.u32(0); // uid
        self.u32(0); // gid
        self.u64(attr.size);
        self.u64(attr.size); // used
        self.u32(0); // rdev.specdata1
        self.u32(0); // rdev.specdata2
        self.u64(1); // fsid
        self.u64(fileid);
        self.u32(m_sec);
        self.u32(m_nsec); // atime
        self.u32(m_sec);
        self.u32(m_nsec); // mtime
        self.u32(c_sec);
        self.u32(c_nsec); // ctime
    }

    fn post_op_attr(&mut self, attr: Option<(u64, &StorageAttr)>) {
        if let Some((id, a)) = attr {
            self.u32(1);
            self.fattr3(id, a);
        } else {
            self.u32(0);
        }
    }

    fn wcc_none(&mut self) {
        self.u32(0); // pre_op_attr = none
        self.u32(0); // post_op_attr = none
    }

    fn wcc_post(&mut self, id: u64, attr: &StorageAttr) {
        self.u32(0); // pre_op_attr = none
        self.post_op_attr(Some((id, attr)));
    }

    fn wcc_opt(&mut self, attr: Option<(u64, &StorageAttr)>) {
        self.u32(0);
        self.post_op_attr(attr);
    }
}

#[allow(dead_code)]
fn _keep_perm_const() -> u32 {
    NFS3ERR_PERM
}
