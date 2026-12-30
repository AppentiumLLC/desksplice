#![cfg(target_os = "windows")]

use crate::mesh::{StorageMesh, VfsError};
use desksplice_protocol::{FileKind, StorageAttr};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock, mpsc};
use std::thread::JoinHandle;
use tracing::{info, warn};
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext,
    ModificationDescriptor, OpenFileInfo, VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, VolumeParams};
use winfsp::{FspError, FspInit, Result as FspResult, U16CStr};

const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;

const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FSP_CLEANUP_DELETE: u32 = 0x0000_0001;

// Windows NTSTATUS codes
const STATUS_END_OF_FILE: i32 = 0xC000_0011u32 as i32;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022u32 as i32;
const STATUS_OBJECT_NAME_INVALID: i32 = 0xC000_0033u32 as i32;
const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034u32 as i32;
const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035u32 as i32;
const STATUS_MEDIA_WRITE_PROTECTED: i32 = 0xC000_00A2u32 as i32;
const STATUS_FILE_IS_A_DIRECTORY: i32 = 0xC000_00BAu32 as i32;
const STATUS_UNEXPECTED_IO_ERROR: i32 = 0xC000_00E9u32 as i32;
const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101u32 as i32;
const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103u32 as i32;

// 100-nanosecond intervals between 1601-01-01 and 1970-01-01
const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;

static WINFSP_INIT: OnceLock<Result<FspInit, String>> = OnceLock::new();

fn ensure_winfsp_init() -> Result<(), String> {
    match WINFSP_INIT.get_or_init(|| {
        // Ensure standard WinFsp install bin directories are on PATH so delayload finds winfsp-x64.dll.
        let mut extra = Vec::new();
        for dir in [
            r"C:\Program Files (x86)\WinFsp\bin",
            r"C:\Program Files\WinFsp\bin",
        ] {
            if std::path::Path::new(dir).exists() {
                extra.push(dir);
            }
        }
        if !extra.is_empty() {
            let cur = std::env::var_os("PATH").unwrap_or_default();
            let mut new_path = std::ffi::OsString::from(extra.join(";"));
            if !cur.is_empty() {
                new_path.push(";");
                new_path.push(cur);
            }
            // SAFETY: called once under OnceLock before WinFsp LoadLibraryW.
            unsafe { std::env::set_var("PATH", new_path) };
        }
        winfsp::winfsp_init().map_err(|e| format!("{e:?}"))
    }) {
        Ok(_) => Ok(()),
        Err(e) => Err(e.clone()),
    }
}

pub struct WinFspMount {
    stop_tx: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl WinFspMount {
    pub fn start(
        mesh: StorageMesh,
        drive: &str,
        rt: tokio::runtime::Handle,
    ) -> Result<Self, String> {
        ensure_winfsp_init()?;
        let drive_owned = drive.trim_end_matches('\\').to_string();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let thread = std::thread::Builder::new()
            .name("desksplice-winfsp".into())
            .spawn(move || {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let drive_tag = drive_owned.trim_end_matches(':');
                let net_prefix = format!(r"\DeskSplice\{drive_tag}");
                let mut params = VolumeParams::new();
                params
                    .sector_size(4096)
                    .sectors_per_allocation_unit(1)
                    .max_component_length(255)
                    .volume_creation_time(unix_ms_to_filetime(now_ms))
                    .volume_serial_number(0x4453_504C)
                    .prefix(&net_prefix)
                    .filesystem_name("NTFS")
                    .case_preserved_names(true)
                    .unicode_on_disk(true)
                    .file_info_timeout(2000)
                    .irp_timeout(60_000)
                    .post_cleanup_when_modified_only(true)
                    .supports_posix_unlink_rename(true);

                let ctx = DeskSpliceWinFsp { mesh, rt };
                let mut host: FileSystemHost<DeskSpliceWinFsp> = match FileSystemHost::new(params, ctx) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("WinFsp FileSystemHost::new failed: {e}")));
                        return;
                    }
                };
                if let Err(e) = host.mount(drive_owned.as_str()) {
                    let _ = ready_tx.send(Err(format!("WinFsp mount({drive_owned}) failed: {e}")));
                    return;
                }
                if let Err(e) = host.start() {
                    host.unmount();
                    let _ = ready_tx.send(Err(format!("WinFsp start failed: {e}")));
                    return;
                }
                info!("WinFsp native NTFS volume mounted at {drive_owned}\\");
                let _ = ready_tx.send(Ok(()));

                // Block until unmount/stop requested.
                let _ = stop_rx.recv();
                host.stop();
                host.unmount();
                info!("WinFsp native volume at {drive_owned}\\ unmounted");
            })
            .map_err(|e| format!("failed to spawn WinFsp thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_tx: Some(stop_tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(e) => {
                let _ = thread.join();
                Err(format!("WinFsp startup aborted: {e}"))
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WinFspMount {
    fn drop(&mut self) {
        self.stop();
    }
}

struct WinFspHandle {
    path: RwLock<String>,
    is_dir: AtomicBool,
    delete_on_close: AtomicBool,
    dir_buffer: DirBuffer,
}

impl WinFspHandle {
    fn new(path: String, is_dir: bool) -> Self {
        Self {
            path: RwLock::new(path),
            is_dir: AtomicBool::new(is_dir),
            delete_on_close: AtomicBool::new(false),
            dir_buffer: DirBuffer::new(),
        }
    }

    fn current_path(&self) -> String {
        self.path.read().unwrap().clone()
    }
}

struct DeskSpliceWinFsp {
    mesh: StorageMesh,
    rt: tokio::runtime::Handle,
}

impl FileSystemContext for DeskSpliceWinFsp {
    type FileContext = WinFspHandle;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> FspResult<FileSecurity> {
        let path = win_to_mesh_path(file_name);
        let attr = self.rt.block_on(self.mesh.stat(&path)).map_err(vfs_to_fsp)?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: attr_to_win_flags(&attr),
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> FspResult<Self::FileContext> {
        let path = win_to_mesh_path(file_name);
        let attr = self.rt.block_on(self.mesh.stat(&path)).map_err(vfs_to_fsp)?;
        fill_file_info(&attr, &path, file_info.as_mut());
        Ok(WinFspHandle::new(path, attr.kind == FileKind::Directory))
    }

    fn close(&self, _context: Self::FileContext) {}

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        _file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> FspResult<Self::FileContext> {
        let path = win_to_mesh_path(file_name);
        let is_dir = (create_options & FILE_DIRECTORY_FILE) != 0;
        let attr = if is_dir {
            self.rt.block_on(self.mesh.mkdir(&path)).map_err(vfs_to_fsp)?
        } else {
            self.rt
                .block_on(self.mesh.create_file(&path, true))
                .map_err(vfs_to_fsp)?
        };
        fill_file_info(&attr, &path, file_info.as_mut());
        Ok(WinFspHandle::new(path, is_dir))
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> FspResult<()> {
        let path = context.current_path();
        let attr = self
            .rt
            .block_on(self.mesh.truncate(&path, 0))
            .map_err(vfs_to_fsp)?;
        fill_file_info(&attr, &path, file_info);
        Ok(())
    }

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        let should_delete =
            (flags & FSP_CLEANUP_DELETE) != 0 || context.delete_on_close.load(Ordering::SeqCst);
        if should_delete {
            let path = context.current_path();
            if let Err(err) = self.rt.block_on(self.mesh.remove(&path, true)) {
                warn!("winfsp cleanup delete failed for '{path}': {err}");
            }
        }
    }

    fn flush(&self, context: Option<&Self::FileContext>, file_info: &mut FileInfo) -> FspResult<()> {
        if let Some(ctx) = context {
            let path = ctx.current_path();
            if let Ok(attr) = self.rt.block_on(self.mesh.stat(&path)) {
                fill_file_info(&attr, &path, file_info);
            }
        }
        Ok(())
    }

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> FspResult<()> {
        let path = context.current_path();
        let attr = self.rt.block_on(self.mesh.stat(&path)).map_err(vfs_to_fsp)?;
        fill_file_info(&attr, &path, file_info);
        Ok(())
    }

    fn get_security(
        &self,
        _context: &Self::FileContext,
        _security_descriptor: Option<&mut [c_void]>,
    ) -> FspResult<u64> {
        Ok(0)
    }

    fn set_security(
        &self,
        _context: &Self::FileContext,
        _security_information: u32,
        _modification_descriptor: ModificationDescriptor,
    ) -> FspResult<()> {
        Ok(())
    }

    fn read(&self, context: &Self::FileContext, buffer: &mut [u8], offset: u64) -> FspResult<u32> {
        let path = context.current_path();
        let (data, eof) = self
            .rt
            .block_on(self.mesh.read(&path, offset, buffer.len() as u32))
            .map_err(vfs_to_fsp)?;
        if data.is_empty() && eof {
            return Err(FspError::NTSTATUS(STATUS_END_OF_FILE));
        }
        let n = data.len().min(buffer.len());
        buffer[..n].copy_from_slice(&data[..n]);
        Ok(n as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> FspResult<u32> {
        let path = context.current_path();
        let actual_offset = if write_to_eof {
            self.rt
                .block_on(self.mesh.stat(&path))
                .map(|a| a.size)
                .unwrap_or(offset)
        } else {
            offset
        };
        let to_write = if constrained_io {
            let cur_size = self
                .rt
                .block_on(self.mesh.stat(&path))
                .map(|a| a.size)
                .unwrap_or(0);
            if actual_offset >= cur_size {
                return Ok(0);
            }
            let max_len = (cur_size - actual_offset) as usize;
            &buffer[..buffer.len().min(max_len)]
        } else {
            buffer
        };
        let (written, attr) = self
            .rt
            .block_on(self.mesh.write(&path, actual_offset, to_write, false))
            .map_err(vfs_to_fsp)?;
        fill_file_info(&attr, &path, file_info);
        Ok(written)
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> FspResult<()> {
        let path = context.current_path();
        if !set_allocation_size {
            let attr = self
                .rt
                .block_on(self.mesh.truncate(&path, new_size))
                .map_err(vfs_to_fsp)?;
            fill_file_info(&attr, &path, file_info);
        } else if let Ok(attr) = self.rt.block_on(self.mesh.stat(&path)) {
            fill_file_info(&attr, &path, file_info);
        }
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _creation_time: u64,
        _last_access_time: u64,
        last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> FspResult<()> {
        let path = context.current_path();
        if last_write_time != 0 && last_write_time != u64::MAX {
            let ms = filetime_to_unix_ms(last_write_time);
            if let Ok(attr) = self.rt.block_on(self.mesh.set_modified(&path, ms)) {
                fill_file_info(&attr, &path, file_info);
                return Ok(());
            }
        }
        if let Ok(attr) = self.rt.block_on(self.mesh.stat(&path)) {
            fill_file_info(&attr, &path, file_info);
        }
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> FspResult<()> {
        if delete_file && context.is_dir.load(Ordering::SeqCst) {
            let path = context.current_path();
            if let Ok(entries) = self.rt.block_on(self.mesh.readdir(&path))
                && !entries.is_empty()
            {
                return Err(FspError::NTSTATUS(STATUS_DIRECTORY_NOT_EMPTY));
            }
        }
        context.delete_on_close.store(delete_file, Ordering::SeqCst);
        Ok(())
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> FspResult<()> {
        let from = win_to_mesh_path(file_name);
        let to = win_to_mesh_path(new_file_name);
        let res = self
            .rt
            .block_on(self.mesh.rename(&from, &to, replace_if_exists));
        if let Err(ref e) = res {
            warn!("winfsp rename failed: from='{from}' to='{to}' replace={replace_if_exists} err={e}");
        }
        res.map_err(vfs_to_fsp)?;
        *context.path.write().unwrap() = to;
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> FspResult<u32> {
        let path = context.current_path();
        if let Ok(dir_buf) = context.dir_buffer.acquire(marker.is_none(), None) {
            if !path.is_empty() {
                if let Ok(self_attr) = self.rt.block_on(self.mesh.stat(&path)) {
                    let mut dot = DirInfo::<255>::new();
                    let _ = dot.set_name(".");
                    fill_file_info(&self_attr, &path, dot.file_info_mut());
                    let _ = dir_buf.write(&mut dot);

                    let parent = match path.rsplit_once('/') {
                        Some((p, _)) => p.to_string(),
                        None => String::new(),
                    };
                    let mut dotdot = DirInfo::<255>::new();
                    let _ = dotdot.set_name("..");
                    fill_file_info(&self_attr, &parent, dotdot.file_info_mut());
                    let _ = dir_buf.write(&mut dotdot);
                }
            }

            let entries = self
                .rt
                .block_on(self.mesh.readdir(&path))
                .map_err(vfs_to_fsp)?;
            for entry in entries {
                let child_path = if path.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{path}/{}", entry.name)
                };
                let mut info = DirInfo::<255>::new();
                if info.set_name(&entry.name).is_ok() {
                    fill_file_info(&entry.attr, &child_path, info.file_info_mut());
                    if dir_buf.write(&mut info).is_err() {
                        break;
                    }
                }
            }
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> FspResult<()> {
        let (total, free) = self.mesh.fs_stats();
        out_volume_info.total_size = total;
        out_volume_info.free_size = free;
        out_volume_info.set_volume_label("DeskSplice Storage");
        Ok(())
    }
}

fn win_to_mesh_path(name: &U16CStr) -> String {
    let s = name.to_string_lossy();
    s.replace('\\', "/").trim_matches('/').to_string()
}

fn attr_to_win_flags(attr: &StorageAttr) -> u32 {
    let mut flags = match attr.kind {
        FileKind::Directory => FILE_ATTRIBUTE_DIRECTORY,
        FileKind::File | FileKind::Symlink => FILE_ATTRIBUTE_NORMAL,
    };
    if attr.readonly && attr.kind != FileKind::Directory {
        flags |= FILE_ATTRIBUTE_READONLY;
    }
    flags
}

fn fill_file_info(attr: &StorageAttr, path: &str, out: &mut FileInfo) {
    out.file_attributes = attr_to_win_flags(attr);
    out.reparse_tag = 0;
    out.file_size = attr.size;
    out.allocation_size = (attr.size + 4095) & !4095;
    let mtime = unix_ms_to_filetime(attr.modified_ms);
    let ctime = unix_ms_to_filetime(attr.created_ms);
    out.creation_time = ctime;
    out.last_access_time = mtime;
    out.last_write_time = mtime;
    out.change_time = mtime;
    out.index_number = hash_path(path);
    out.hard_links = 0;
    out.ea_size = 0;
}

fn unix_ms_to_filetime(ms: u64) -> u64 {
    WINDOWS_EPOCH_DIFF_100NS.saturating_add(ms.saturating_mul(10_000))
}

fn filetime_to_unix_ms(ft: u64) -> u64 {
    ft.saturating_sub(WINDOWS_EPOCH_DIFF_100NS) / 10_000
}

fn hash_path(path: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    h.finish()
}

fn vfs_to_fsp(err: VfsError) -> FspError {
    let status = match err {
        VfsError::NotFound(_) => STATUS_OBJECT_NAME_NOT_FOUND,
        VfsError::PermissionDenied(_) => STATUS_ACCESS_DENIED,
        VfsError::AlreadyExists(_) => STATUS_OBJECT_NAME_COLLISION,
        VfsError::NotDirectory(_) => STATUS_NOT_A_DIRECTORY,
        VfsError::IsDirectory(_) => STATUS_FILE_IS_A_DIRECTORY,
        VfsError::NotEmpty(_) => STATUS_DIRECTORY_NOT_EMPTY,
        VfsError::ReadOnly(_) => STATUS_MEDIA_WRITE_PROTECTED,
        VfsError::InvalidPath(_) => STATUS_OBJECT_NAME_INVALID,
        VfsError::Io(_) => STATUS_UNEXPECTED_IO_ERROR,
    };
    FspError::NTSTATUS(status)
}
