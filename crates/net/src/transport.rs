use crate::identity::{DeviceIdentity, PeerCertVerifier};
use bytes::Bytes;
use onedesktop_protocol::{
    ControlMessage, InputEvent, ProtocolError, VideoFrameHeader, decode_datagram, encode_datagram,
    encode_frame,
};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Connection, Endpoint, RecvStream, SendStream, ServerConfig, TransportConfig};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use thiserror::Error;

const ALPN_ONEDESKTOP: &[u8] = b"onedesktop/1";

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
        if len > onedesktop_protocol::codec::MAX_FRAME_BYTES {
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
        if header_len > onedesktop_protocol::codec::MAX_FRAME_BYTES {
            return Err(NetError::Protocol(ProtocolError::FrameTooLarge(header_len)));
        }
        let mut header_bytes = vec![0u8; header_len];
        self.recv.read_exact(&mut header_bytes).await?;
        let header: VideoFrameHeader = decode_datagram(&header_bytes)?;
        let payload_len = header.payload_len as usize;
        if payload_len > onedesktop_protocol::codec::MAX_FRAME_BYTES * 4 {
            return Err(NetError::Protocol(ProtocolError::FrameTooLarge(payload_len)));
        }
        let mut payload = vec![0u8; payload_len];
        self.recv.read_exact(&mut payload).await?;
        Ok((header, payload))
    }
}

#[derive(Clone)]
pub struct InputChannel {
    connection: Connection,
}

impl InputChannel {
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
        let send = self.connection.open_uni().await?;
        Ok(VideoSender { send })
    }

    pub async fn accept_video_receiver(&self) -> Result<VideoReceiver, NetError> {
        let recv = self.connection.accept_uni().await?;
        Ok(VideoReceiver { recv })
    }
}

pub struct PeerSession {
    control: ControlChannel,
    input: InputChannel,
}

impl PeerSession {
    pub fn remote_addr(&self) -> SocketAddr {
        self.input.connection.remote_address()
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
        tls.alpn_protocols = vec![ALPN_ONEDESKTOP.to_vec()];

        let quic_tls = QuicServerConfig::try_from(tls)
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        let mut server_config = ServerConfig::with_crypto(Arc::new(quic_tls));

        let mut transport = TransportConfig::default();
        transport.datagram_receive_buffer_size(Some(65536));
        server_config.transport_config(Arc::new(transport));

        let endpoint = Endpoint::server(server_config, addr)?;
        Ok(Self { endpoint })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        Ok(self.endpoint.local_addr()?)
    }

    pub async fn accept(&self) -> Result<PeerSession, NetError> {
        let incoming = self.endpoint.accept().await.ok_or(NetError::Closed)?;
        let connection = incoming.await?;
        let (send, recv) = connection.accept_bi().await?;
        Ok(PeerSession {
            control: ControlChannel { send, recv },
            input: InputChannel { connection },
        })
    }
}

pub struct QuicClient;

impl QuicClient {
    pub async fn connect(
        addr: SocketAddr,
        expected_fingerprint: Option<String>,
    ) -> Result<PeerSession, NetError> {
        let mut tls = rustls::ClientConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(PeerCertVerifier::new(expected_fingerprint))
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN_ONEDESKTOP.to_vec()];

        let quic_tls = QuicClientConfig::try_from(tls)
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        let mut client_config = ClientConfig::new(Arc::new(quic_tls));

        let mut transport = TransportConfig::default();
        transport.datagram_receive_buffer_size(Some(65536));
        client_config.transport_config(Arc::new(transport));

        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        let mut endpoint = Endpoint::client(bind_addr)?;
        endpoint.set_default_client_config(client_config);

        let connection = endpoint.connect(addr, "onedesktop.local")?.await?;
        let (send, recv) = connection.open_bi().await?;
        Ok(PeerSession {
            control: ControlChannel { send, recv },
            input: InputChannel { connection },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onedesktop_protocol::{DeviceId, OsKind, PeerInfo};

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

        let mut client = QuicClient::connect(addr, Some(fingerprint)).await.unwrap();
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
}
