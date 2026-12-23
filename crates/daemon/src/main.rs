mod session;

use clap::{Parser, Subcommand, ValueEnum};
use onedesktop_net::{DeviceIdentity, LanDiscovery, QuicClient, QuicServer};
use onedesktop_platform::primary_display;
use onedesktop_protocol::{DeviceId, OsKind, PeerInfo, ScreenEdge};
use std::net::SocketAddr;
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
#[command(name = "onedesktopd", about = "OneDesktop background daemon")]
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
}

fn default_device_name() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "onedesktop-node".into())
}

fn build_local_peer_info(id: DeviceId, name: String) -> PeerInfo {
    PeerInfo {
        id,
        name,
        os: OsKind::current(),
        displays: vec![primary_display()],
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Discover { name, port } => run_discover(name, port).await?,
        Command::Serve {
            port,
            name,
            peer_edge,
        } => run_serve(port, name, peer_edge.into()).await?,
        Command::Connect {
            addr,
            fingerprint,
            name,
            peer_edge,
        } => run_connect(addr, fingerprint, name, peer_edge.into()).await?,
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
    let identity = DeviceIdentity::generate(&name)?;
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
