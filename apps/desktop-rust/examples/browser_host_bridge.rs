// FILE: browser_host_bridge.rs
// Purpose: Standalone dev/test launcher for `BrowserManager`'s RPC pipe server
//          (`SAINT_BROWSER_HOST_PIPE_PATH` / `SAINT_BROWSER_HOST_CAPABILITY`).
//          Not packaged in `saint-desktop` releases; prints `{pipePath, capability}`
//          on stdout and serves requests until stdin closes.

use saint_desktop_lib::browser::{serve_rpc_pipe_loop, BrowserManager};
use std::io::{self, Read, Write};
use std::sync::Arc;

fn main() {
    let manager = Arc::new(BrowserManager::new());
    let pipe_path = manager.pipe_path().to_string();
    let capability = manager.capability().to_string();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to start tokio runtime");

    let mgr_for_loop = Arc::clone(&manager);
    let path_for_loop = pipe_path.clone();
    rt.spawn(async move {
        serve_rpc_pipe_loop(path_for_loop, mgr_for_loop, None).await;
    });

    // Brief yield so the named pipe / Unix socket listener binds before advertising.
    std::thread::sleep(std::time::Duration::from_millis(40));

    let line = serde_json::json!({
        "pipePath": pipe_path,
        "capability": capability,
    });
    println!("{line}");
    let _ = io::stdout().flush();

    let mut sink = Vec::new();
    let _ = io::stdin().read_to_end(&mut sink);
    manager.stop_rpc_pipe_server();
}
