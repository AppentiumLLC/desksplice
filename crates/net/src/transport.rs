use crate::identity::{DeviceIdentity, PeerCertVerifier};
use bytes::Bytes;
use desksplice_protocol::{
    ControlMessage, FileMeta, InputEvent, ProtocolError, StorageEvent, StorageRequest,
    StorageResponse, VideoFrameHeader, decode_datagram, encode_datagram, encode_frame,
};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Connection, Endpoint, RecvStream, SendStream, ServerConfig, TransportConfig};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ALPN_DESKSPLICE: &[u8] = b"desksplice/1";
const STREAM_TAG_VIDEO: u8 = 1;
const STREAM_TAG_FILE: u8 = 2;
const STREAM_TAG_STORAGE_RPC: u8 = 3;
const STREAM_TAG_STORAGE_EVENTS: u8 = 4;
const FILE_CHUNK_BYTES: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

fn build_transport_config() -> TransportConfig {
    let mut transport = TransportConfig::default();
    transport.datagram_receive_buffer_size(Some(256 * 1024));
    transport.max_concurrent_bidi_streams(512u32.into());
    transport.max_concurrent_uni_streams(256u32.into());
    transport.stream_receive_window((4 * 1024 * 1024u32).into());
    transport.receive_window((16 * 1024 * 1024u32).into());
    transport.send_window(16 * 1024 * 1024);
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    if let Ok(timeout) = Duration::from_secs(60).try_into() {
        transport.max_idle_timeout(Some(timeout));
    }
    transport
}

#[allow(deprecated)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[derive(Debug, Error)]
pub enum NetError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("tls error: {0}")]
    Tls(#[from] rustls::Error),
    #[error("quic connect error: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("quic connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("quic write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("quic read error: {0}")]
    ReadExact(#[from] quinn::ReadExactError),
    #[error("quic datagram error: {0}")]
    Datagram(#[from] quinn::SendDatagramError),
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("unknown stream tag: {0}")]
    UnknownStream(u8),
    #[error("no peer connected")]
    Closed,
}

pub struct ControlChannel {
    send: SendStream,
    recv: RecvStream,
}

impl ControlChannel {
    pub async fn send(&mut self, msg: &ControlMessage) -> Result<(), NetError> {
        let frame = encode_frame(msg)?;
        self.send.write_all(&frame).await?;
        Ok(())
    }

    pub async fn recv(&mut self) -> Result<ControlMessage, NetError> {
        let mut len_buf = [0u8; 4];
        self.recv.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > desksplice_protocol::codec::MAX_FRAME_BYTES {
            return Err(NetError::Protocol(ProtocolError::FrameTooLarge(len)));
        }
        let mut payload = vec![0u8; len];
        self.recv.read_exact(&mut payload).await?;
        Ok(decode_datagram(&payload)?)
    }
}

pub struct VideoSender {
    send: SendStream,
}

impl VideoSender {
    pub async fn send_frame(
        &mut self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), NetError> {
        let header_frame = encode_frame(header)?;
        self.send.write_all(&header_frame).await?;
        self.send.write_all(payload).await?;
        Ok(())
    }
}

pub struct VideoReceiver {
    recv: RecvStream,
}

impl VideoReceiver {
    pub async fn recv_frame(&mut self) -> Result<(VideoFrameHeader, Vec<u8>), NetError> {
        let mut len_buf = [0u8; 4];
        self.recv.read_exact(&mut len_buf).await?;
        let header_len = u32::from_be_bytes(len_buf) as usize;
        if header_len > desksplice_protocol::codec::MAX_FRAME_BYTES {
            return Err(NetError::Protocol(ProtocolError::FrameTooLarge(header_len)));
        }
        let mut header_bytes = vec![0u8; header_len];
        self.recv.read_exact(&mut header_bytes).await?;
        let header: VideoFrameHeader = decode_datagram(&header_bytes)?;
        let payload_len = header.payload_len as usize;
        if payload_len > desksplice_protocol::codec::MAX_FRAME_BYTES * 4 {
            return Err(NetError::Protocol(ProtocolError::FrameTooLarge(payload_len)));
        }
        let mut payload = vec![0u8; payload_len];
        self.recv.read_exact(&mut payload).await?;
        Ok((header, payload))
    }
}

pub enum IncomingStream {
    Video(VideoReceiver),
    File(FileReceiver),
    StorageEvents(StorageEventsReceiver),
}

pub enum IncomingBiStream {
    StorageRpc(StorageRpcServer),
}

pub struct StorageRpcServer {
    send: SendStream,
    recv: RecvStream,
}

impl StorageRpcServer {
    pub async fn recv_request(&mut self) -> Result<StorageRequest, NetError> {
        let mut len_buf = [0u8; 4];
        self.recv.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > desksplice_protocol::codec::MAX_FRAME_BYTES {
            return Err(NetError::Protocol(ProtocolError::FrameTooLarge(len)));
        }
        let mut payload = vec![0u8; len];
        self.recv.read_exact(&mut payload).await?;
        Ok(decode_datagram(&payload)?)
    }

    pub async fn send_response(&mut self, resp: &StorageResponse) -> Result<(), NetError> {
        let frame = encode_frame(resp)?;
        self.send.write_all(&frame).await?;
        let _ = self.send.finish();
        Ok(())
    }
}

pub struct StorageEventsSender {
    send: SendStream,
}

impl StorageEventsSender {
    pub async fn send_event(&mut self, event: &StorageEvent) -> Result<(), NetError> {
        let frame = encode_frame(event)?;
        self.send.write_all(&frame).await?;
        Ok(())
    }
}

pub struct StorageEventsReceiver {
    recv: RecvStream,
}

impl StorageEventsReceiver {
    pub async fn recv_event(&mut self) -> Result<StorageEvent, NetError> {
        let mut len_buf = [0u8; 4];
        self.recv.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > desksplice_protocol::codec::MAX_FRAME_BYTES {
            return Err(NetError::Protocol(ProtocolError::FrameTooLarge(len)));
        }
        let mut payload = vec![0u8; len];
        self.recv.read_exact(&mut payload).await?;
        Ok(decode_datagram(&payload)?)
    }
}

pub struct FileReceiver {
    recv: RecvStream,
}

impl FileReceiver {
    pub async fn save_to_dir(&mut self, dest_dir: &Path) -> Result<(FileMeta, PathBuf), NetError> {
        let mut len_buf = [0u8; 4];
        self.recv.read_exact(&mut len_buf).await?;
        let meta_len = u32::from_be_bytes(len_buf) as usize;
        if meta_len > desksplice_protocol::codec::MAX_FRAME_BYTES {
            return Err(NetError::Protocol(ProtocolError::FrameTooLarge(meta_len)));
        }
        let mut meta_bytes = vec![0u8; meta_len];
        self.recv.read_exact(&mut meta_bytes).await?;
        let meta: FileMeta = decode_datagram(&meta_bytes)?;

        // Strip any directory components so a peer cannot write outside dest_dir.
        let safe_name = Path::new(&meta.name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("received-file");
        tokio::fs::create_dir_all(dest_dir).await?;
        let target = dest_dir.join(safe_name);
        let mut file = tokio::fs::File::create(&target).await?;

        let mut remaining = meta.size;
        let mut buf = vec![0u8; FILE_CHUNK_BYTES];
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            self.recv.read_exact(&mut buf[..to_read]).await?;
            file.write_all(&buf[..to_read]).await?;
            remaining -= to_read as u64;
        }
        file.flush().await?;
        Ok((meta, target))
    }
}

#[derive(Clone)]
pub struct InputChannel {
    connection: Connection,
}

impl InputChannel {
    pub fn close(&self, reason: &str) {
        self.connection.close(0u32.into(), reason.as_bytes());
    }

    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }

    pub fn send(&self, event: &InputEvent) -> Result<(), NetError> {
        let bytes = encode_datagram(event)?;
        self.connection.send_datagram(Bytes::from(bytes))?;
        Ok(())
    }

    pub async fn recv(&self) -> Result<InputEvent, NetError> {
        let datagram = self.connection.read_datagram().await?;
        Ok(decode_datagram(&datagram)?)
    }

    pub async fn open_video_sender(&self) -> Result<VideoSender, NetError> {
        let mut send = self.connection.open_uni().await?;
        send.write_all(&[STREAM_TAG_VIDEO]).await?;
        Ok(VideoSender { send })
    }

    pub async fn send_file(&self, path: &Path) -> Result<FileMeta, NetError> {
        let mut file = tokio::fs::File::open(path).await?;
        let size = file.metadata().await?.len();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let meta = FileMeta { name, size };

        let mut send = self.connection.open_uni().await?;
        send.write_all(&[STREAM_TAG_FILE]).await?;
        let meta_frame = encode_frame(&meta)?;
        send.write_all(&meta_frame).await?;

        let mut buf = vec![0u8; FILE_CHUNK_BYTES];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            send.write_all(&buf[..n]).await?;
        }
        let _ = send.finish();
        Ok(meta)
    }

    pub async fn open_storage_events_sender(&self) -> Result<StorageEventsSender, NetError> {
        let mut send = self.connection.open_uni().await?;
        send.write_all(&[STREAM_TAG_STORAGE_EVENTS]).await?;
        Ok(StorageEventsSender { send })
    }

    pub async fn storage_rpc(&self, req: &StorageRequest) -> Result<StorageResponse, NetError> {
        let (mut send, mut recv) = self.connection.open_bi().await?;
        send.write_all(&[STREAM_TAG_STORAGE_RPC]).await?;
        let frame = encode_frame(req)?;
        send.write_all(&frame).await?;
        let _ = send.finish();

        let mut len_buf = [0u8; 4];
        recv.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > desksplice_protocol::codec::MAX_FRAME_BYTES {
            return Err(NetError::Protocol(ProtocolError::FrameTooLarge(len)));
        }
        let mut payload = vec![0u8; len];
        recv.read_exact(&mut payload).await?;
        Ok(decode_datagram(&payload)?)
    }

    pub async fn accept_bi_stream(&self) -> Result<IncomingBiStream, NetError> {
        let (send, mut recv) = self.connection.accept_bi().await?;
        let mut tag = [0u8; 1];
        recv.read_exact(&mut tag).await?;
        match tag[0] {
            STREAM_TAG_STORAGE_RPC => Ok(IncomingBiStream::StorageRpc(StorageRpcServer { send, recv })),
            other => Err(NetError::UnknownStream(other)),
        }
    }

    pub async fn accept_stream(&self) -> Result<IncomingStream, NetError> {
        let mut recv = self.connection.accept_uni().await?;
        let mut tag = [0u8; 1];
        recv.read_exact(&mut tag).await?;
        match tag[0] {
            STREAM_TAG_VIDEO => Ok(IncomingStream::Video(VideoReceiver { recv })),
            STREAM_TAG_FILE => Ok(IncomingStream::File(FileReceiver { recv })),
            STREAM_TAG_STORAGE_EVENTS => Ok(IncomingStream::StorageEvents(StorageEventsReceiver { recv })),
            other => Err(NetError::UnknownStream(other)),
        }
    }
}

pub struct PeerSession {
    control: ControlChannel,
    input: InputChannel,
    peer_fingerprint: Option<String>,
}

impl PeerSession {
    pub fn remote_addr(&self) -> SocketAddr {
        self.input.connection.remote_address()
    }

    pub fn peer_fingerprint(&self) -> Option<&str> {
        self.peer_fingerprint.as_deref()
    }

    pub fn close(&self, reason: &str) {
        self.input.close(reason);
    }

    pub fn split(self) -> (ControlChannel, InputChannel) {
        (self.control, self.input)
    }

    pub async fn send_control(&mut self, msg: &ControlMessage) -> Result<(), NetError> {
        self.control.send(msg).await
    }

    pub async fn recv_control(&mut self) -> Result<ControlMessage, NetError> {
        self.control.recv().await
    }

    pub fn send_input(&self, event: &InputEvent) -> Result<(), NetError> {
        self.input.send(event)
    }

    pub async fn recv_input(&self) -> Result<InputEvent, NetError> {
        self.input.recv().await
    }
}

pub struct QuicServer {
    endpoint: Endpoint,
}

impl QuicServer {
    pub fn bind(addr: SocketAddr, identity: &DeviceIdentity) -> Result<Self, NetError> {
        let mut tls = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![identity.cert_der.clone()], identity.key_der.clone_key())?;
        tls.alpn_protocols = vec![ALPN_DESKSPLICE.to_vec()];

        let quic_tls = QuicServerConfig::try_from(tls)
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        let mut server_config = ServerConfig::with_crypto(Arc::new(quic_tls));
        server_config.transport_config(Arc::new(build_transport_config()));

        let endpoint = Endpoint::server(server_config, addr)?;
        Ok(Self { endpoint })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        Ok(self.endpoint.local_addr()?)
    }

    pub async fn accept(&self) -> Result<PeerSession, NetError> {
        let incoming = self.endpoint.accept().await.ok_or(NetError::Closed)?;
        let connection = incoming.await?;
        let (send, mut recv) = connection.accept_bi().await?;
        let mut magic = [0u8; 3];
        recv.read_exact(&mut magic).await?;
        Ok(PeerSession {
            control: ControlChannel { send, recv },
            input: InputChannel { connection },
            peer_fingerprint: None,
        })
    }
}

pub struct QuicClient;

impl QuicClient {
    pub async fn connect(
        addr: SocketAddr,
        expected_fingerprint: Option<String>,
    ) -> Result<PeerSession, NetError> {
        let verifier = PeerCertVerifier::new(expected_fingerprint);
        let mut tls = rustls::ClientConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN_DESKSPLICE.to_vec()];

        let quic_tls = QuicClientConfig::try_from(tls)
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        let mut client_config = ClientConfig::new(Arc::new(quic_tls));
        client_config.transport_config(Arc::new(build_transport_config()));

        let bind_addr = match addr {
            SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        let mut endpoint = Endpoint::client(bind_addr)?;
        endpoint.set_default_client_config(client_config);

        let connect_fut = async {
            let connection = endpoint.connect(addr, "desksplice.local")?.await?;
            let peer_fingerprint = verifier.observed_fingerprint();
            let (mut send, recv) = connection.open_bi().await?;
            // Flush a 3-byte magic so the peer's accept_bi() completes immediately.
            send.write_all(b"DS1").await?;
            Ok::<_, NetError>(PeerSession {
                control: ControlChannel { send, recv },
                input: InputChannel { connection },
                peer_fingerprint,
            })
        };

        tokio::time::timeout(CONNECT_TIMEOUT, connect_fut)
            .await
            .map_err(|_| {
                NetError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("QUIC connect to {addr} timed out"),
                ))
            })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desksplice_protocol::{DeviceId, OsKind, PeerInfo};

    #[tokio::test]
    async fn exchanges_control_and_input_over_quic() {
        let identity = DeviceIdentity::generate("test-host").unwrap();
        let fingerprint = identity.fingerprint.clone();
        let server = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
        let addr = server.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut session = server.accept().await.unwrap();
            let hello = session.recv_control().await.unwrap();
            let input = session.recv_input().await.unwrap();
            session.send_control(&ControlMessage::Pong(42)).await.unwrap();
            // Keep server and session alive until the client finishes reading the reply.
            let _ = session.recv_control().await;
            drop(server);
            (hello, input)
        });

        let mut client = QuicClient::connect(addr, Some(fingerprint.clone())).await.unwrap();
        assert_eq!(client.peer_fingerprint(), Some(fingerprint.as_str()));
        let peer = PeerInfo {
            id: DeviceId::random(),
            name: "client".into(),
            os: OsKind::current(),
            displays: vec![],
        };
        client.send_control(&ControlMessage::Hello(peer.clone())).await.unwrap();
        client.send_input(&InputEvent::MouseMove { dx: 12, dy: -5 }).unwrap();
        let reply = client.recv_control().await.unwrap();
        drop(client);

        let (hello, input) = server_task.await.unwrap();
        assert_eq!(hello, ControlMessage::Hello(peer));
        assert_eq!(input, InputEvent::MouseMove { dx: 12, dy: -5 });
        assert_eq!(reply, ControlMessage::Pong(42));
    }

    #[tokio::test]
    async fn streams_file_over_quic() {
        let identity = DeviceIdentity::generate("file-host").unwrap();
        let fingerprint = identity.fingerprint.clone();
        let server = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
        let addr = server.local_addr().unwrap();

        let src_dir = std::env::temp_dir().join(format!("desksplice-src-{}", uuid_suffix()));
        let dst_dir = std::env::temp_dir().join(format!("desksplice-dst-{}", uuid_suffix()));
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_file = src_dir.join("hello.txt");
        std::fs::write(&src_file, b"desksplice file payload").unwrap();

        let dst_clone = dst_dir.clone();
        let server_task = tokio::spawn(async move {
            let session = server.accept().await.unwrap();
            let (_control, input) = session.split();
            let IncomingStream::File(mut rx) = input.accept_stream().await.unwrap() else {
                panic!("expected file stream");
            };
            let saved = rx.save_to_dir(&dst_clone).await.unwrap();
            drop(server);
            saved
        });

        let client = QuicClient::connect(addr, Some(fingerprint)).await.unwrap();
        let (_control, input) = client.split();
        let sent_meta = input.send_file(&src_file).await.unwrap();
        let (recv_meta, saved_path) = server_task.await.unwrap();

        assert_eq!(sent_meta, recv_meta);
        assert_eq!(std::fs::read(&saved_path).unwrap(), b"desksplice file payload");
        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&dst_dir);
    }

    fn uuid_suffix() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }
}
