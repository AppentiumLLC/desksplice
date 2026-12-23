# OneDesktop

Unify macOS, Windows, and Linux computers into a single seamless system over LAN (and remotely later).

## Architecture

- `crates/protocol` — binary wire protocol, physical `KeyCode`, input/control events, and multi-screen layout routing
- `crates/net` — mDNS LAN discovery, TLS 1.3 device identity, and QUIC transport (reliable control streams + low-latency input datagrams)
- `crates/platform` — display bounds, native input capture (`CGEventTap` on macOS, `SetWindowsHookExW` on Windows), input injection, and clipboard sync
- `crates/daemon` — `onedesktopd` background daemon with edge-switching and automatic bidirectional clipboard sync

## Roadmap

1. **Phase 1 (Current):** LAN discovery, encrypted QUIC transport, edge-triggered mouse/keyboard sharing, and live clipboard sync
2. **Phase 2:** Virtual displays (`CGVirtualDisplay` / Windows IDD) and hardware-encoded screen streaming (`wgpu` viewer)
3. **Phase 3:** Seamless per-window capture & borderless remote windows, file drag-and-drop, and audio routing
4. **Phase 4:** Tauri v2 tray & monitor-layout UI + remote P2P NAT traversal

## Quick Start

On macOS, grant **Accessibility** permission to your terminal app (`System Settings → Privacy & Security → Accessibility`) so `CGEventTap` can capture mouse and keyboard events.

```bash
# Machine A (e.g., Windows PC to the right of your Mac)
cargo run -p onedesktop-daemon -- serve --port 41820 --peer-edge left

# Machine B (e.g., Mac — move cursor past the right edge to control Machine A)
cargo run -p onedesktop-daemon -- connect <MACHINE_A_IP>:41820 --peer-edge right --fingerprint <FINGERPRINT>
```

Press `Ctrl+Option+Esc` (macOS) or `Ctrl+Alt+Esc` (Windows) at any time for an instant local release.
