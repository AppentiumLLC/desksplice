use clap::{Parser, Subcommand, ValueEnum};
use desksplice_daemon::config::{AppConfig, TrustedPeer};
use desksplice_daemon::session;
use desksplice_media::{DecodedFrame, StreamDecoder, ViewerConfig, run_viewer};
use desksplice_net::{DeviceIdentity, IncomingStream, LanDiscovery, QuicClient, QuicServer};
use desksplice_platform::primary_display;
use desksplice_protocol::{ControlMessage, DeviceId, InputEvent, OsKind, PeerInfo, ScreenEdge};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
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
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "desksplice-node".into())
}

fn build_local_peer_info(id: DeviceId, name: String) -> PeerInfo {
    PeerInfo {
        id,
        name,
        os: OsKind::current(),
        displays: vec![primary_display()],
    }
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
        } => rt.block_on(run_connect(addr, fingerprint, name, peer_edge.into()))?,
        Command::Windows { addr, fingerprint } => rt.block_on(run_list_windows(addr, fingerprint))?,
        Command::View {
            addr,
            fingerprint,
            window,
            monitor,
            fps,
            quality,
            borderless,
            fullscreen,
        } => {
            let fp = fingerprint.or_else(|| AppConfig::load().find_by_addr(addr).map(|p| p.fingerprint.clone()));
            run_view(&rt, addr, fp, window, monitor, fps, quality, borderless, fullscreen)?;
        }
        Command::SendFile {
            addr,
            path,
            fingerprint,
        } => {
            let fp = fingerprint.or_else(|| AppConfig::load().find_by_addr(addr).map(|p| p.fingerprint.clone()));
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
    let discovery = LanDiscovery::new()?;
    discovery.advertise(&device_id.to_string(), &name, port)?;
    info!("advertising {name} ({device_id}) on port {port}; browsing LAN...");

    let mut peers = discovery.browse()?;
    while let Some(peer) = peers.recv().await {
        info!(
            "found peer name={} id={} addrs={:?} port={}",
            peer.name, peer.device_id, peer.addresses, peer.port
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
    discovery.advertise(&device_id.to_string(), &name, port)?;

    info!("serving {name} on {addr} (peer at {peer_edge:?} edge)");
    info!("device fingerprint: {}", identity.fingerprint);

    loop {
        match server.accept().await {
            Ok(peer_session) => {
                info!("peer connected from {}", peer_session.remote_addr());
                let local_info = build_local_peer_info(device_id, name.clone());
                tokio::spawn(async move {
                    if let Err(err) = session::run_peer_session(peer_session, local_info, peer_edge).await {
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
) -> Result<(), Box<dyn std::error::Error>> {
    let (frame_tx, frame_rx) = watch::channel::<Option<Arc<DecodedFrame>>>(None);
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<InputEvent>();

    rt.spawn(async move {
        let session = match QuicClient::connect(addr, fingerprint).await {
            Ok(s) => s,
            Err(err) => {
                error!("connect failed: {err}");
                return;
            }
        };
        let (mut control, input) = session.split();
        let info = build_local_peer_info(DeviceId::random(), default_device_name());
        if control.send(&ControlMessage::Hello(info)).await.is_err() {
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
        if control.send(&req).await.is_err() {
            return;
        }

        let input_sender = input.clone();
        tokio::spawn(async move {
            while let Some(ev) = input_rx.recv().await {
                if input_sender.send(&ev).is_err() {
                    break;
                }
            }
        });

        let Ok(IncomingStream::Video(mut video_rx)) = input.accept_stream().await else {
            error!("failed to accept video stream");
            return;
        };

        let mut decoder = StreamDecoder::new();
        while let Ok((header, payload)) = video_rx.recv_frame().await {
            if let Ok(Some(decoded)) = decoder.decode(header.codec, &payload) {
                let _ = frame_tx.send(Some(Arc::new(decoded)));
            }
        }
    });

    let title = match (window_id, monitor_index) {
        (Some(id), _) => format!("DeskSplice — {addr} (window {id})"),
        (None, Some(idx)) => format!("DeskSplice — {addr} (monitor {idx})"),
        (None, None) => format!("DeskSplice — {addr}"),
    };
    run_viewer(
        ViewerConfig {
            title,
            borderless,
            fullscreen,
            initial_size: (1280, 720),
        },
        frame_rx,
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
