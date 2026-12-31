import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";

type Edge = "Left" | "Right" | "Top" | "Bottom";

interface PermissionStatus {
  accessibility: boolean;
  screen_recording: boolean;
}

interface IncomingClient {
  id: string;
  name: string;
  addr: string;
  os: string;
  streaming: boolean;
}

interface LocalStatus {
  device_id: string;
  name: string;
  os: string;
  width: number;
  height: number;
  port: number;
  fingerprint: string;
  invite_uri: string;
  host_running: boolean;
  is_elevated: boolean;
  stream_fps: number;
  stream_quality: number;
  permissions: PermissionStatus;
  connected_edges: Partial<Record<Edge, string>>;
  peer_latencies: Partial<Record<Edge, number>>;
  incoming_clients: IncomingClient[];
}

interface LanPeer {
  name: string;
  device_id: string;
  addr: string;
  fingerprint: string;
}

interface TrustedPeer {
  name: string;
  addr: string;
  fingerprint: string;
  edge: Edge;
  auto_connect: boolean;
  auto_connect_storage?: boolean;
  swap_cmd_ctrl: boolean;
  reverse_scroll: boolean;
  allow_elevated: boolean;
}

interface RemoteMonitor {
  index: number;
  name: string;
  is_primary: boolean;
  rect: { x: number; y: number; width: number; height: number };
}

interface RemoteWindow {
  id: number;
  title: string;
  app: string;
  rect: { x: number; y: number; width: number; height: number };
}

interface LocalShareStatus {
  id: string;
  name: string;
  path: string;
  read_only: boolean;
  accessible: boolean;
  error?: string | null;
}

interface ShareInfo {
  id: string;
  name: string;
  read_only: boolean;
  total_bytes: number;
  free_bytes: number;
}

interface RemotePeerShares {
  peer_name: string;
  shares: ShareInfo[];
  status: "syncing" | "ready" | "reconnecting" | "error";
  error?: string | null;
  last_synced_ms?: number | null;
}

interface MountStatus {
  mounted: boolean;
  mount_point: string;
  protocol: string;
  local_url: string;
  error?: string | null;
}

interface StoragePeerConnInfo {
  peer_name: string;
  addr: string;
  remote_name?: string | null;
  connected: boolean;
  reconnecting: boolean;
  latency_ms?: number | null;
}

interface StorageStatus {
  mount: MountStatus;
  local_shares: LocalShareStatus[];
  remote_peers: RemotePeerShares[];
  storage_connections: Record<string, StoragePeerConnInfo>;
  active_storage_peers: number;
}

const EDGE_SLOTS: { edge: Edge; gridArea: string }[] = [
  { edge: "Top", gridArea: "1 / 2" },
  { edge: "Left", gridArea: "2 / 1" },
  { edge: "Right", gridArea: "2 / 3" },
  { edge: "Bottom", gridArea: "3 / 2" },
];

export default function App() {
  const [local, setLocal] = useState<LocalStatus | null>(null);
  const [lanPeers, setLanPeers] = useState<LanPeer[]>([]);
  const [peers, setPeers] = useState<TrustedPeer[]>([]);
  const [selectedPeer, setSelectedPeer] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [addr, setAddr] = useState("");
  const [fingerprint, setFingerprint] = useState("");
  const [inviteInput, setInviteInput] = useState("");
  const [edge, setEdge] = useState<Edge>("Right");
  const [fps, setFps] = useState(30);
  const [quality, setQuality] = useState(70);
  const settingsLoadedRef = useRef(false);
  const [statusMsg, setStatusMsg] = useState("");
  const [activity, setActivity] = useState<string[]>([]);
  const [thumbnails, setThumbnails] = useState<Partial<Record<Edge, string>>>({});
  const [storage, setStorage] = useState<StorageStatus | null>(null);
  const [storageError, setStorageError] = useState<string | null>(null);
  const [refreshingShares, setRefreshingShares] = useState(false);
  const [windowPicker, setWindowPicker] = useState<{
    peer: TrustedPeer;
    monitors: RemoteMonitor[];
    windows: RemoteWindow[];
  } | null>(null);

  function logEvent(message: string) {
    const time = new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
    setStatusMsg(message);
    setActivity((prev) => [`[${time}] ${message}`, ...prev].slice(0, 8));
  }

  async function refresh() {
    try {
      const [info, saved, nearby, storageStatus] = await Promise.all([
        invoke<LocalStatus>("get_status"),
        invoke<TrustedPeer[]>("list_trusted_peers"),
        invoke<LanPeer[]>("list_lan_peers"),
        invoke<StorageStatus>("get_storage_status"),
      ]);
      setLocal(info);
      setPeers(saved);
      setLanPeers(nearby);
      setStorage(storageStatus);
      if (!settingsLoadedRef.current) {
        setFps(info.stream_fps || 30);
        setQuality(info.stream_quality || 70);
        settingsLoadedRef.current = true;
      }
      if (Object.keys(info.connected_edges).length > 0) {
        const thumbs = await invoke<Partial<Record<Edge, string>>>("get_peer_thumbnails");
        setThumbnails(thumbs);
      } else {
        setThumbnails({});
      }
      if (!selectedPeer && saved.length > 0) {
        setSelectedPeer(saved[0].name);
      }
    } catch (err) {
      setStatusMsg(`Refresh error: ${err}`);
    }
  }

  useEffect(() => {
    refresh();
    const timer = setInterval(() => {
      if (!document.hidden) {
        refresh();
      }
    }, 2500);
    const onVisibilityChange = () => {
      if (!document.hidden) {
        refresh();
      }
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, []);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    getCurrentWebview()
      .onDragDropEvent(async (event) => {
        if (event.payload.type !== "drop" || event.payload.paths.length === 0) return;
        const target = peers.find((p) => p.name === selectedPeer) ?? peers[0];
        if (!target) {
          logEvent("Add a computer first before dropping files.");
          return;
        }
        for (const filePath of event.payload.paths) {
          logEvent(`Sending ${filePath.split(/[\\/]/).pop()} to ${target.name}...`);
          try {
            const res = await invoke<string>("send_file_to_peer", {
              addr: target.addr,
              path: filePath,
              fingerprint: target.fingerprint || null,
            });
            logEvent(`${res} → ${target.name}`);
          } catch (err) {
            logEvent(`File transfer failed: ${err}`);
          }
        }
      })
      .then((fn) => {
        unlisten = fn;
      })
      .catch(() => {});
    return () => {
      if (unlisten) unlisten();
    };
  }, [peers, selectedPeer]);

  async function savePeer(e: React.FormEvent) {
    e.preventDefault();
    if (!name.trim() || !addr.trim()) return;
    const rawAddr = addr.trim();
    const normalizedAddr = rawAddr.includes(":") ? rawAddr : `${rawAddr}:41820`;
    try {
      await invoke("save_trusted_peer", {
        peer: {
          name: name.trim(),
          addr: normalizedAddr,
          fingerprint: fingerprint.trim(),
          edge,
          auto_connect: false,
          auto_connect_storage: false,
          swap_cmd_ctrl: true,
          reverse_scroll: false,
          allow_elevated: false,
        },
      });
      setName("");
      setAddr("");
      setFingerprint("");
      logEvent(`Saved ${name.trim()} (${normalizedAddr}) on ${edge} edge`);
      await refresh();
    } catch (err) {
      logEvent(`Save failed: ${err}`);
    }
  }

  async function addFromLan(lan: LanPeer) {
    try {
      await invoke("save_trusted_peer", {
        peer: {
          name: lan.name,
          addr: lan.addr,
          fingerprint: lan.fingerprint || "",
          edge,
          auto_connect: false,
          auto_connect_storage: false,
          swap_cmd_ctrl: true,
          reverse_scroll: false,
          allow_elevated: false,
        },
      });
      setSelectedPeer(lan.name);
      logEvent(
        lan.fingerprint
          ? `Added ${lan.name} (${lan.addr}) on ${edge} edge with verified fingerprint`
          : `Added ${lan.name} (${lan.addr}) on ${edge} edge (fingerprint will pin on connect)`,
      );
      await refresh();
    } catch (err) {
      logEvent(`Add failed: ${err}`);
    }
  }

  async function movePeerToEdge(peer: TrustedPeer, newEdge: Edge) {
    try {
      await invoke("save_trusted_peer", { peer: { ...peer, edge: newEdge } });
      logEvent(`Moved ${peer.name} to ${newEdge} edge`);
      await refresh();
    } catch (err) {
      logEvent(`Move failed: ${err}`);
    }
  }

  async function removePeer(peerName: string) {
    await invoke("remove_trusted_peer", { name: peerName });
    logEvent(`Removed ${peerName}`);
    await refresh();
  }

  async function connectPeer(peer: TrustedPeer) {
    logEvent(`Connecting to ${peer.name}...`);
    try {
      await invoke("connect_peer", {
        addr: peer.addr,
        edge: peer.edge,
        fingerprint: peer.fingerprint || null,
        swapCmdCtrl: peer.swap_cmd_ctrl,
        reverseScroll: peer.reverse_scroll ?? false,
        allowElevated: Boolean(peer.allow_elevated),
      });
      logEvent(`Connected to ${peer.name} — move cursor past ${peer.edge} edge`);
      await refresh();
    } catch (err) {
      logEvent(`Connect failed: ${err}`);
    }
  }

  async function disconnectEdge(peerEdge: Edge) {
    await invoke("disconnect_edge", { edge: peerEdge });
    logEvent(`Disconnected ${peerEdge} edge (shared disks unaffected)`);
    await refresh();
  }

  async function connectStoragePeer(peer: TrustedPeer) {
    setStorageError(null);
    logEvent(`Connecting storage to ${peer.name}...`);
    try {
      await invoke("connect_storage_peer", {
        name: peer.name,
        addr: peer.addr,
        fingerprint: peer.fingerprint || null,
      });
      logEvent(`Storage connected to ${peer.name}`);
      await refresh();
    } catch (err) {
      const msg = `Storage connect failed (${peer.name}): ${err}`;
      setStorageError(msg);
      logEvent(msg);
    }
  }

  async function disconnectStoragePeer(peer: TrustedPeer) {
    setStorageError(null);
    try {
      await invoke("disconnect_storage_peer", { name: peer.name });
      logEvent(`Disconnected storage from ${peer.name} (screen edge unaffected)`);
      await refresh();
    } catch (err) {
      const msg = `Storage disconnect failed: ${err}`;
      setStorageError(msg);
      logEvent(msg);
    }
  }

  async function toggleStorageAutoConnect(peer: TrustedPeer) {
    const next = !peer.auto_connect_storage;
    try {
      await invoke("set_storage_auto_connect", { name: peer.name, enabled: next });
      logEvent(`${next ? "Enabled" : "Disabled"} Auto storage connect for ${peer.name}`);
      await refresh();
    } catch (err) {
      const msg = `Could not update storage auto-connect: ${err}`;
      setStorageError(msg);
      logEvent(msg);
    }
  }

  async function openScreen(
    peer: TrustedPeer,
    windowId?: number,
    borderless = false,
    fullscreen = false,
    monitorIndex?: number,
  ) {
    try {
      await invoke("open_remote_viewer", {
        addr: peer.addr,
        windowId: windowId ?? null,
        monitorIndex: monitorIndex ?? null,
        borderless,
        fullscreen,
        fps,
        quality,
        fingerprint: peer.fingerprint || null,
        reverseScroll: peer.reverse_scroll ?? false,
      });
      logEvent(
        fullscreen
          ? `Opened ${peer.name}${monitorIndex !== undefined ? ` monitor #${monitorIndex + 1}` : ""} in 2nd Monitor fullscreen mode (F11 / Ctrl+Alt+Q to exit)`
          : windowId
            ? `Pulled window #${windowId} from ${peer.name} (Alt+Drag to move)`
            : `Opened screen viewer for ${peer.name}${monitorIndex !== undefined ? ` monitor #${monitorIndex + 1}` : ""} (${fps} fps)`,
      );
    } catch (err) {
      logEvent(`Viewer failed: ${err}`);
    }
  }

  async function addStorageShare() {
    setStorageError(null);
    try {
      const added = await invoke<LocalShareStatus | null>("pick_and_add_share", { readOnly: false });
      if (added) {
        logEvent(`Shared "${added.name}" across connected devices`);
        await refresh();
      }
    } catch (err) {
      const msg = `Share failed: ${err}`;
      setStorageError(msg);
      logEvent(msg);
    }
  }

  async function removeStorageShare(id: string) {
    setStorageError(null);
    try {
      await invoke("remove_share", { id });
      logEvent(`Stopped sharing "${id}"`);
      await refresh();
    } catch (err) {
      const msg = `Remove share failed: ${err}`;
      setStorageError(msg);
      logEvent(msg);
    }
  }

  async function toggleShareReadOnly(share: LocalShareStatus) {
    setStorageError(null);
    try {
      await invoke("toggle_share_readonly", { id: share.id, readOnly: !share.read_only });
      logEvent(`"${share.name}" is now ${!share.read_only ? "Read-Only" : "Read-Write"}`);
      await refresh();
    } catch (err) {
      const msg = `Update share failed: ${err}`;
      setStorageError(msg);
      logEvent(msg);
    }
  }

  async function refreshRemoteShares() {
    setRefreshingShares(true);
    setStorageError(null);
    try {
      const updated = await invoke<StorageStatus>("refresh_remote_shares");
      setStorage(updated);
      const failed = updated.remote_peers.filter((p) => p.status === "error");
      if (failed.length > 0) {
        const msg = failed
          .map((p) => `${p.peer_name}: ${p.error || "storage sync failed"}`)
          .join(" · ");
        setStorageError(msg);
        logEvent(`Refresh shares error — ${msg}`);
      } else {
        const totalShares = updated.remote_peers.reduce((sum, p) => sum + p.shares.length, 0);
        logEvent(`Synced ${totalShares} shared folder(s) from ${updated.remote_peers.length} connected device(s)`);
      }
    } catch (err) {
      const msg = `Refresh shares failed: ${err}`;
      setStorageError(msg);
      logEvent(msg);
    } finally {
      setRefreshingShares(false);
    }
  }

  async function mountOrRemountStorage() {
    setStorageError(null);
    try {
      logEvent("Mounting DeskSplice native drive...");
      const res = await invoke<MountStatus>("remount_storage", { mountPoint: null });
      if (!res.mounted) {
        setStorageError(res.error || "Mount did not complete");
      }
      logEvent(
        res.mounted
          ? `Mounted native drive at ${res.mount_point} (${res.protocol})`
          : res.error || "Mount did not complete",
      );
      await refresh();
    } catch (err) {
      const msg = `Mount failed: ${err}`;
      setStorageError(msg);
      logEvent(msg);
    }
  }

  async function openMountedStorage(subpath?: string) {
    setStorageError(null);
    try {
      await invoke("open_mounted_storage", { subpath: subpath ?? null });
      await refresh();
    } catch (err) {
      const msg = `Open drive failed: ${err}`;
      setStorageError(msg);
      logEvent(msg);
    }
  }

  async function pickAndSendFile(peer: TrustedPeer) {
    try {
      const res = await invoke<string | null>("pick_and_send_file", {
        addr: peer.addr,
        fingerprint: peer.fingerprint || null,
      });
      if (res) logEvent(`${res} → ${peer.name}`);
    } catch (err) {
      logEvent(`File send failed: ${err}`);
    }
  }

  async function browseWindows(peer: TrustedPeer) {
    logEvent(`Fetching monitors & open windows from ${peer.name}...`);
    try {
      const [windows, monitors] = await Promise.all([
        invoke<RemoteWindow[]>("list_remote_windows", {
          addr: peer.addr,
          fingerprint: peer.fingerprint || null,
        }),
        invoke<RemoteMonitor[]>("list_remote_monitors", {
          addr: peer.addr,
          fingerprint: peer.fingerprint || null,
        }).catch(() => [] as RemoteMonitor[]),
      ]);
      setWindowPicker({ peer, monitors, windows });
      logEvent(`Loaded ${monitors.length} monitors & ${windows.length} windows from ${peer.name}`);
    } catch (err) {
      logEvent(`Could not list windows: ${err}`);
    }
  }

  async function copyInvite() {
    if (!local) return;
    await navigator.clipboard.writeText(local.invite_uri || local.fingerprint);
    logEvent("Copied invite link — paste it on your other computer to pair");
  }

  async function pairByInvite(e: React.FormEvent) {
    e.preventDefault();
    if (!inviteInput.trim()) return;
    try {
      const peer = await invoke<TrustedPeer>("add_from_invite", {
        uri: inviteInput.trim(),
        edge,
      });
      setInviteInput("");
      setSelectedPeer(peer.name);
      logEvent(`Paired ${peer.name} (${peer.addr}) on ${edge} edge · FP ${peer.fingerprint}`);
      await refresh();
    } catch (err) {
      logEvent(`${err}`);
    }
  }

  async function toggleAutoConnect(peer: TrustedPeer) {
    await invoke("save_trusted_peer", {
      peer: { ...peer, auto_connect: !peer.auto_connect },
    });
    await refresh();
  }

  async function toggleSwapCmdCtrl(peer: TrustedPeer) {
    await invoke("save_trusted_peer", {
      peer: { ...peer, swap_cmd_ctrl: !peer.swap_cmd_ctrl },
    });
    logEvent(`${!peer.swap_cmd_ctrl ? "Enabled" : "Disabled"} Cmd↔Ctrl swap for ${peer.name}`);
    await refresh();
  }

  async function toggleReverseScroll(peer: TrustedPeer) {
    const next = !peer.reverse_scroll;
    await invoke("save_trusted_peer", {
      peer: { ...peer, reverse_scroll: next },
    });
    logEvent(`${next ? "Enabled" : "Disabled"} Reverse Scroll for ${peer.name}`);
    await refresh();
  }

  async function toggleAllowElevated(peer: TrustedPeer) {
    const next = !peer.allow_elevated;
    await invoke("save_trusted_peer", {
      peer: { ...peer, allow_elevated: next },
    });
    if (local?.connected_edges?.[peer.edge] === peer.addr) {
      await invoke("set_peer_elevated", { edge: peer.edge, allow: next });
    }
    logEvent(`${next ? "Enabled" : "Disabled"} Admin/UAC control for ${peer.name}`);
    await refresh();
  }

  async function runAsAdmin() {
    try {
      await invoke("relaunch_as_admin");
    } catch (err) {
      logEvent(`Could not relaunch as Admin: ${err}`);
    }
  }

  async function updateStreamSettings(nextFps: number, nextQuality: number) {
    setFps(nextFps);
    setQuality(nextQuality);
    try {
      await invoke("save_stream_settings", { fps: nextFps, quality: nextQuality });
    } catch (err) {
      logEvent(`Could not save stream settings: ${err}`);
    }
  }

  async function disconnectIncoming(client: IncomingClient) {
    await invoke("disconnect_incoming", { id: client.id });
    logEvent(`Disconnected incoming session from ${client.name}`);
    await refresh();
  }

  const peerAt = (slotEdge: Edge) => peers.find((p) => p.edge === slotEdge);
  const connectedCount = Object.keys(local?.connected_edges ?? {}).length;
  const incomingClients = local?.incoming_clients ?? [];
  const needsPerms =
    local && (!local.permissions.accessibility || !local.permissions.screen_recording);

  return (
    <div className="app">
      <header className="header">
        <div>
          <div className="title-row">
            <h1>DeskSplice</h1>
            <span className={`pill ${local?.host_running ? "ok" : ""}`}>
              {local?.host_running ? `Host Online · :${local.port}` : "Starting Host..."}
            </span>
            {connectedCount > 0 && (
              <span className="pill active">{connectedCount} Linked</span>
            )}
            {incomingClients.length > 0 && (
              <span className="pill active">{incomingClients.length} Incoming</span>
            )}
            {local?.os === "Windows" &&
              (local.is_elevated ? (
                <span className="pill ok">Admin</span>
              ) : (
                <button className="secondary" onClick={runAsAdmin}>
                  Run as Admin
                </button>
              ))}
          </div>
          <div className="meta">
            {local
              ? `${local.name} · ${local.os} · ${local.width}×${local.height} · Fingerprint: ${local.fingerprint}`
              : "Initializing..."}
          </div>
        </div>
        <div className="peer-actions">
          <select
            value={fps}
            onChange={(e) => updateStreamSettings(Number(e.target.value), quality)}
          >
            <option value={30}>30 FPS</option>
            <option value={60}>60 FPS</option>
          </select>
          <select
            value={quality}
            onChange={(e) => updateStreamSettings(fps, Number(e.target.value))}
          >
            <option value={55}>Fast</option>
            <option value={70}>Balanced</option>
            <option value={88}>Sharp</option>
          </select>
          <button className="secondary" onClick={() => invoke("open_downloads_folder")}>
            Downloads
          </button>
          <button className="secondary" onClick={copyInvite}>
            Copy Invite Link
          </button>
        </div>
      </header>

      {needsPerms && (
        <div className="banner">
          <span>
            macOS permissions needed for seamless control &amp; screen sharing:
          </span>
          <div className="peer-actions">
            {!local.permissions.accessibility && (
              <button
                onClick={() => invoke("open_permission_settings", { kind: "accessibility" })}
              >
                Enable Accessibility
              </button>
            )}
            {!local.permissions.screen_recording && (
              <button
                className="secondary"
                onClick={() => invoke("open_permission_settings", { kind: "screen_recording" })}
              >
                Enable Screen Recording
              </button>
            )}
          </div>
        </div>
      )}

      {incomingClients.length > 0 && (
        <section className="card" style={{ marginBottom: "14px" }}>
          <h2>Connected to This Computer</h2>
          {incomingClients.map((client) => (
            <div key={client.id} className="peer-row">
              <div>
                <strong>{client.name}</strong>
                <div className="meta">
                  {client.addr} · {client.os} ·{" "}
                  {client.streaming ? "● Viewing screen & controlling" : "● Connected"}
                </div>
              </div>
              <button className="danger" onClick={() => disconnectIncoming(client)}>
                Disconnect
              </button>
            </div>
          ))}
        </section>
      )}

      <div className="grid">
        <section className="card">
          <h2>Screen Arrangement (Drag or Click Edge)</h2>
          <div className="canvas">
            <div className="slot local" style={{ gridArea: "2 / 2" }}>
              <strong>{local?.name ?? "This Computer"}</strong>
              <span>{local ? `${local.width}×${local.height}` : ""}</span>
            </div>
            {EDGE_SLOTS.map(({ edge: slotEdge, gridArea }) => {
              const peer = peerAt(slotEdge);
              const isLinked = Boolean(local?.connected_edges?.[slotEdge]);
              const rtt = local?.peer_latencies?.[slotEdge];
              const thumb = isLinked ? thumbnails[slotEdge] : undefined;
              return (
                <div
                  key={slotEdge}
                  className={`slot ${peer ? "occupied" : ""} ${isLinked ? "linked" : ""} ${edge === slotEdge ? "selected" : ""}`}
                  style={{ gridArea }}
                  onClick={() => setEdge(slotEdge)}
                  onDragOver={(e) => e.preventDefault()}
                  onDrop={(e) => {
                    const droppedName = e.dataTransfer.getData("text/plain");
                    const found = peers.find((p) => p.name === droppedName);
                    if (found) movePeerToEdge(found, slotEdge);
                  }}
                >
                  {thumb && <img className="slot-thumb" src={thumb} alt="" />}
                  <strong>{peer ? peer.name : slotEdge}</strong>
                  <span>
                    {isLinked
                      ? rtt !== undefined
                        ? `● ${rtt} ms`
                        : "● Connected"
                      : peer
                        ? peer.addr
                        : "Drop or select"}
                  </span>
                </div>
              );
            })}
          </div>

          <h2>Nearby on Local Network (Auto-Discovered)</h2>
          {lanPeers.length === 0 ? (
            <div className="meta">
              Scanning Wi-Fi/LAN for other DeskSplice computers...
            </div>
          ) : (
            lanPeers.map((lan) => (
              <div key={lan.device_id} className="peer-row">
                <div>
                  <strong>{lan.name}</strong>
                  <div className="meta">
                    {lan.addr}
                    {lan.fingerprint ? ` · FP ${lan.fingerprint}` : ""}
                  </div>
                </div>
                <button onClick={() => addFromLan(lan)}>+ Add to {edge}</button>
              </div>
            ))
          )}

          <div className="drop-hint">
            Tip: Drag &amp; drop any file onto this window to send it to{" "}
            <strong>{selectedPeer ?? "your selected computer"}</strong> (saved to Downloads/DeskSplice).
          </div>
          <div className="status">{statusMsg}</div>
          {activity.length > 0 && (
            <div className="activity">
              {activity.map((line, i) => (
                <div key={i}>{line}</div>
              ))}
            </div>
          )}
        </section>

        <section className="card">
          <h2>My Computers</h2>
          {peers.length === 0 ? (
            <div className="meta">
              Add a discovered computer on the left, or enter an IP below.
            </div>
          ) : (
            peers.map((peer) => {
              const isActive = local?.connected_edges?.[peer.edge] === peer.addr;
              const rtt = local?.peer_latencies?.[peer.edge];
              return (
                <div
                  key={peer.name}
                  className={`peer-row ${selectedPeer === peer.name ? "selected-row" : ""}`}
                  draggable
                  onClick={() => setSelectedPeer(peer.name)}
                  onDragStart={(e) => e.dataTransfer.setData("text/plain", peer.name)}
                >
                  <div>
                    <strong>{peer.name}</strong>
                    <div className="meta">
                      {peer.addr} · {peer.edge} edge{" "}
                      {isActive ? (rtt !== undefined ? `· ● ${rtt} ms` : "· ● Live") : ""}
                      {peer.fingerprint ? ` · FP ${peer.fingerprint}` : " · FP auto-pin"}
                    </div>
                  </div>
                  <div className="peer-actions">
                    {isActive ? (
                      <button className="danger" onClick={() => disconnectEdge(peer.edge)}>
                        Disconnect
                      </button>
                    ) : (
                      <button onClick={() => connectPeer(peer)}>Connect</button>
                    )}
                    <button className="secondary" onClick={() => openScreen(peer)}>
                      Screen
                    </button>
                    <button
                      className="secondary"
                      onClick={() => openScreen(peer, undefined, false, true)}
                    >
                      2nd Monitor
                    </button>
                    <button className="secondary" onClick={() => browseWindows(peer)}>
                      Windows
                    </button>
                    <button className="secondary" onClick={() => pickAndSendFile(peer)}>
                      File
                    </button>
                    <label className="auto-toggle" onClick={(e) => e.stopPropagation()}>
                      <input
                        type="checkbox"
                        checked={Boolean(peer.auto_connect)}
                        onChange={() => toggleAutoConnect(peer)}
                      />
                      Auto
                    </label>
                    <label className="auto-toggle" onClick={(e) => e.stopPropagation()}>
                      <input
                        type="checkbox"
                        checked={peer.swap_cmd_ctrl ?? true}
                        onChange={() => toggleSwapCmdCtrl(peer)}
                      />
                      Cmd↔Ctrl
                    </label>
                    <label className="auto-toggle" onClick={(e) => e.stopPropagation()}>
                      <input
                        type="checkbox"
                        checked={Boolean(peer.reverse_scroll)}
                        onChange={() => toggleReverseScroll(peer)}
                      />
                      Rev Scroll
                    </label>
                    <label
                      className="auto-toggle"
                      title="Allow remote control of Windows Admin/UAC prompts (requires Windows host running as Admin/Service; macOS blocks system password popups by OS design)"
                      onClick={(e) => e.stopPropagation()}
                    >
                      <input
                        type="checkbox"
                        checked={Boolean(peer.allow_elevated)}
                        onChange={() => toggleAllowElevated(peer)}
                      />
                      Admin/UAC
                    </label>
                    <button className="secondary" onClick={() => removePeer(peer.name)}>
                      ×
                    </button>
                  </div>
                </div>
              );
            })
          )}

          <h2>Quick Pair via Invite Link</h2>
          <form className="form" onSubmit={pairByInvite}>
            <input
              style={{ gridColumn: "1 / -1" }}
              placeholder="Paste desksplice://name@ip:41820?fp=..."
              value={inviteInput}
              onChange={(e) => setInviteInput(e.target.value)}
            />
            <button type="submit" style={{ gridColumn: "1 / -1" }}>
              Pair &amp; Auto-Connect ({edge} edge)
            </button>
          </form>

          <h2>Add Manually</h2>
          <form className="form" onSubmit={savePeer}>
            <input
              placeholder="Name (e.g. windows-pc)"
              value={name}
              onChange={(e) => setName(e.target.value)}
            />
            <input
              placeholder="192.168.1.50:41820"
              value={addr}
              onChange={(e) => setAddr(e.target.value)}
            />
            <input
              placeholder="Fingerprint (optional)"
              value={fingerprint}
              onChange={(e) => setFingerprint(e.target.value)}
            />
            <select value={edge} onChange={(e) => setEdge(e.target.value as Edge)}>
              <option value="Right">Right of this screen</option>
              <option value="Left">Left of this screen</option>
              <option value="Top">Above this screen</option>
              <option value="Bottom">Below this screen</option>
            </select>
            <button type="submit" style={{ gridColumn: "1 / -1" }}>
              Save Computer
            </button>
          </form>
        </section>
      </div>

      {windowPicker && (
        <section className="card">
          <div className="title-row" style={{ justifyContent: "space-between" }}>
            <h2>Remote Displays &amp; Windows on {windowPicker.peer.name}</h2>
            <button className="secondary" onClick={() => setWindowPicker(null)}>
              Close
            </button>
          </div>
          {windowPicker.monitors.length > 1 && (
            <>
              <h2>Monitors</h2>
              <div className="window-list">
                {windowPicker.monitors.map((m) => (
                  <div key={m.index} className="peer-row">
                    <div>
                      <strong>
                        Monitor {m.index + 1} · {m.name}
                      </strong>
                      <div className="meta">
                        {m.rect.width}×{m.rect.height}
                        {m.is_primary ? " · Primary" : ""}
                      </div>
                    </div>
                    <div className="peer-actions">
                      <button
                        onClick={() => openScreen(windowPicker.peer, undefined, false, false, m.index)}
                      >
                        View
                      </button>
                      <button
                        className="secondary"
                        onClick={() => openScreen(windowPicker.peer, undefined, false, true, m.index)}
                      >
                        2nd Monitor
                      </button>
                    </div>
                  </div>
                ))}
              </div>
              <h2>Open Windows</h2>
            </>
          )}
          {windowPicker.windows.length === 0 ? (
            <div className="meta">No visible windows reported.</div>
          ) : (
            <div className="window-list">
              {windowPicker.windows.map((w) => (
                <div key={w.id} className="peer-row">
                  <div>
                    <strong>{w.app || "Window"}</strong>
                    <div className="meta">
                      {w.title} ({w.rect.width}×{w.rect.height})
                    </div>
                  </div>
                  <div className="peer-actions">
                    <button onClick={() => openScreen(windowPicker.peer, w.id, true)}>
                      Pull Seamless
                    </button>
                    <button
                      className="secondary"
                      onClick={() => openScreen(windowPicker.peer, w.id, false)}
                    >
                      Framed
                    </button>
                  </div>
                </div>
              ))}
            </div>
          )}
        </section>
      )}

      <section className="card">
        <div className="title-row" style={{ justifyContent: "space-between", flexWrap: "wrap", gap: 8 }}>
          <div>
            <h2>Shared Disks</h2>
            <div className="meta">
              {storage?.mount.mounted
                ? `● Ready in ${local?.os === "MacOs" ? "Finder" : "File Explorer"} at ${storage.mount.mount_point}`
                : storage?.mount.error
                  ? `○ Drive paused — click Open Drive to mount (${storage.mount.error})`
                  : "○ Preparing drive..."}
            </div>
          </div>
          <div className="peer-actions">
            <button onClick={() => openMountedStorage()}>
              {storage?.mount.mounted
                ? `Open Drive (${storage.mount.mount_point.replace(/\\$/, "")})`
                : `Open in ${local?.os === "MacOs" ? "Finder" : "File Explorer"}`}
            </button>
            <button onClick={addStorageShare}>+ Share SSD / Folder</button>
            <button
              className="secondary"
              disabled={refreshingShares}
              onClick={refreshRemoteShares}
            >
              {refreshingShares ? "Syncing..." : "Refresh Shares"}
            </button>
            {storage?.mount.mounted && (
              <button className="secondary" onClick={mountOrRemountStorage}>
                Reconnect Drive
              </button>
            )}
          </div>
        </div>

        {storageError && (
          <div className="error-banner">
            <span>⚠ {storageError}</span>
            <button className="secondary" onClick={() => setStorageError(null)}>
              Dismiss
            </button>
          </div>
        )}

        <div className="grid" style={{ marginTop: 12 }}>
          <div>
            <h2 style={{ marginTop: 0 }}>Shared From This Device</h2>
            {!storage || storage.local_shares.length === 0 ? (
              <div className="meta">
                Click <strong>+ Share SSD / Folder</strong> to make any disk or folder on this device show up natively on connected devices.
              </div>
            ) : (
              storage.local_shares.map((s) => (
                <div key={s.id} className="peer-row" style={{ alignItems: "flex-start" }}>
                  <div style={{ flex: 1 }}>
                    <div className="title-row">
                      <strong>{s.name}</strong>
                      {s.accessible ? (
                        <span className="pill ok">
                          {storage.active_storage_peers > 0
                            ? `Shared · ${storage.active_storage_peers} peer${storage.active_storage_peers === 1 ? "" : "s"}`
                            : "Ready (no peer connected)"}
                        </span>
                      ) : (
                        <span className="pill error">Unavailable</span>
                      )}
                    </div>
                    <div className="meta">
                      {s.path} · {s.read_only ? "Read-Only" : "Read-Write"}
                    </div>
                    {!s.accessible && s.error && (
                      <div className="meta error-text">⚠ {s.error}</div>
                    )}
                  </div>
                  <div className="peer-actions">
                    <label className="auto-toggle">
                      <input
                        type="checkbox"
                        checked={s.read_only}
                        onChange={() => toggleShareReadOnly(s)}
                      />
                      Read-Only
                    </label>
                    <button className="secondary" onClick={() => removeStorageShare(s.id)}>
                      ×
                    </button>
                  </div>
                </div>
              ))
            )}
          </div>

          <div>
            <h2 style={{ marginTop: 0 }}>Drives From Paired Devices</h2>
            {peers.length === 0 && (!storage || storage.remote_peers.length === 0) ? (
              <div className="meta">
                Add a computer in <strong>My Computers</strong> above, then connect its storage here independently of screen/input sharing.
              </div>
            ) : (
              peers.map((peer) => {
                const conn = storage?.storage_connections?.[peer.name.toLowerCase()];
                const remoteShares = storage?.remote_peers.find(
                  (rp) =>
                    (conn?.remote_name &&
                      rp.peer_name.toLowerCase() === conn.remote_name.toLowerCase()) ||
                    rp.peer_name.toLowerCase() === peer.name.toLowerCase(),
                );
                const isConnected = Boolean(conn?.connected);
                const isReconnecting =
                  Boolean(conn?.reconnecting) || remoteShares?.status === "reconnecting";
                return (
                  <div
                    key={peer.name}
                    className="peer-row"
                    style={{ flexDirection: "column", alignItems: "stretch", gap: 8 }}
                  >
                    <div
                      style={{
                        display: "flex",
                        justifyContent: "space-between",
                        alignItems: "center",
                        gap: 8,
                        flexWrap: "wrap",
                      }}
                    >
                      <div className="title-row">
                        <strong>{peer.name}</strong>
                        {isReconnecting ? (
                          <span className="pill warn">Reconnecting...</span>
                        ) : isConnected && remoteShares?.status === "ready" ? (
                          <span className="pill ok">
                            {remoteShares.shares.length}{" "}
                            {remoteShares.shares.length === 1 ? "share" : "shares"}
                            {conn?.latency_ms !== undefined && conn?.latency_ms !== null
                              ? ` · ${conn.latency_ms} ms`
                              : ""}
                          </span>
                        ) : isConnected && (!remoteShares || remoteShares.status === "syncing") ? (
                          <span className="pill warn">Syncing...</span>
                        ) : remoteShares?.status === "error" ? (
                          <span className="pill error">Connection Error</span>
                        ) : (
                          <span className="meta">Storage disconnected</span>
                        )}
                      </div>
                      <div className="peer-actions">
                        {isConnected || isReconnecting ? (
                          <button
                            className="danger"
                            onClick={() => disconnectStoragePeer(peer)}
                          >
                            Disconnect
                          </button>
                        ) : (
                          <button onClick={() => connectStoragePeer(peer)}>Connect</button>
                        )}
                        <label className="auto-toggle">
                          <input
                            type="checkbox"
                            checked={Boolean(peer.auto_connect_storage)}
                            onChange={() => toggleStorageAutoConnect(peer)}
                          />
                          Auto
                        </label>
                      </div>
                    </div>

                    {isReconnecting && remoteShares && remoteShares.shares.length > 0 && (
                      <div className="meta">
                        Connection interrupted — keeping drives mounted while reconnecting...
                      </div>
                    )}

                    {remoteShares?.status === "error" ? (
                      <div>
                        <div className="meta error-text">
                          ⚠{" "}
                          {remoteShares.error ||
                            `Could not reach storage service on ${peer.name}.`}
                        </div>
                        <button
                          className="secondary"
                          style={{ marginTop: 6 }}
                          disabled={refreshingShares}
                          onClick={refreshRemoteShares}
                        >
                          Retry Sync
                        </button>
                      </div>
                    ) : isConnected && remoteShares && remoteShares.shares.length === 0 ? (
                      <div className="meta">
                        Connected — no accessible folders shared on {peer.name} yet.
                      </div>
                    ) : remoteShares && remoteShares.shares.length > 0 ? (
                      remoteShares.shares.map((sh) => (
                        <div
                          key={sh.id}
                          style={{
                            display: "flex",
                            justifyContent: "space-between",
                            alignItems: "center",
                          }}
                        >
                          <div className="meta">
                            <strong>{sh.name}</strong> · {sh.read_only ? "Read-Only" : "Read-Write"}
                          </div>
                          <button
                            onClick={() => openMountedStorage(`${remoteShares.peer_name}/${sh.id}`)}
                          >
                            Open
                          </button>
                        </div>
                      ))
                    ) : null}
                  </div>
                );
              })
            )}
          </div>
        </div>
      </section>

      <footer className="shortcuts-footer">
        Release grab: Ctrl+Opt/Alt+Esc · Move seamless window: Alt+Drag · Fullscreen: F11 · Close viewer: Ctrl/Cmd+Alt+Q
      </footer>
    </div>
  );
}
