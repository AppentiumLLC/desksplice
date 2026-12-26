# DeskSplice

Unify your macOS, Windows, and Linux computers into a single seamless desktop system over LAN (or Tailscale/VPN). ([desksplice.com](https://desksplice.com))

## Features

- **GUI-First Native Desktop App (`apps/desktop`)** — Tauri v2 + React control panel with system tray, live LAN radar, drag-and-drop screen arrangement canvas, and 1-click invite-link pairing (`desksplice://name@ip:41820?fp=...`).
- **Simultaneous Multi-Computer Input Sharing** — connect multiple computers at once (e.g. Windows PC on Right, Laptop on Left). Move your cursor past any linked screen edge to seamlessly control that machine with ultra-low-latency QUIC datagrams.
- **Live Text & Image Clipboard Sync** — copy text or screenshots on any connected computer and paste immediately on any other.
- **H.264 Screen, 2nd-Monitor & Seamless Window Streaming** — pull a remote computer's full screen into a GPU-accelerated window (`wgpu`), turn a laptop into a fullscreen **2nd Monitor**, or pull individual remote app windows seamlessly (`--borderless`, `Alt+Drag` to reposition).
- **Encrypted QUIC File Transfer** — drag-and-drop any file onto the DeskSplice window or click **File** to send directly to the peer's `~/Downloads/DeskSplice/`.
- **Persistent Identity & Auto-Connect** — stable TLS 1.3 device certificates (`~/.config/desksplice/`) and automatic background reconnection.

## Workspace Layout

- `crates/protocol` — binary wire protocol (`postcard`), physical `KeyCode`, input/video/file messages, layout map
- `crates/net` — mDNS LAN discovery, persistent TLS 1.3 identity, QUIC transport (keep-alive, datagrams, multiplexed video & file streams)
- `crates/platform` — display geometry, macOS `CGEventTap` + permission checks, Windows `SetWindowsHookExW`, input injection, text & PNG clipboard
- `crates/media` — cross-platform screen & per-window capture (`xcap`), H.264 codec (`openh264`) with HiDPI downscaling, native `winit` + `wgpu` viewer
- `crates/daemon` — reusable `HubController`, `session`, `config`, and `deskspliced` CLI/sidecar binary
- `apps/desktop` — Tauri v2 native GUI app

## Running & Building

### Development (GUI App)

```bash
cd apps/desktop
npm install
npm run tauri dev
```

### Build Standalone Installers

- **macOS (`.app` / `.dmg`):** `./scripts/build-desktop.sh`
- **Windows (`.msi` / `.exe`):** `.\scripts\build-desktop.ps1`

### Auto-Build via GitHub Actions

- Pushing to `main` builds macOS (`.dmg`) and Windows (`.exe`/`.msi`) installers automatically (with `deskspliced` bundled inside) and uploads them as downloadable **Actions Artifacts**.
- Pushing a version tag publishes a **GitHub Release** with the installers attached:

```bash
git tag v0.1.0 && git push origin main --tags
```

### Permissions & Shortcuts

- **macOS:** Enable **Accessibility** and **Screen Recording** (the app shows a one-click banner if either is missing).
- **Emergency Input Release:** `Ctrl+Option+Esc` (macOS) or `Ctrl+Alt+Esc` (Windows).
- **Move Seamless Remote Window:** `Alt/Option + Left-Click Drag`.
- **Toggle Fullscreen / Close Viewer:** `F11` (toggle fullscreen), `Ctrl+Alt+Q` or `Cmd+Option+Q` (close viewer).
