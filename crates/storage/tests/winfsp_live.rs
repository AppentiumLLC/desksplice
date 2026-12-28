#[cfg(target_os = "windows")]
mod winfsp_live_tests {
    use desksplice_net::{DeviceIdentity, QuicClient, QuicServer};
    use desksplice_storage::winfsp_fs::WinFspMount;
    use desksplice_storage::{ShareConfig, StorageHost, StorageMesh};
    use std::path::Path;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn winfsp_mounts_and_lists_reads_writes_files_live() {
        // Skip cleanly if WinFsp driver is not installed on the test machine.
        if !Path::new(r"C:\Program Files (x86)\WinFsp\bin\winfsp-x64.dll").exists() {
            eprintln!("WinFsp DLL not installed; skipping live WinFsp mount test");
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "desksplice-winfsp-live-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("MyFlutterApp").join("lib")).unwrap();
        std::fs::write(
            dir.join("MyFlutterApp").join("lib").join("main.dart"),
            b"void main() => print('hello');\n",
        )
        .unwrap();
        std::fs::write(dir.join("README.txt"), b"root readme").unwrap();

        let identity = DeviceIdentity::generate("mac-sim").unwrap();
        let fp = identity.fingerprint.clone();
        let server = QuicServer::bind("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
        let addr = server.local_addr().unwrap();

        let host = StorageHost::new(vec![ShareConfig {
            id: "Storage".into(),
            name: "Storage".into(),
            path: dir.clone(),
            read_only: false,
        }]);
        let shares_info = host.list_shares_info();

        let host_for_srv = host.clone();
        let srv_task = tokio::spawn(async move {
            let session = server.accept().await.unwrap();
            let (_ctrl, input) = session.split();
            let _ = host_for_srv.serve_peer(input).await;
            drop(server);
        });

        let client = QuicClient::connect(addr, Some(fp)).await.unwrap();
        let (_ctrl, input) = client.split();

        let mesh = StorageMesh::new();
        mesh.attach_peer("TestMac".into(), input, shares_info);

        // Pick a free drive letter for the live test (V:, U:, T:, S:, R:)
        let drive = ['V', 'U', 'T', 'S', 'R']
            .into_iter()
            .map(|c| format!("{c}:"))
            .find(|d| !Path::new(&format!("{d}\\")).exists())
            .expect("no free drive letter for WinFsp test");

        let mut mount = WinFspMount::start(mesh, &drive, tokio::runtime::Handle::current())
            .expect("WinFspMount::start failed");

        // Verify Windows GetVolumePathNameW recognizes the mounted volume (no Error 1005).
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetVolumePathNameW(
                lpszFileName: *const u16,
                lpszVolumePathName: *mut u16,
                cchBufferLength: u32,
            ) -> i32;
        }
        let probe: Vec<u16> = format!("{drive}\\TestMac\\Storage\\README.txt\0")
            .encode_utf16()
            .collect();
        let mut out_vol = vec![0u16; 260];
        let ok = unsafe { GetVolumePathNameW(probe.as_ptr(), out_vol.as_mut_ptr(), 260) };
        assert_ne!(
            ok,
            0,
            "GetVolumePathNameW failed with OS error {:?}",
            std::io::Error::last_os_error()
        );

        // Verify root directory lists TestMac
        let root_entries: Vec<String> = std::fs::read_dir(format!("{drive}\\"))
            .expect("read_dir root failed")
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            root_entries.contains(&"TestMac".to_string()),
            "root entries missing TestMac: {root_entries:?}"
        );

        // Verify peer directory lists Storage
        let peer_entries: Vec<String> = std::fs::read_dir(format!("{drive}\\TestMac"))
            .expect("read_dir peer failed")
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            peer_entries.contains(&"Storage".to_string()),
            "peer entries missing Storage: {peer_entries:?}"
        );

        // Verify share directory lists MyFlutterApp and README.txt
        let share_entries: Vec<String> = std::fs::read_dir(format!("{drive}\\TestMac\\Storage"))
            .expect("read_dir share failed")
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            share_entries.contains(&"MyFlutterApp".to_string()),
            "share entries missing MyFlutterApp: {share_entries:?}"
        );
        assert!(
            share_entries.contains(&"README.txt".to_string()),
            "share entries missing README.txt: {share_entries:?}"
        );

        // Verify reading nested file
        let dart_content =
            std::fs::read_to_string(format!("{drive}\\TestMac\\Storage\\MyFlutterApp\\lib\\main.dart"))
                .expect("read nested dart file failed");
        assert_eq!(dart_content, "void main() => print('hello');\n");

        // Verify creating directory and writing a new file
        let new_dir = format!("{drive}\\TestMac\\Storage\\NewProject");
        std::fs::create_dir(&new_dir).expect("create_dir failed");
        let new_file = format!("{new_dir}\\index.php");
        std::fs::write(&new_file, b"<?php echo 'ok';").expect("write new file failed");
        assert_eq!(
            std::fs::read_to_string(&new_file).expect("read new file failed"),
            "<?php echo 'ok';"
        );

        // Verify rename and delete
        let renamed_file = format!("{new_dir}\\app.php");
        std::fs::rename(&new_file, &renamed_file).expect("rename failed");
        assert_eq!(
            std::fs::read_to_string(&renamed_file).expect("read renamed failed"),
            "<?php echo 'ok';"
        );
        std::fs::remove_file(&renamed_file).expect("remove_file failed");
        std::fs::remove_dir(&new_dir).expect("remove_dir failed");

        mount.stop();
        srv_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
