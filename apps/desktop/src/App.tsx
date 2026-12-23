import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

type Edge = "Left" | "Right" | "Top" | "Bottom";

interface LocalStatus {
  device_id: string;
  name: string;
  os: string;
  width: number;
  height: number;
  port: number;
  fingerprint: string;
  host_running: boolean;
  active_peer: string | null;
}

interface LanPeer {
  name: string;
  device_id: string;
  addr: string;
}

interface TrustedPeer {
  name: string;
  addr: string;
  fingerprint: string;
  edge: Edge;
}

interface RemoteWindow {
  id: number;
  title: string;
  app: string;
  rect: { x: number; y: number; width: number; height: number };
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
  const [name, setName] = useState("");
  const [addr, setAddr] = useState("");
  const [fingerprint, setFingerprint] = useState("");
  const [edge, setEdge] = useState<Edge>("Right");
  const [statusMsg, setStatusMsg] = useState("");
  const [windowPicker, setWindowPicker] = useState<{
    peer: TrustedPeer;
    windows: RemoteWindow[];
  } | null>(null);

  async function refresh() {
    try {
      const [info, saved, nearby] = await Promise.all([
        invoke<LocalStatus>("get_status"),
        invoke<TrustedPeer[]>("list_trusted_peers"),
        invoke<LanPeer[]>("list_lan_peers"),
      ]);
      setLocal(info);
      setPeers(saved);
      setLanPeers(nearby);
    } catch (err) {
      setStatusMsg(`Refresh error: ${err}`);
    }
  }

  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, 2500);
    return () => clearInterval(timer);
  }, []);

  async function savePeer(e: React.FormEvent) {
    e.preventDefault();
    if (!name.trim() || !addr.trim()) return;
    try {
      await invoke("save_trusted_peer", {
        peer: {
          name: name.trim(),
          addr: addr.trim(),
          fingerprint: fingerprint.trim(),
          edge,
        },
      });
      setName("");
      setAddr("");
      setFingerprint("");
      setStatusMsg(`Saved ${name.trim()} on ${edge} edge`);
      await refresh();
    } catch (err) {
      setStatusMsg(`Save failed: ${err}`);
    }
  }

  async function addFromLan(lan: LanPeer) {
    try {
      await invoke("save_trusted_peer", {
        peer: { name: lan.name, addr: lan.addr, fingerprint: "", edge },
      });
      setStatusMsg(`Added ${lan.name} (${lan.addr}) on ${edge} edge`);
      await refresh();
    } catch (err) {
      setStatusMsg(`Add failed: ${err}`);
    }
  }

  async function movePeerToEdge(peer: TrustedPeer, newEdge: Edge) {
    try {
      await invoke("save_trusted_peer", { peer: { ...peer, edge: newEdge } });
      setStatusMsg(`Moved ${peer.name} to ${newEdge} edge`);
      await refresh();
    } catch (err) {
      setStatusMsg(`Move failed: ${err}`);
    }
  }

  async function removePeer(peerName: string) {
    await invoke("remove_trusted_peer", { name: peerName });
    setStatusMsg(`Removed ${peerName}`);
    await refresh();
  }

  async function connectPeer(peer: TrustedPeer) {
    setStatusMsg(`Connecting to ${peer.name}...`);
    try {
      await invoke("connect_peer", {
        addr: peer.addr,
        edge: peer.edge,
        fingerprint: peer.fingerprint || null,
      });
      setStatusMsg(`Connected to ${peer.name} — move cursor past ${peer.edge} edge`);
      await refresh();
    } catch (err) {
      setStatusMsg(`Connect failed: ${err}`);
    }
  }

  async function disconnectPeer() {
    await invoke("disconnect_peer");
    setStatusMsg("Disconnected input session");
    await refresh();
  }

  async function openScreen(peer: TrustedPeer, windowId?: number, borderless = false) {
    try {
      await invoke("open_remote_viewer", {
        addr: peer.addr,
        windowId: windowId ?? null,
        borderless,
        fingerprint: peer.fingerprint || null,
      });
      setStatusMsg(
        windowId
          ? `Opened remote window #${windowId} from ${peer.name}`
          : `Opened live screen viewer for ${peer.name}`,
      );
    } catch (err) {
      setStatusMsg(`Viewer failed: ${err}`);
    }
  }

  async function browseWindows(peer: TrustedPeer) {
    setStatusMsg(`Fetching open windows from ${peer.name}...`);
    try {
      const windows = await invoke<RemoteWindow[]>("list_remote_windows", {
        addr: peer.addr,
        fingerprint: peer.fingerprint || null,
      });
      setWindowPicker({ peer, windows });
      setStatusMsg(`Loaded ${windows.length} windows from ${peer.name}`);
    } catch (err) {
      setStatusMsg(`Could not list windows: ${err}`);
    }
  }

  async function copyFingerprint() {
    if (!local) return;
    await navigator.clipboard.writeText(local.fingerprint);
    setStatusMsg("Copied device fingerprint to clipboard");
  }

  const peerAt = (slotEdge: Edge) => peers.find((p) => p.edge === slotEdge);

  return (
    <div className="app">
      <header className="header">
        <div>
          <div className="title-row">
            <h1>OneDesktop</h1>
            <span className={`pill ${local?.host_running ? "ok" : ""}`}>
              {local?.host_running ? `Host Online · :${local.port}` : "Starting Host..."}
            </span>
            {local?.active_peer && (
              <span className="pill active">Linked: {local.active_peer}</span>
            )}
          </div>
          <div className="meta">
            {local
              ? `${local.name} · ${local.os} · ${local.width}×${local.height} · Fingerprint: ${local.fingerprint}`
              : "Initializing..."}
          </div>
        </div>
        <div className="peer-actions">
          <button className="secondary" onClick={copyFingerprint}>
            Copy Fingerprint
          </button>
          {local?.active_peer && (
            <button className="danger" onClick={disconnectPeer}>
              Disconnect
            </button>
          )}
        </div>
      </header>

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
              return (
                <div
                  key={slotEdge}
                  className={`slot ${peer ? "occupied" : ""} ${edge === slotEdge ? "selected" : ""}`}
                  style={{ gridArea }}
                  onClick={() => setEdge(slotEdge)}
                  onDragOver={(e) => e.preventDefault()}
                  onDrop={(e) => {
                    const droppedName = e.dataTransfer.getData("text/plain");
                    const found = peers.find((p) => p.name === droppedName);
                    if (found) movePeerToEdge(found, slotEdge);
                  }}
                >
                  <strong>{peer ? peer.name : slotEdge}</strong>
                  <span>{peer ? peer.addr : "Drop or select"}</span>
                </div>
              );
            })}
          </div>

          <h2>Nearby on Local Network (Auto-Discovered)</h2>
          {lanPeers.length === 0 ? (
            <div className="meta">
              Scanning Wi-Fi/LAN for other OneDesktop computers...
            </div>
          ) : (
            lanPeers.map((lan) => (
              <div key={lan.device_id} className="peer-row">
                <div>
                  <strong>{lan.name}</strong>
                  <div className="meta">{lan.addr}</div>
                </div>
                <button onClick={() => addFromLan(lan)}>+ Add to {edge}</button>
              </div>
            ))
          )}

          <div className="status">{statusMsg}</div>
        </section>

        <section className="card">
          <h2>My Computers</h2>
          {peers.length === 0 ? (
            <div className="meta">
              Add a discovered computer on the left, or enter an IP below.
            </div>
          ) : (
            peers.map((peer) => {
              const isActive = local?.active_peer === peer.addr;
              return (
                <div
                  key={peer.name}
                  className="peer-row"
                  draggable
                  onDragStart={(e) => e.dataTransfer.setData("text/plain", peer.name)}
                >
                  <div>
                    <strong>{peer.name}</strong>
                    <div className="meta">
                      {peer.addr} · {peer.edge} edge
                    </div>
                  </div>
                  <div className="peer-actions">
                    {isActive ? (
                      <button className="danger" onClick={disconnectPeer}>
                        Disconnect
                      </button>
                    ) : (
                      <button onClick={() => connectPeer(peer)}>Connect</button>
                    )}
                    <button className="secondary" onClick={() => openScreen(peer)}>
                      Screen
                    </button>
                    <button className="secondary" onClick={() => browseWindows(peer)}>
                      Windows
                    </button>
                    <button className="secondary" onClick={() => removePeer(peer.name)}>
                      ×
                    </button>
                  </div>
                </div>
              );
            })
          )}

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
            <h2>Open Windows on {windowPicker.peer.name}</h2>
            <button className="secondary" onClick={() => setWindowPicker(null)}>
              Close
            </button>
          </div>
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
    </div>
  );
}
