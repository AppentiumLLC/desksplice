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

#[tokio::test]
async fn auxiliary_session_does_not_clobber_active_storage_peer_and_share_health_reports_errors() {
    let dir = std::env::temp_dir().join(format!(
        "desksplice-mesh-health-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let missing_dir = dir.join("unmounted-ssd");
    std::fs::create_dir_all(&dir).unwrap();

    let host = StorageHost::new(vec![
        ShareConfig {
            id: "Projects".into(),
            name: "Projects".into(),
            path: dir.clone(),
            read_only: false,
        },
        ShareConfig {
            id: "MissingSSD".into(),
            name: "MissingSSD".into(),
            path: missing_dir.clone(),
            read_only: false,
        },
    ]);

    // Host must report health accurately: Projects accessible, MissingSSD unavailable with error.
    let statuses = host.shares_status();
    assert_eq!(statuses.len(), 2);
    assert!(statuses[0].accessible && statuses[0].error.is_none());
    assert!(!statuses[1].accessible && statuses[1].error.is_some());

    // Only accessible shares are advertised over the wire.
    let advertised = host.list_shares_info();
    assert_eq!(advertised.len(), 1);
    assert_eq!(advertised[0].id, "Projects");

    // Set up primary storage server + a dummy non-storage server (simulating viewer / window-list).
    let id_primary = DeviceIdentity::generate("mac-primary").unwrap();
    let fp_primary = id_primary.fingerprint.clone();
    let srv_primary = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &id_primary).unwrap();
    let addr_primary = srv_primary.local_addr().unwrap();

    let host_for_srv = host.clone();
    let srv_primary_task = tokio::spawn(async move {
        let session = srv_primary.accept().await.unwrap();
        let (_ctrl, input) = session.split();
        let _h = host_for_srv.serve_peer(input).await;
        drop(srv_primary);
    });

    let id_aux = DeviceIdentity::generate("mac-aux").unwrap();
    let fp_aux = id_aux.fingerprint.clone();
    let srv_aux = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &id_aux).unwrap();
    let addr_aux = srv_aux.local_addr().unwrap();
    let srv_aux_task = tokio::spawn(async move {
        // Accepts connection, drops it immediately (never serves StorageRpc).
        let session = srv_aux.accept().await.unwrap();
        drop(session);
        drop(srv_aux);
    });

    let client_primary = QuicClient::connect(addr_primary, Some(fp_primary)).await.unwrap();
    let (_c1, input_primary) = client_primary.split();

    let mesh = StorageMesh::new();
    let sid1 = mesh
        .probe_and_attach_peer("Sajeebs-Mac-mini-5".into(), input_primary, None)
        .await
        .expect("primary storage peer should verify and attach");

    // Verify share access works end-to-end.
    mesh.verify_share_access("Sajeebs-Mac-mini-5", "Projects")
        .await
        .expect("Projects share should be accessible");

    // Auxiliary connection (without StorageHost) must fail probe and MUST NOT clobber primary peer.
    let client_aux = QuicClient::connect(addr_aux, Some(fp_aux)).await.unwrap();
    let (_c2, input_aux) = client_aux.split();
    assert!(
        mesh.probe_and_attach_peer("Sajeebs-Mac-mini-5".into(), input_aux, None)
            .await
            .is_err()
    );

    let peers = mesh.list_remote_peers();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].peer_name, "Sajeebs-Mac-mini-5");
    assert_eq!(peers[0].shares.len(), 1);
    assert_eq!(peers[0].shares[0].id, "Projects");

    // Refreshing dynamically picks up newly created share once its path becomes accessible.
    std::fs::create_dir_all(&missing_dir).unwrap();
    let refreshed = mesh.refresh_all_peers().await;
    assert_eq!(refreshed[0].shares.len(), 2);

    mesh.detach_peer_session("Sajeebs-Mac-mini-5", sid1);
    assert!(mesh.list_remote_peers().is_empty());

    srv_primary_task.abort();
    srv_aux_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn serve_peer_abort_cleans_up_event_task_and_active_peers() {
    let identity = DeviceIdentity::generate("cleanup-host").unwrap();
    let fp = identity.fingerprint.clone();
    let server = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
    let addr = server.local_addr().unwrap();

    let host = StorageHost::new(vec![]);
    assert_eq!(host.event_subscriber_count(), 0);

    let host_for_srv = host.clone();
    let srv_task = tokio::spawn(async move {
        let session = server.accept().await.unwrap();
        let (_ctrl, input) = session.split();
        let handle = host_for_srv.serve_peer(input);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(host_for_srv.active_peer_count(), 1);
        assert_eq!(host_for_srv.event_subscriber_count(), 1);
        handle.abort();
        let _ = handle.await;
        // Allow aborted inner event_task to drop its broadcast::Receiver.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(server);
    });

    let client = QuicClient::connect(addr, Some(fp)).await.unwrap();
    let (_ctrl, input) = client.split();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    srv_task.await.unwrap();
    assert_eq!(host.active_peer_count(), 0);
    assert_eq!(host.event_subscriber_count(), 0);
    input.close("done");
}

#[tokio::test]
async fn graceful_disconnect_and_transparent_rpc_retry_keeps_peer_mounted() {
    let dir = std::env::temp_dir().join(format!(
        "desksplice-mesh-grace-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("hello.txt"), b"survived-reconnect").unwrap();

    let identity = DeviceIdentity::generate("grace-mac").unwrap();
    let fp = identity.fingerprint.clone();
    let server = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
    let addr = server.local_addr().unwrap();

    let host = StorageHost::new(vec![ShareConfig {
        id: "Projects".into(),
        name: "Projects".into(),
        path: dir.clone(),
        read_only: false,
    }]);
    let shares_info = host.list_shares_info();

    let host_for_srv = host.clone();
    let srv_task = tokio::spawn(async move {
        let mut _handles = Vec::new();
        while let Ok(session) = server.accept().await {
            let (_ctrl, input) = session.split();
            _handles.push(host_for_srv.serve_peer(input));
        }
    });

    let c1 = QuicClient::connect(addr, Some(fp.clone())).await.unwrap();
    let (_ctrl1, input1) = c1.split();
    let mesh = StorageMesh::new();
    let sid1 = mesh.attach_peer("GraceMac".into(), input1, shares_info.clone());

    // Simulate transient disconnect with grace period.
    mesh.mark_session_disconnected_with_grace(
        "GraceMac",
        sid1,
        std::time::Duration::from_secs(5),
    );

    // Peer must stay mounted in root readdir while status reports Reconnecting.
    let root_entries = mesh.readdir("").await.unwrap();
    assert!(root_entries.iter().any(|e| e.name == "GraceMac"));
    let peer_state = mesh.list_remote_peers();
    assert_eq!(
        peer_state[0].status,
        desksplice_storage::PeerStorageStatus::Reconnecting
    );

    // Start a read while disconnected; attach a fresh session 150ms later and verify read succeeds.
    let mesh_for_read = mesh.clone();
    let read_task = tokio::spawn(async move {
        mesh_for_read
            .read("GraceMac/Projects/hello.txt", 0, 64)
            .await
    });

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let c2 = QuicClient::connect(addr, Some(fp)).await.unwrap();
    let (_ctrl2, input2) = c2.split();
    let sid2 = mesh.attach_peer("GraceMac".into(), input2, shares_info);

    let (data, eof) = read_task
        .await
        .unwrap()
        .expect("in-flight read should succeed after reconnect");
    assert_eq!(data, b"survived-reconnect");
    assert!(eof);

    mesh.detach_peer_session("GraceMac", sid2);
    srv_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn block_read_ahead_cache_serves_small_reads_and_invalidates_on_write() {
    let dir = std::env::temp_dir().join(format!(
        "desksplice-mesh-blocks-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // Create a 1.2 MiB deterministic file spanning 3 × 512 KiB blocks.
    let total_len = 1_258_291usize;
    let payload: Vec<u8> = (0..total_len).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.join("big.bin"), &payload).unwrap();

    let identity = DeviceIdentity::generate("block-mac").unwrap();
    let fp = identity.fingerprint.clone();
    let server = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
    let addr = server.local_addr().unwrap();

    let host = StorageHost::new(vec![ShareConfig {
        id: "Projects".into(),
        name: "Projects".into(),
        path: dir.clone(),
        read_only: false,
    }]);
    let shares_info = host.list_shares_info();

    let host_for_srv = host.clone();
    let srv_task = tokio::spawn(async move {
        let session = server.accept().await.unwrap();
        let (_ctrl, input) = session.split();
        let _h = host_for_srv.serve_peer(input).await;
        drop(server);
    });

    let client = QuicClient::connect(addr, Some(fp)).await.unwrap();
    let (_ctrl, input) = client.split();
    let mesh = StorageMesh::new();
    let sid = mesh.attach_peer("BlockMac".into(), input, shares_info);

    // Read entire 1.2 MiB file in 16 KiB WinFsp-sized chunks.
    let mut assembled = Vec::with_capacity(total_len);
    let mut offset = 0u64;
    loop {
        let (chunk, eof) = mesh
            .read("BlockMac/Projects/big.bin", offset, 16 * 1024)
            .await
            .unwrap();
        offset += chunk.len() as u64;
        assembled.extend_from_slice(&chunk);
        if eof {
            break;
        }
        assert!(!chunk.is_empty(), "unexpected empty chunk before EOF at offset {offset}");
    }
    assert_eq!(assembled.len(), payload.len());
    assert_eq!(assembled, payload);

    // Overwrite a range spanning block 0 and verify immediate cache invalidation.
    let patch = b"PATCHED-BLOCK-DATA";
    mesh.write("BlockMac/Projects/big.bin", 1024, patch, false)
        .await
        .unwrap();
    let (read_back, eof) = mesh
        .read("BlockMac/Projects/big.bin", 1024, patch.len() as u32)
        .await
        .unwrap();
    assert_eq!(read_back, patch);
    assert!(!eof);

    mesh.detach_peer_session("BlockMac", sid);
    srv_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
