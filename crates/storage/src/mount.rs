use crate::mesh::StorageMesh;
#[allow(unused_imports)]
use crate::nfs::NfsServer;
#[allow(unused_imports)]
use crate::webdav::WebDavServer;
#[cfg(target_os = "windows")]
use crate::winfsp_fs::WinFspMount;
use serde::{Deserialize, Serialize};
#[cfg(not(target_os = "windows"))]
use std::path::PathBuf;
use std::process::Command;
use tracing::{info, warn};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(target_os = "windows")]
fn win_cmd(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountStatus {
    pub mounted: bool,
    pub mount_point: String,
    pub protocol: String,
    pub local_url: String,
    pub error: Option<String>,
}

#[allow(dead_code)]
enum LocalBackend {
    WebDav(WebDavServer),
    Nfs(NfsServer),
    #[cfg(target_os = "windows")]
    WinFsp(WinFspMount),
}

pub struct MountHandle {
    backend: LocalBackend,
    status: MountStatus,
}

impl MountHandle {
    pub async fn mount_native(mesh: StorageMesh, preferred_mount: Option<String>) -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::mount_windows(mesh, preferred_mount).await
        }
        #[cfg(target_os = "macos")]
        {
            Self::mount_macos(mesh, preferred_mount).await
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::mount_linux(mesh, preferred_mount).await
        }
    }

    pub fn status(&self) -> MountStatus {
        self.status.clone()
    }

    pub fn unmount(&mut self) {
        if !self.status.mounted {
            return;
        }
        #[cfg(target_os = "windows")]
        {
            match &mut self.backend {
                LocalBackend::WinFsp(w) => w.stop(),
                _ => {
                    let drive = self.status.mount_point.trim_end_matches('\\');
                    let _ = win_cmd("net")
                        .args(["use", drive, "/delete", "/y"])
                        .output();
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            let mp = &self.status.mount_point;
            let ok = Command::new("diskutil")
                .args(["unmount", "force", mp])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                let _ = Command::new("umount").args(["-f", mp]).status();
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = Command::new("umount")
                .args(["-l", &self.status.mount_point])
                .status();
        }
        self.status.mounted = false;
        info!("unmounted DeskSplice storage at {}", self.status.mount_point);
    }

    #[cfg(target_os = "windows")]
    async fn mount_windows(mesh: StorageMesh, preferred_mount: Option<String>) -> Self {
        let drive = pick_windows_drive_letter(preferred_mount.as_deref());
        let drive_root = format!("{drive}\\");

        // Clear any stale WebDAV mapping on the target letter before trying WinFsp.
        let _ = win_cmd("net")
            .args(["use", &drive, "/delete", "/y"])
            .output();

        // Preferred path: WinFsp native NTFS disk (full fs.watch, Antigravity/VS Code/Git/Flutter support).
        let rt = tokio::runtime::Handle::current();
        match WinFspMount::start(mesh.clone(), &drive, rt) {
            Ok(winfsp_mount) => {
                return Self {
                    backend: LocalBackend::WinFsp(winfsp_mount),
                    status: MountStatus {
                        mounted: true,
                        mount_point: drive_root,
                        protocol: "WinFsp (NTFS)".into(),
                        local_url: String::new(),
                        error: None,
                    },
                };
            }
            Err(err) => {
                warn!("WinFsp unavailable ({err}); falling back to built-in WebDAV mount");
            }
        }

        let server = match WebDavServer::start(mesh).await {
            Ok(s) => s,
            Err(err) => {
                let dummy = WebDavServer::start(StorageMesh::new()).await.unwrap();
                return Self {
                    backend: LocalBackend::WebDav(dummy),
                    status: MountStatus {
                        mounted: false,
                        mount_point: String::new(),
                        protocol: "WebDAV".into(),
                        local_url: String::new(),
                        error: Some(format!("failed to start local WebDAV server: {err}")),
                    },
                };
            }
        };
        let url = server.url();
        let port = server.addr().port();
        let unc_target = format!(r"\\127.0.0.1@{port}\DavWWWRoot");

        // Using the UNC WebDAV form (\\127.0.0.1@port\DavWWWRoot) triggers the Windows
        // WebClient service automatically even when it is Stopped/Manual without Admin rights.
        let _ = win_cmd("net")
            .args(["use", &drive, "/delete", "/y"])
            .output();

        let mut output = win_cmd("net")
            .args(["use", &drive, &unc_target])
            .output();

        // If WebClient was cold-starting, retry once after a short pause.
        let first_ok = output.as_ref().map(|o| o.status.success()).unwrap_or(false);
        if !first_ok {
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            output = win_cmd("net")
                .args(["use", &drive, &unc_target])
                .output();
        }

        let (mounted, error) = match output {
            Ok(out) if out.status.success() => {
                // Give the mounted drive a friendly label in File Explorer (per-user HKCU, no admin needed).
                let reg_key = format!(
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\##127.0.0.1@{port}#DavWWWRoot"
                );
                let _ = win_cmd("reg")
                    .args([
                        "add",
                        &reg_key,
                        "/v",
                        "_LabelFromReg",
                        "/t",
                        "REG_SZ",
                        "/d",
                        "DeskSplice Storage",
                        "/f",
                    ])
                    .output();
                info!("mounted DeskSplice storage at {drive_root} -> {unc_target}");
                (true, None)
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let msg = if !stderr.is_empty() { stderr } else { stdout };
                warn!("windows net use mount failed: {msg}");
                (
                    false,
                    Some(format!(
                        "Could not map {drive} automatically ({msg}). Click Mount Drive to retry."
                    )),
                )
            }
            Err(err) => (false, Some(format!("failed to run net use: {err}"))),
        };

        Self {
            backend: LocalBackend::WebDav(server),
            status: MountStatus {
                mounted,
                mount_point: drive_root,
                protocol: "WebDAV".into(),
                local_url: url,
                error,
            },
        }
    }

    #[cfg(target_os = "macos")]
    async fn mount_macos(mesh: StorageMesh, preferred_mount: Option<String>) -> Self {
        let server = match WebDavServer::start(mesh).await {
            Ok(s) => s,
            Err(err) => {
                let dummy = WebDavServer::start(StorageMesh::new()).await.unwrap();
                return Self {
                    backend: LocalBackend::WebDav(dummy),
                    status: MountStatus {
                        mounted: false,
                        mount_point: String::new(),
                        protocol: "WebDAV".into(),
                        local_url: String::new(),
                        error: Some(format!("failed to start local WebDAV server: {err}")),
                    },
                };
            }
        };
        let url = server.url();
        let mount_dir = preferred_mount
            .map(PathBuf::from)
            .unwrap_or_else(default_macos_mount_point);
        let mount_str = mount_dir.to_string_lossy().to_string();
        let _ = std::fs::create_dir_all(&mount_dir);

        // Clean any stale mount from a previous crash before mounting.
        let _ = Command::new("diskutil")
            .args(["unmount", "force", &mount_str])
            .output();
        let _ = Command::new("umount").args(["-f", &mount_str]).output();

        // mount_webdav works natively on macOS without root/sudo or kernel extensions
        // and shows up directly in Finder.
        let output = Command::new("mount_webdav")
            .args(["-v", "DeskSplice", &url, &mount_str])
            .output();

        let (mounted, error) = match output {
            Ok(out) if out.status.success() => {
                info!("mounted DeskSplice storage at {mount_str} -> {url}");
                (true, None)
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let msg = if !stderr.is_empty() { stderr } else { stdout };
                warn!("macos mount_webdav failed: {msg}");
                (false, Some(format!("mount_webdav failed: {msg}")))
            }
            Err(err) => (false, Some(format!("failed to run mount_webdav: {err}"))),
        };

        Self {
            backend: LocalBackend::WebDav(server),
            status: MountStatus {
                mounted,
                mount_point: mount_str,
                protocol: "WebDAV".into(),
                local_url: url,
                error,
            },
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    async fn mount_linux(mesh: StorageMesh, preferred_mount: Option<String>) -> Self {
        let server = NfsServer::start(mesh).await.unwrap();
        let port = server.port();
        let mount_dir = preferred_mount
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join("DeskSplice"))
                    .unwrap_or_else(|| PathBuf::from("/tmp/DeskSplice"))
            });
        let _ = std::fs::create_dir_all(&mount_dir);
        let mount_str = mount_dir.to_string_lossy().to_string();
        let local_url = format!("nfs://127.0.0.1:{port}/");
        Self {
            backend: LocalBackend::Nfs(server),
            status: MountStatus {
                mounted: false,
                mount_point: mount_str,
                protocol: "NFSv3".into(),
                local_url,
                error: Some("Linux NFS mount requires root or FUSE; local NFS endpoint is ready".into()),
            },
        }
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        self.unmount();
        // Backend aborts on drop automatically.
        let _ = &self.backend;
    }
}

#[cfg(target_os = "windows")]
fn pick_windows_drive_letter(preferred: Option<&str>) -> String {
    if let Some(pref) = preferred {
        let trimmed = pref.trim().trim_end_matches('\\').to_uppercase();
        if trimmed.len() == 2 && trimmed.ends_with(':') {
            return trimmed;
        }
    }
    for letter in ['Z', 'Y', 'X', 'W', 'V', 'S', 'T'] {
        let candidate = format!("{letter}:\\");
        if !std::path::Path::new(&candidate).exists() {
            return format!("{letter}:");
        }
    }
    "Z:".to_string()
}

#[cfg(target_os = "macos")]
fn default_macos_mount_point() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("DeskSplice"))
        .unwrap_or_else(|| PathBuf::from("/tmp/DeskSplice"))
}
