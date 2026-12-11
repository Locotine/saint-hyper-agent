// FILE: fast_tools_bridge.rs
// Purpose: Standalone dev/test/benchmark launcher for `FastToolsHostManager`.
//          Not packaged in `saint-desktop` releases; prints `{port, token}` on
//          stdout and serves loopback requests until stdin closes.

use saint_desktop_lib::fast_tools_host::FastToolsHostManager;
use std::io::{self, Read, Write};

fn main() {
    let host = FastToolsHostManager::start();
    if host.bridge_port() == 0 {
        eprintln!("Failed to bind fast_tools_host loopback listener.");
        std::process::exit(1);
    }
    let line = serde_json::json!({
        "port": host.bridge_port(),
        "token": host.bridge_token(),
    });
    println!("{line}");
    let _ = io::stdout().flush();

    let mut sink = Vec::new();
    let _ = io::stdin().read_to_end(&mut sink);
    host.stop_sync();
}
