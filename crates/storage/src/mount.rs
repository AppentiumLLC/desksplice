use crate::mesh::StorageMesh;
#[allow(unused_imports)]
use crate::nfs::NfsServer;
#[allow(unused_imports)]
use crate::webdav::WebDavServer;
use serde::{Deserialize, Serialize};
#[cfg(not(target_os = "windows"))]
use std::path::PathBuf;
use std::process::Command;
use tracing::{info, warn};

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
            let drive = self.status.mount_point.trim_end_matches('\\');
            let _ = Command::new("net")
                .args(["use", drive, "/delete", "/y"])
                .output();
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
        let server = match WebDavServer::start(mesh).await {
            Ok(s) => s,
            Err(err) => {
                // Fallback dummy status if loopback bind fails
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
        let drive = pick_windows_drive_letter(preferred_mount.as_deref());
        let drive_root = format!("{drive}\\");

        // Ensure WebClient service is awake (best-effort; ignores permission errors if already running).
        let _ = Command::new("sc").args(["start", "WebClient"]).output();
        let _ = Command::new("net")
            .args(["use", &drive, "/delete", "/y"])
            .output();

        let output = Command::new("net")
            .args(["use", &drive, &url])
            .output();

        let (mounted, error) = match output {
            Ok(out) if out.status.success() => {
                info!("mounted DeskSplice storage at {drive_root} -> {url}");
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
                        "Could not map {drive} automatically ({msg}). Ensure Windows 'WebClient' service is enabled, or open {url}."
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
        let server = match NfsServer::start(mesh).await {
            Ok(s) => s,
            Err(err) => {
                let dummy = NfsServer::start(StorageMesh::new()).await.unwrap();
                return Self {
                    backend: LocalBackend::Nfs(dummy),
                    status: MountStatus {
                        mounted: false,
                        mount_point: String::new(),
                        protocol: "NFSv3".into(),
                        local_url: String::new(),
                        error: Some(format!("failed to start local NFSv3 server: {err}")),
                    },
                };
            }
        };
        let port = server.port();
        let mount_dir = preferred_mount
            .map(PathBuf::from)
            .unwrap_or_else(default_macos_mount_point);
        let mount_str = mount_dir.to_string_lossy().to_string();
        let _ = std::fs::create_dir_all(&mount_dir);

        // Clean any stale mount from a previous crash before mounting.
        let _ = Command::new("umount").args(["-f", &mount_str]).output();

        let opts = format!(
            "vers=3,tcp,nolocks,port={port},mountport={port},soft,timeo=50,retrans=2,rsize=65536,wsize=65536"
        );
        let output = Command::new("mount_nfs")
            .args(["-o", &opts, "127.0.0.1:/", &mount_str])
            .output();

        let local_url = format!("nfs://127.0.0.1:{port}/");
        let (mounted, error) = match output {
            Ok(out) if out.status.success() => {
                info!("mounted DeskSplice storage at {mount_str} -> {local_url}");
                (true, None)
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                warn!("macos mount_nfs failed: {stderr}");
                (
                    false,
                    Some(format!("mount_nfs failed: {stderr}")),
                )
            }
            Err(err) => (false, Some(format!("failed to run mount_nfs: {err}"))),
        };

        Self {
            backend: LocalBackend::Nfs(server),
            status: MountStatus {
                mounted,
                mount_point: mount_str,
                protocol: "NFSv3".into(),
                local_url,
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
