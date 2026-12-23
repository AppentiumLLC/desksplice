import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

type Edge = "Left" | "Right" | "Top" | "Bottom";

interface LocalInfo {
  name: string;
  os: string;
  width: number;
  height: number;
}

interface TrustedPeer {
  name: string;
  addr: string;
  fingerprint: string;
  edge: Edge;
}

const EDGE_SLOTS: { edge: Edge; gridArea: string }[] = [
  { edge: "Top", gridArea: "1 / 2" },
  { edge: "Left", gridArea: "2 / 1" },
  { edge: "Right", gridArea: "2 / 3" },
  { edge: "Bottom", gridArea: "3 / 2" },
];

export default function App() {
  const [local, setLocal] = useState<LocalInfo | null>(null);
  const [peers, setPeers] = useState<TrustedPeer[]>([]);
  const [name, setName] = useState("");
  const [addr, setAddr] = useState("192.168.1.50:41820");
  const [fingerprint, setFingerprint] = useState("");
  const [edge, setEdge] = useState<Edge>("Right");
  const [status, setStatus] = useState("");

  async function refresh() {
    try {
      const [info, saved] = await Promise.all([
        invoke<LocalInfo>("get_local_info"),
        invoke<TrustedPeer[]>("list_trusted_peers"),
      ]);
      setLocal(info);
      setPeers(saved);
    } catch (err) {
      setStatus(`Failed to load state: ${err}`);
    }
  }

  useEffect(() => {
    refresh();
  }, []);

  async function savePeer(e: React.FormEvent) {
    e.preventDefault();
    if (!name.trim() || !addr.trim()) return;
    try {
      await invoke("save_trusted_peer", {
        peer: { name: name.trim(), addr: addr.trim(), fingerprint: fingerprint.trim(), edge },
      });
      setName("");
      setFingerprint("");
      setStatus(`Saved ${name.trim()} on ${edge} edge`);
      await refresh();
    } catch (err) {
      setStatus(`Save failed: ${err}`);
    }
  }

  async function launch(args: string[], label: string) {
    try {
      await invoke("launch_daemon", { args });
      setStatus(`Launched: ${label}`);
    } catch (err) {
      setStatus(`Launch failed: ${err}`);
    }
  }

  const peerAt = (slotEdge: Edge) => peers.find((p) => p.edge === slotEdge);

  return (
    <div className="app">
      <header className="header">
        <div>
          <h1>OneDesktop</h1>
          <div className="meta">
            {local
              ? `${local.name} · ${local.os} · ${local.width}×${local.height}`
              : "Loading local display..."}
          </div>
        </div>
        <div className="peer-actions">
          <button onClick={() => launch(["serve", "--port", "41820"], "Host daemon (port 41820)")}>
            Start Host
          </button>
          <button className="secondary" onClick={refresh}>
            Refresh
          </button>
        </div>
      </header>

      <div className="grid">
        <section className="card">
          <h2>Screen Arrangement</h2>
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
                  className={`slot ${peer ? "occupied" : ""}`}
                  style={{ gridArea }}
                  onClick={() => setEdge(slotEdge)}
                >
                  <strong>{peer ? peer.name : slotEdge}</strong>
                  <span>{peer ? peer.addr : "Click to assign"}</span>
                </div>
              );
            })}
          </div>
          <div className="status">{status}</div>
        </section>

        <section className="card">
          <h2>Add Computer</h2>
          <form className="form" onSubmit={savePeer}>
            <input
              placeholder="Name (e.g. windows-pc)"
              value={name}
              onChange={(e) => setName(e.target.value)}
            />
            <input
              placeholder="IP:41820"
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

          <h2>Connected / Trusted Computers</h2>
          {peers.length === 0 ? (
            <div className="meta">No saved computers yet.</div>
          ) : (
            peers.map((peer) => (
              <div key={peer.name} className="peer-row">
                <div>
                  <strong>{peer.name}</strong>
                  <div className="meta">
                    {peer.addr} · {peer.edge}
                  </div>
                </div>
                <div className="peer-actions">
                  <button
                    onClick={() =>
                      launch(
                        ["connect", peer.addr, "--peer-edge", peer.edge.toLowerCase()],
                        `Input sync with ${peer.name}`,
                      )
                    }
                  >
                    Share Input
                  </button>
                  <button
                    className="secondary"
                    onClick={() => launch(["view", peer.addr], `Screen viewer for ${peer.name}`)}
                  >
                    View Screen
                  </button>
                </div>
              </div>
            ))
          )}
        </section>
      </div>
    </div>
  );
}
