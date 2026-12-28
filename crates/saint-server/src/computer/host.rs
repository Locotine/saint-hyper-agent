//! The desktop app's Computer host, which owns the driver (TypeScript
//! `CuaComputerBackend.host`). One request is one JSON line on a local socket.

use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(35);
/// The person's own pointer or keyboard, which the desktop may ask them about first.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(330);
const MAX_REPLY_BYTES: u64 = 96 * 1024 * 1024;

/// Where the desktop app listens, and the secret that proves this server is its own.
#[derive(Clone)]
pub(crate) struct Endpoint {
    path: String,
    capability: String,
}

/// Why no answer came back.
#[derive(Debug, PartialEq)]
pub(crate) struct Unanswered {
    /// The request may have reached the host.
    pub sent: bool,
    pub message: &'static str,
}

impl Endpoint {
    pub fn from_env() -> Option<Self> {
        let path = std::env::var("SAINT_CUA_HOST_SOCKET").ok()?;
        let capability = std::env::var("SAINT_BROWSER_HOST_CAPABILITY").ok()?;
        Self::new(path, capability)
    }

    pub fn new(path: String, capability: String) -> Option<Self> {
        let known = !cfg!(windows) || path.starts_with(r"\\.\pipe\saint-cua-host-");
        (known && !path.trim().is_empty() && capability.len() >= 32)
            .then_some(Self { path, capability })
    }

    /// Sends `request` and returns the host's reply. Dropping the future hangs up.
    pub async fn exchange(&self, mut request: Value) -> Result<Value, Unanswered> {
        request["capability"] = json!(self.capability);
        let limit = if request["deliveryMode"] == "foreground" {
            CONSENT_TIMEOUT
        } else {
            REQUEST_TIMEOUT
        };

        let lost = |sent| Unanswered {
            sent,
            message: "The Saint desktop app did not answer.",
        };
        let connect = async {
            #[cfg(windows)]
            let socket = tokio::net::windows::named_pipe::ClientOptions::new().open(&self.path);
            #[cfg(unix)]
            let socket = tokio::net::UnixStream::connect(&self.path).await;
            socket.map_err(|_| Unanswered {
                sent: false,
                message: "The Saint desktop app is not reachable.",
            })
        };
        let answer = async {
            let mut socket = connect.await?;
            socket
                .write_all(format!("{request}\n").as_bytes())
                .await
                .map_err(|_| lost(true))?;
            let mut line = Vec::new();
            BufReader::new(socket)
                .take(MAX_REPLY_BYTES)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|_| lost(true))?;
            if !line.ends_with(b"\n") {
                return Err(lost(true));
            }
            serde_json::from_slice(&line).map_err(|_| lost(true))
        };
        tokio::time::timeout(limit, answer)
            .await
            .unwrap_or_else(|_| Err(lost(true)))
    }
}
