use super::*;

/// Requires an isolated OpenSSH config with a disposable saint-wsl-lab host.
#[test]
#[ignore = "requires a disposable SSH host and a staged remote bundle"]
fn live_ssh_lifecycle() {
    let config = std::env::var_os("SAINT_TEST_SSH_CONFIG").expect("SSH fixture config");
    assert!(std::path::Path::new(&config).is_file());
    let root = std::env::temp_dir().join(format!("saint-live-ssh-{}", Uuid::new_v4()));
    let manager = RemoteSshManager::new(SaintPaths::from_base_dir(root.clone()));
    let host = "saint-wsl-lab";
    let entry = DesktopRemoteSshSavedHost {
        host: host.into(),
        remote_root: Some(format!("saint-test-{}", Uuid::new_v4().simple())),
        host_key: None,
        auto_connect: None,
        label: None,
        user: None,
        port: None,
        identity_file: None,
        has_saved_passphrase: None,
    };
    let test = manager.test_host(entry.clone()).unwrap();
    assert!(
        test.reachable && test.authenticated && !test.server_running,
        "{}",
        test.message
    );
    struct Cleanup<'a>(&'a RemoteSshManager, &'a DesktopRemoteSshSavedHost);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let _ = self.0.stop_server(self.1.clone());
                self.0.kill_all_tunnels();
            }
        }
    }
    let _cleanup = Cleanup(&manager, &entry);
    let first = manager.connect(entry.clone()).expect("install and connect");
    let port = first.local_port.expect("tunnel port");
    assert!(RemoteSshManager::answers_health(
        port,
        Duration::from_secs(5)
    ));
    let key = manager.host_key_for_host(host).unwrap();
    assert_eq!(manager.proxy_target_for_host_key(&key).unwrap().0, port);
    assert!(manager.ws_url_for_host(host).is_some());
    assert!(manager.test_host(entry.clone()).unwrap().server_running);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let filename = format!("ssh fixture {}.txt", Uuid::new_v4());
    let workspace = std::env::var("SAINT_TEST_SSH_WORKSPACE").ok();
    if workspace.is_some() {
        use std::io::Write;
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/e2e-rust-server.mjs");
        let mut probe = Command::new("node")
            .arg(script)
            .arg("--ssh-probe")
            .env("SAINT_TEST_SSH_FILE", &filename)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        probe
            .stdin
            .take()
            .unwrap()
            .write_all(manager.ws_url_for_host(host).unwrap().as_bytes())
            .unwrap();
        assert!(probe.wait().unwrap().success());
    }
    // Drop the actual transport to exercise the monitor's loss detection.
    {
        let mut tunnels = manager.tunnels.lock().unwrap();
        let mut masters = manager.masters.lock().unwrap();
        let tunnel = tunnels
            .get_mut(host)
            .or_else(|| masters.get_mut(host))
            .expect("live SSH process");
        tunnel.child.kill().unwrap();
        tunnel.child.wait().unwrap();
    }
    assert_eq!(manager.reconcile_tunnels(), vec![host.to_owned()]);
    assert!(manager.ws_url_for_host(host).is_none());
    let next = manager.reconnect(entry.clone()).expect("reconnect");
    assert!(RemoteSshManager::answers_health(
        next.local_port.unwrap(),
        Duration::from_secs(5)
    ));
    assert_eq!(
        manager.host_key_for_host(host).as_deref(),
        Some(key.as_str())
    );
    if let Some(cwd) = workspace {
        let requests = manager
            .download_requests(&DesktopWorkspaceDownloadInput {
                host: host.into(),
                items: vec![DesktopWorkspaceDownloadItem {
                    cwd,
                    path: filename.clone(),
                    file_name: filename,
                }],
            })
            .unwrap();
        let destination = root.join("download.txt");
        let result = runtime.block_on(RemoteSshManager::save_downloads(
            requests,
            DownloadDestination::File(destination.clone()),
        ));
        assert_eq!(result.saved.len(), 1);
        assert_eq!(
            std::fs::read_to_string(destination).unwrap(),
            "Saint SSH round trip"
        );
    }
    if let Ok(value) = std::env::var("SAINT_TEST_FORWARD_PORT") {
        let remote_port = value.parse().unwrap();
        let forward = manager.forward_port(host, remote_port).unwrap();
        assert_eq!(manager.forward_port(host, remote_port).unwrap(), forward);
        let local = manager
            .forwarded_port_local_port(&key, remote_port)
            .unwrap();
        assert_eq!(forward, format!("http://127.0.0.1:{local}/"));
        runtime.block_on(async {
            let response = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap()
                .get(forward)
                .send()
                .await
                .unwrap();
            assert_eq!(response.text().await.unwrap().trim(), "saint-ssh-test");
        });
    }
    manager.disconnect(host).unwrap();
    assert!(manager.proxy_target_for_host_key(&key).is_none());
    assert!(manager.ws_url_for_host(host).is_none());
    assert!(manager.test_host(entry.clone()).unwrap().server_running);
    manager
        .connect(entry.clone())
        .expect("reuse running server");
    manager.stop_server(entry.clone()).unwrap();
    assert!(!manager.test_host(entry.clone()).unwrap().server_running);
    manager.forget_host(host);
    assert!(manager.host_key_for_host(host).is_none());
    manager.kill_all_tunnels();
    std::fs::remove_dir_all(root).unwrap();
}
