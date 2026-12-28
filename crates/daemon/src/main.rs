use clap::{Parser, Subcommand, ValueEnum};
use desksplice_daemon::config::{AppConfig, TrustedPeer};
use desksplice_daemon::hub::remap_input_event;
use desksplice_daemon::session;
use desksplice_media::{DecodedFrame, StreamDecoder, ViewerConfig, run_viewer};
use desksplice_net::{DeviceIdentity, IncomingStream, LanDiscovery, QuicClient, QuicServer};
use desksplice_platform::primary_display;
use desksplice_protocol::{
    ControlMessage, DeviceId, DisplayRect, InputEvent, OsKind, PeerInfo, ScreenEdge,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EdgeArg {
    Left,
    Right,
    Top,
    Bottom,
}

impl From<EdgeArg> for ScreenEdge {
    fn from(value: EdgeArg) -> Self {
        match value {
            EdgeArg::Left => ScreenEdge::Left,
            EdgeArg::Right => ScreenEdge::Right,
            EdgeArg::Top => ScreenEdge::Top,
            EdgeArg::Bottom => ScreenEdge::Bottom,
        }
    }
}

#[derive(Parser)]
#[command(name = "deskspliced", about = "DeskSplice background daemon")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Discover {
        #[arg(long, default_value_t = default_device_name())]
        name: String,
        #[arg(long, default_value_t = 41820)]
        port: u16,
    },
    Serve {
        #[arg(long, default_value_t = 41820)]
        port: u16,
        #[arg(long, default_value_t = default_device_name())]
        name: String,
        #[arg(long, value_enum, default_value_t = EdgeArg::Left)]
        peer_edge: EdgeArg,
    },
    Connect {
        addr: SocketAddr,
        #[arg(long)]
        fingerprint: Option<String>,
        #[arg(long, default_value_t = default_device_name())]
        name: String,
        #[arg(long, value_enum, default_value_t = EdgeArg::Right)]
        peer_edge: EdgeArg,
    },
    Windows {
        addr: SocketAddr,
        #[arg(long)]
        fingerprint: Option<String>,
    },
    View {
        addr: SocketAddr,
        #[arg(long)]
        fingerprint: Option<String>,
        #[arg(long)]
        window: Option<u32>,
        #[arg(long)]
        monitor: Option<u32>,
        #[arg(long, default_value_t = 30)]
        fps: u8,
        #[arg(long, default_value_t = 70)]
        quality: u8,
        #[arg(long)]
        borderless: bool,
        #[arg(long)]
        fullscreen: bool,
        #[arg(long)]
        reverse_scroll: bool,
    },
    SendFile {
        addr: SocketAddr,
        path: PathBuf,
        #[arg(long)]
        fingerprint: Option<String>,
    },
    Trust {
        name: String,
        addr: SocketAddr,
        fingerprint: String,
        #[arg(long, value_enum, default_value_t = EdgeArg::Right)]
        peer_edge: EdgeArg,
    },
    Peers,
}

fn default_device_name() -> String {
    let raw = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            #[cfg(target_os = "macos")]
            let out = std::process::Command::new("scutil")
                .args(["--get", "LocalHostName"])
                .output()
                .ok();
            #[cfg(not(target_os = "macos"))]
            let out = std::process::Command::new("hostname").output().ok();
            out.filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().trim_end_matches(".local").to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "desksplice-node".into());
    raw.trim().to_string()
}

fn build_local_peer_info(id: DeviceId, name: String) -> PeerInfo {
    PeerInfo {
        id,
        name,
        os: OsKind::current(),
        displays: vec![primary_display()],
    }
}

fn resolve_fingerprint(addr: SocketAddr, explicit: Option<String>) -> Option<String> {
    explicit
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            AppConfig::load()
                .find_by_addr(addr)
                .map(|p| p.fingerprint.trim().to_string())
        })
        .filter(|s| !s.is_empty())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    let rt = tokio::runtime::Runtime::new()?;

    match cli.command {
        Command::Discover { name, port } => rt.block_on(run_discover(name, port))?,
        Command::Serve {
            port,
            name,
            peer_edge,
        } => rt.block_on(run_serve(port, name, peer_edge.into()))?,
        Command::Connect {
            addr,
            fingerprint,
            name,
            peer_edge,
        } => {
            let fp = resolve_fingerprint(addr, fingerprint);
            rt.block_on(run_connect(addr, fp, name, peer_edge.into()))?;
        }
        Command::Windows { addr, fingerprint } => {
            let fp = resolve_fingerprint(addr, fingerprint);
            rt.block_on(run_list_windows(addr, fp))?;
        }
        Command::View {
            addr,
            fingerprint,
            window,
            monitor,
            fps,
            quality,
            borderless,
            fullscreen,
            reverse_scroll,
        } => {
            let saved = AppConfig::load().find_by_addr(addr).cloned();
            let fp = resolve_fingerprint(addr, fingerprint);
            let rev_scroll = reverse_scroll || saved.as_ref().is_some_and(|p| p.reverse_scroll);
            run_view(
                &rt,
                addr,
                fp,
                window,
                monitor,
                fps,
                quality,
                borderless,
                fullscreen,
                rev_scroll,
            )?;
        }
        Command::SendFile {
            addr,
            path,
            fingerprint,
        } => {
            let fp = resolve_fingerprint(addr, fingerprint);
            rt.block_on(run_send_file(addr, path, fp))?;
        }
        Command::Trust {
            name,
            addr,
            fingerprint,
            peer_edge,
        } => {
            let mut cfg = AppConfig::load();
            cfg.upsert_peer(TrustedPeer {
                name: name.clone(),
                addr,
                fingerprint,
                edge: peer_edge.into(),
                auto_connect: false,
                swap_cmd_ctrl: true,
                reverse_scroll: false,
                allow_elevated: false,
            });
            cfg.save()?;
            info!("saved trusted peer '{name}' ({addr}) to {}", AppConfig::path().display());
        }
        Command::Peers => {
            let cfg = AppConfig::load();
            for p in cfg.peers {
                println!("{} | {} | {:?} | {}", p.name, p.addr, p.edge, p.fingerprint);
            }
        }
    }
    Ok(())
}

async fn run_discover(name: String, port: u16) -> Result<(), Box<dyn std::error::Error>> {
    let device_id = DeviceId::random();
    let identity = DeviceIdentity::load_or_generate(&AppConfig::dir(), &name)?;
    let discovery = LanDiscovery::new()?;
    discovery.advertise(&device_id.to_string(), &name, port, &identity.fingerprint)?;
    info!(
        "advertising {name} ({device_id}, fp={}) on port {port}; browsing LAN...",
        identity.fingerprint
    );

    let mut peers = discovery.browse()?;
    while let Some(peer) = peers.recv().await {
        info!(
            "found peer name={} id={} fp={} addrs={:?} port={}",
            peer.name, peer.device_id, peer.fingerprint, peer.addresses, peer.port
        );
    }
    Ok(())
}

async fn run_serve(
    port: u16,
    name: String,
    peer_edge: ScreenEdge,
) -> Result<(), Box<dyn std::error::Error>> {
    let device_id = DeviceId::random();
    let identity = DeviceIdentity::load_or_generate(&AppConfig::dir(), &name)?;
    let addr: SocketAddr = ([0, 0, 0, 0], port).into();
    let server = QuicServer::bind(addr, &identity)?;

    let discovery = LanDiscovery::new()?;
    discovery.advertise(&device_id.to_string(), &name, port, &identity.fingerprint)?;

    info!("serving {name} on {addr} (peer at {peer_edge:?} edge)");
    info!("device fingerprint: {}", identity.fingerprint);

    loop {
        match server.accept().await {
            Ok(peer_session) => {
                info!("peer connected from {}", peer_session.remote_addr());
                let local_info = build_local_peer_info(device_id, name.clone());
                tokio::spawn(async move {
                    if let Err(err) = session::run_host_session(peer_session, local_info).await {
                        warn!("session ended: {err}");
                    }
                });
            }
            Err(err) => error!("accept failed: {err}"),
        }
    }
}

async fn run_connect(
    addr: SocketAddr,
    fingerprint: Option<String>,
    name: String,
    peer_edge: ScreenEdge,
) -> Result<(), Box<dyn std::error::Error>> {
    let device_id = DeviceId::random();
    let peer_session = QuicClient::connect(addr, fingerprint).await?;
    if let Some(observed_fp) = peer_session.peer_fingerprint() {
        AppConfig::save_observed_fingerprint(addr, observed_fp);
    }
    info!("connected to {addr} (peer at {peer_edge:?} edge; Ctrl+Option/Alt+Esc releases grab)");
    let local_info = build_local_peer_info(device_id, name);
    session::run_peer_session(peer_session, local_info, peer_edge)
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e })
}

async fn run_list_windows(
    addr: SocketAddr,
    fingerprint: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut session = QuicClient::connect(addr, fingerprint).await?;
    if let Some(observed_fp) = session.peer_fingerprint() {
        AppConfig::save_observed_fingerprint(addr, observed_fp);
    }
    let info = build_local_peer_info(DeviceId::random(), default_device_name());
    session.send_control(&ControlMessage::Hello(info)).await?;
    session.send_control(&ControlMessage::ListWindows).await?;

    loop {
        match session.recv_control().await? {
            ControlMessage::WindowList(windows) => {
                for w in windows {
                    println!(
                        "{:>6} | {:<20} | {} ({}x{})",
                        w.id, w.app, w.title, w.rect.width, w.rect.height
                    );
                }
                break;
            }
            ControlMessage::Hello(_) => {}
            other => info!("ignored control message: {other:?}"),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_view(
    rt: &tokio::runtime::Runtime,
    addr: SocketAddr,
    fingerprint: Option<String>,
    window_id: Option<u32>,
    monitor_index: Option<u32>,
    fps: u8,
    quality: u8,
    borderless: bool,
    fullscreen: bool,
    reverse_scroll: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let title = match (window_id, monitor_index) {
        (Some(id), _) => format!("DeskSplice — {addr} (window {id})"),
        (None, Some(idx)) => format!("DeskSplice — {addr} (monitor {idx})"),
        (None, None) => format!("DeskSplice — {addr}"),
    };
    let (frame_tx, frame_rx) = watch::channel::<Option<Arc<DecodedFrame>>>(None);
    let (status_tx, status_rx) = watch::channel::<String>(format!("{title} · Connecting..."));
    let (remote_display_tx, remote_display_rx) = watch::channel::<Option<DisplayRect>>(None);
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<InputEvent>();

    let base_title = title.clone();
    rt.spawn(async move {
        let session = match QuicClient::connect(addr, fingerprint).await {
            Ok(s) => s,
            Err(err) => {
                error!("connect failed: {err}");
                let _ = status_tx.send(format!("{base_title} · Connect failed: {err}"));
                return;
            }
        };
        if let Some(observed_fp) = session.peer_fingerprint() {
            AppConfig::save_observed_fingerprint(addr, observed_fp);
        }
        let (mut control, input) = session.split();
        let info = build_local_peer_info(DeviceId::random(), default_device_name());
        if let Err(err) = control.send(&ControlMessage::Hello(info)).await {
            error!("failed to send Hello: {err}");
            let _ = status_tx.send(format!("{base_title} · Handshake failed: {err}"));
            return;
        }
        let req = match window_id {
            Some(id) => ControlMessage::RequestWindowStream {
                window_id: id,
                fps,
                quality,
            },
            None => ControlMessage::RequestScreenStream {
                monitor_index,
                fps,
                quality,
            },
        };
        if let Err(err) = control.send(&req).await {
            error!("failed to request video stream: {err}");
            let _ = status_tx.send(format!("{base_title} · Stream request failed: {err}"));
            return;
        }
        let _ = status_tx.send(format!("{base_title} · Waiting for video..."));

        let remote_os: Arc<Mutex<Option<OsKind>>> = Arc::new(Mutex::new(None));
        let remote_os_ctrl = remote_os.clone();

        // Drain incoming control messages, capture remote display bounds/OS, and answer Pings.
        tokio::spawn(async move {
            loop {
                match control.recv().await {
                    Ok(ControlMessage::Hello(peer)) => {
                        if let Ok(mut guard) = remote_os_ctrl.lock() {
                            *guard = Some(peer.os);
                        }
                        if let Some(display) = peer.displays.first().copied() {
                            let _ = remote_display_tx.send(Some(display));
                        }
                    }
                    Ok(ControlMessage::Ping(seq)) => {
                        if control.send(&ControlMessage::Pong(seq)).await.is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        let input_sender = input.clone();
        let local_os = OsKind::current();
        tokio::spawn(async move {
            while let Some(ev) = input_rx.recv().await {
                let peer_os = remote_os.lock().ok().and_then(|g| *g);
                let mapped = remap_input_event(ev, local_os, peer_os, true, reverse_scroll);
                if input_sender.send(&mapped).is_err() {
                    break;
                }
            }
        });

        let mut video_rx = match input.accept_stream().await {
            Ok(IncomingStream::Video(rx)) => rx,
            Ok(_) => {
                error!("unexpected non-video incoming stream");
                let _ = status_tx.send(format!("{base_title} · Unexpected stream type"));
                return;
            }
            Err(err) => {
                error!("failed to accept video stream: {err}");
                let _ = status_tx.send(format!("{base_title} · Video stream failed: {err}"));
                return;
            }
        };

        let mut decoder = StreamDecoder::new();
        let mut received_any = false;
        loop {
            match video_rx.recv_frame().await {
                Ok((header, payload)) => match decoder.decode(header.codec, &payload) {
                    Ok(Some(decoded)) => {
                        if !received_any {
                            received_any = true;
                            let _ = status_tx.send(base_title.clone());
                        }
                        let _ = frame_tx.send(Some(Arc::new(decoded)));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!("frame decode failed: {err}");
                    }
                },
                Err(err) => {
                    warn!("video stream ended: {err}");
                    let _ = status_tx.send(format!("{base_title} · Stream ended: {err}"));
                    break;
                }
            }
        }
    });

    run_viewer(
        ViewerConfig {
            title: format!("{title} · Connecting..."),
            borderless,
            fullscreen,
            initial_size: (1280, 720),
        },
        frame_rx,
        status_rx,
        remote_display_rx,
        input_tx,
    )?;
    Ok(())
}

async fn run_send_file(
    addr: SocketAddr,
    path: PathBuf,
    fingerprint: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let session = QuicClient::connect(addr, fingerprint).await?;
    if let Some(observed_fp) = session.peer_fingerprint() {
        AppConfig::save_observed_fingerprint(addr, observed_fp);
    }
    let (mut control, input) = session.split();
    let info = build_local_peer_info(DeviceId::random(), default_device_name());
    control.send(&ControlMessage::Hello(info)).await?;
    let meta = input.send_file(&path).await?;
    info!("sent '{}' ({} bytes) to {addr}", meta.name, meta.size);
    // Keep connection open briefly until QUIC flushes the final stream frames.
    control.send(&ControlMessage::Ping(1)).await?;
    let _ = control.recv().await;
    Ok(())
}
