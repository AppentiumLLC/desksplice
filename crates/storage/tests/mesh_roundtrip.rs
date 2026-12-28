use desksplice_net::{DeviceIdentity, QuicClient, QuicServer};
use desksplice_storage::{NfsServer, ShareConfig, StorageHost, StorageMesh, WebDavServer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test]
async fn quic_storage_mesh_and_webdav_roundtrip() {
    let dir = std::env::temp_dir().join(format!(
        "desksplice-mesh-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let identity = DeviceIdentity::generate("mac-hub").unwrap();
    let fp = identity.fingerprint.clone();
    let server = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
    let addr = server.local_addr().unwrap();

    let host = StorageHost::new(vec![ShareConfig {
        id: "SSD-Code".into(),
        name: "SSD-Code".into(),
        path: dir.clone(),
        read_only: false,
    }]);
    let shares_info = host.list_shares_info();

    let host_for_srv = host.clone();
    let srv_task = tokio::spawn(async move {
        let session = server.accept().await.unwrap();
        let (_ctrl, input) = session.split();
        let _handle = host_for_srv.serve_peer(input).await;
        drop(server);
    });

    let client = QuicClient::connect(addr, Some(fp)).await.unwrap();
    let (_ctrl, input) = client.split();

    let mesh = StorageMesh::new();
    mesh.attach_peer("MacBook".into(), input, shares_info);

    // Create a Laravel/Flutter-style file via mesh
    mesh.mkdir("MacBook/SSD-Code/flutter_app").await.unwrap();
    mesh.write(
        "MacBook/SSD-Code/flutter_app/pubspec.yaml",
        0,
        b"name: my_app\n",
        true,
    )
    .await
    .unwrap();

    let read_back = mesh
        .read_all("MacBook/SSD-Code/flutter_app/pubspec.yaml")
        .await
        .unwrap();
    assert_eq!(read_back, b"name: my_app\n");

    // Verify embedded WebDAV server serves the exact same file over HTTP
    let webdav = WebDavServer::start(mesh.clone()).await.unwrap();
    let mut tcp = TcpStream::connect(webdav.addr()).await.unwrap();
    tcp.write_all(
        b"GET /MacBook/SSD-Code/flutter_app/pubspec.yaml HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let mut resp = String::new();
    tcp.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 200 OK"));
    assert!(resp.ends_with("name: my_app\n"));

    // Verify embedded NFSv3 server binds and accepts MOUNTv3 NULL RPC
    let nfs = NfsServer::start(mesh.clone()).await.unwrap();
    let mut nfs_tcp = TcpStream::connect(nfs.addr()).await.unwrap();
    // ONC-RPC CALL: xid=1, CALL=0, rpcvers=2, prog=100005 (MOUNT), vers=3, proc=0 (NULL), cred=0/0, verf=0/0
    let mut rpc_call = Vec::new();
    for word in [1u32, 0, 2, 100_005, 3, 0, 0, 0, 0, 0] {
        rpc_call.extend_from_slice(&word.to_be_bytes());
    }
    let rec_hdr = (0x8000_0000u32 | (rpc_call.len() as u32)).to_be_bytes();
    nfs_tcp.write_all(&rec_hdr).await.unwrap();
    nfs_tcp.write_all(&rpc_call).await.unwrap();
    let mut reply_hdr = [0u8; 4];
    nfs_tcp.read_exact(&mut reply_hdr).await.unwrap();
    let reply_len = (u32::from_be_bytes(reply_hdr) & 0x7FFF_FFFF) as usize;
    let mut reply = vec![0u8; reply_len];
    nfs_tcp.read_exact(&mut reply).await.unwrap();
    // xid=1, REPLY=1, MSG_ACCEPTED=0, verf=0/0, ACCEPT_SUCCESS=0
    assert_eq!(u32::from_be_bytes(reply[0..4].try_into().unwrap()), 1);
    assert_eq!(u32::from_be_bytes(reply[4..8].try_into().unwrap()), 1);
    assert_eq!(u32::from_be_bytes(reply[20..24].try_into().unwrap()), 0);

    webdav.stop();
    nfs.stop();
    srv_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
