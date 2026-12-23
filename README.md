# OneDesktop

Unify macOS, Windows, and Linux computers into a single seamless system over LAN (and remotely later).

## Architecture

- `crates/protocol` — binary wire protocol, physical `KeyCode`, input/video/file events, and multi-screen layout routing
- `crates/net` — mDNS LAN discovery, TLS 1.3 device identity, and QUIC transport (reliable control streams, low-latency input datagrams, multiplexed video & file streams)
- `crates/platform` — display bounds, native input capture (`CGEventTap` on macOS, `SetWindowsHookExW` on Windows), input injection, and clipboard sync
- `crates/media` — cross-platform screen & per-window capture (`xcap`), JPEG frame codec, and native `winit` + `wgpu` GPU viewer (including `--borderless` seamless window mode)
- `crates/daemon` — `onedesktopd` background daemon with edge-switching, live clipboard sync, screen/window streaming, file transfer, and persistent trusted peers (`config.toml`)
- `apps/desktop` — Tauri v2 + React control panel for visual screen arrangement and one-click peer actions

## Quick Start

On macOS, grant **Accessibility** and **Screen Recording** permissions to your terminal app (`System Settings → Privacy & Security`).

```bash
# 1. Start the host on Machine A (e.g. Windows PC to the right of your Mac)
cargo run -p onedesktop-daemon -- serve --port 41820 --peer-edge left

# 2. Save the peer once (optional — avoids passing --fingerprint every time)
cargo run -p onedesktop-daemon -- trust windows-pc <MACHINE_A_IP>:41820 <FINGERPRINT> --peer-edge right

# 3. Seamless mouse, keyboard & live clipboard sharing
cargo run -p onedesktop-daemon -- connect <MACHINE_A_IP>:41820 --peer-edge right

# 4. Pull Machine A's screen into a native GPU window on your desktop
cargo run -p onedesktop-daemon -- view <MACHINE_A_IP>:41820

# 5. List windows on Machine A and pull a single app window seamlessly (--borderless)
cargo run -p onedesktop-daemon -- windows <MACHINE_A_IP>:41820
cargo run -p onedesktop-daemon -- view <MACHINE_A_IP>:41820 --window <WINDOW_ID> --borderless

# 6. Send a file to Machine A (saved in ~/Downloads/OneDesktop)
cargo run -p onedesktop-daemon -- send-file <MACHINE_A_IP>:41820 ./path/to/file.zip
```

Press `Ctrl+Option+Esc` (macOS) or `Ctrl+Alt+Esc` (Windows) at any time for an instant local release.

## Desktop Control Panel

```bash
cd apps/desktop
npm install
npm run tauri dev
```
