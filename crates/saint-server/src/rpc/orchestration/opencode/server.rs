//! The `opencode serve` process a turn talks to, or the server the account names (TypeScript
//! `opencodeRuntime.ts` and `openCodeProtocol.ts`).

use std::{
    net::TcpListener,
    process::Stdio,
    time::{Duration, Instant},
};

use base64::Engine;
use reqwest::{Method, Response};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Child,
    task::JoinHandle,
};
use uuid::Uuid;

use super::{Account, NAME};
use crate::AppState;

const START_LIMIT: Duration = Duration::from_secs(20);
const RESTART_AFTER: Duration = Duration::from_millis(500);
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
const USERNAME: &str = "opencode";
const READY: &str = "listening on ";
/// How much of the CLI's own words an error keeps.
const MAX_SAID_CHARS: usize = 2_000;

/// Why there is no server.
pub(super) enum NoServer {
    /// This CLI cannot run as a server Saint understands.
    Unavailable(String),
    Failed(String),
}

/// Why a request did not work.
pub(super) struct Refused {
    pub status: Option<u16>,
    pub message: String,
}

/// How to talk to a server.
#[derive(Clone)]
pub(super) struct Link {
    http: reqwest::Client,
    base: String,
    authorization: Option<String>,
    pub(super) directory: String,
    /// Whether the server speaks version 2 of the protocol.
    pub(super) v2: bool,
}

pub(super) struct Server {
    link: Link,
    process: Option<Process>,
}

impl std::ops::Deref for Server {
    type Target = Link;

    fn deref(&self) -> &Link {
        &self.link
    }
}

struct Process {
    child: Child,
    errors: JoinHandle<String>,
    _tree: Box<dyn std::any::Any + Send + Sync>,
}

/// The server's event stream.
pub(super) struct Events {
    response: Response,
    buffer: Vec<u8>,
    /// Bytes of `buffer` known to have no line end.
    scanned: usize,
}

fn basic(password: &str) -> String {
    let pair = format!("{USERNAME}:{password}");
    let pair = base64::engine::general_purpose::STANDARD.encode(pair);
    format!("Basic {pair}")
}

fn last_words(said: &str) -> String {
    let said = crate::thread_diagnostics::redact_sensitive_string(said.trim());
    let skip = said.chars().count().saturating_sub(MAX_SAID_CHARS);
    said.chars().skip(skip).collect()
}

/// OpenCode's own words for an error body or a `session.error`.
pub(super) fn error_message(error: &Value) -> Option<&str> {
    [
        &error["data"]["message"],
        &error["message"],
        &error["error"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|message| !message.is_empty())
}

impl Server {
    /// Connects to the account's server, or starts one that lives as long as the turn.
    /// `asks` keeps everything in it from acting without permission.
    pub async fn open(
        state: &AppState,
        account: &Account,
        directory: &str,
        asks: bool,
    ) -> Result<Self, NoServer> {
        let mut server = match &account.external {
            Some((url, password)) => Self {
                link: Link {
                    http: client(false)?,
                    base: url.trim().trim_end_matches('/').to_string(),
                    authorization: password.as_deref().map(basic),
                    directory: directory.to_string(),
                    v2: false,
                },
                process: None,
            },
            None => {
                let begun = Instant::now();
                match Self::start(state, account, directory, asks).await {
                    // Two that start together before there is a database both create it, and one
                    // of them stops over that. It works once the database is there.
                    Err(NoServer::Unavailable(reason)) if begun.elapsed() < START_LIMIT => {
                        tracing::info!(%reason, "starting OpenCode once more");
                        tokio::time::sleep(RESTART_AFTER).await;
                        Self::start(state, account, directory, asks).await?
                    }
                    started => started?,
                }
            }
        };
        server.link.v2 = server.is_v2().await?;
        Ok(server)
    }

    async fn start(
        state: &AppState,
        account: &Account,
        directory: &str,
        asks: bool,
    ) -> Result<Self, NoServer> {
        let port = TcpListener::bind("127.0.0.1:0").and_then(|socket| socket.local_addr());
        let port = port
            .map_err(|error| NoServer::Failed(format!("No free port for {NAME}: {error}")))?
            .port();
        let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let mut command = crate::provider_runtime::build_spawn_command(&account.binary);
        command
            .args(["serve", "--hostname", "127.0.0.1", "--port"])
            .arg(port.to_string())
            .envs(state.gitlab_auth.child_env_for_scope(None).await)
            .envs(
                account
                    .environment
                    .iter()
                    .map(|(name, value)| (name, value)),
            )
            .env("OPENCODE_SERVER_USERNAME", USERNAME)
            .env("OPENCODE_SERVER_PASSWORD", &password)
            // Version 2 reads this one first, even when it was inherited.
            .env("OPENCODE_PASSWORD", &password)
            .current_dir(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if account.experimental_web_sockets {
            command.env("OPENCODE_EXPERIMENTAL_WEBSOCKETS", "true");
        }
        if asks {
            // Rules of a session do not reach its subagents, which would run without asking.
            // Version 2 passes them on and does not read this.
            command.env("OPENCODE_PERMISSION", json!({ "*": "ask" }).to_string());
        }
        let started = crate::provider_runtime::spawn_agent(state, &mut command);
        let (mut child, tree) = started
            .map_err(|error| NoServer::Unavailable(format!("Failed to start {NAME}: {error}")))?;
        let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(NoServer::Failed(format!("{NAME} has no output to read.")));
        };
        let errors = tokio::spawn(async move {
            let mut said = Vec::new();
            let _ = stderr.read_to_end(&mut said).await;
            String::from_utf8_lossy(&said).into_owned()
        });
        let mut lines = BufReader::new(stdout).lines();
        let ready = async {
            let mut said = String::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some((_, url)) = line.split_once(READY) {
                    return Ok(url.trim().trim_end_matches('/').to_string());
                }
                said.push_str(&line);
                said.push('\n');
            }
            Err(said)
        };
        let base = match tokio::time::timeout(START_LIMIT, ready).await {
            Ok(Ok(base)) => base,
            Ok(Err(said)) => {
                let errors = tokio::time::timeout(Duration::from_secs(1), errors).await;
                let errors = errors.ok().and_then(Result::ok).unwrap_or_default();
                let said = last_words(&format!("{said}{errors}"));
                return Err(NoServer::Unavailable(if said.is_empty() {
                    format!("{NAME} stopped before its server was ready.")
                } else {
                    format!("{NAME} could not start its server: {said}")
                }));
            }
            Err(_) => {
                return Err(NoServer::Unavailable(format!(
                    "{NAME} did not start its server within {}s.",
                    START_LIMIT.as_secs()
                )));
            }
        };
        // Its output has to keep flowing, or the server stops at a full pipe.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        Ok(Self {
            link: Link {
                http: client(true)?,
                base,
                authorization: Some(basic(&password)),
                directory: directory.to_string(),
                v2: false,
            },
            process: Some(Process {
                child,
                errors,
                _tree: Box::new(tree),
            }),
        })
    }

    /// Whether Saint started this server, so everything in it belongs to the turn.
    pub fn is_own(&self) -> bool {
        self.process.is_some()
    }

    pub fn pid(&self) -> Option<u32> {
        self.process.as_ref()?.child.id()
    }

    /// Version 2 answers here with JSON; version 1 serves its web app or nothing.
    async fn is_v2(&self) -> Result<bool, NoServer> {
        let response = self.send(Method::GET, "/api/info", None).await;
        let response = response.map_err(|refused| NoServer::Failed(refused.message))?;
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(NoServer::Failed(format!(
                "{NAME} rejected the server password (HTTP {}).",
                status.as_u16()
            )));
        }
        let kind = response.headers().get(reqwest::header::CONTENT_TYPE);
        let json = kind
            .and_then(|kind| kind.to_str().ok())
            .is_some_and(|kind| kind.contains("application/json"));
        if status.is_success() && json {
            return Ok(true);
        }
        if status.is_success() || matches!(status.as_u16(), 404 | 405) {
            return Ok(false);
        }
        Err(NoServer::Failed(format!(
            "{NAME} server info failed (HTTP {}).",
            status.as_u16()
        )))
    }

    pub fn link(&self) -> Link {
        self.link.clone()
    }

    /// What the CLI said before it stopped.
    pub async fn last_words(&mut self) -> String {
        let Some(process) = &mut self.process else {
            return String::new();
        };
        let said = tokio::time::timeout(Duration::from_secs(1), &mut process.errors).await;
        last_words(&said.ok().and_then(Result::ok).unwrap_or_default())
    }

    pub async fn stop(mut self) {
        if let Some(process) = &mut self.process {
            let _ = process.child.kill().await;
        }
    }
}

impl Link {
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Response, Refused> {
        let folder = if self.v2 {
            "location[directory]"
        } else {
            "directory"
        };
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .query(&[(folder, &self.directory)]);
        if let Some(authorization) = &self.authorization {
            request = request.header(reqwest::header::AUTHORIZATION, authorization);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        request.send().await.map_err(|error| Refused {
            status: None,
            message: format!("{NAME} server error: {}", error.without_url()),
        })
    }

    /// Sends a request and reads its JSON answer, `null` when it has none. Waits for as long as
    /// the server takes.
    pub async fn finish(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, Refused> {
        let response = self.send(method, path, body).await?;
        let status = response.status();
        let text = response.text().await.map_err(|error| Refused {
            status: Some(status.as_u16()),
            message: format!("{NAME} server error: {}", error.without_url()),
        })?;
        let value: Value = serde_json::from_str(&text).unwrap_or_default();
        if status.is_success() {
            return Ok(value);
        }
        let status = status.as_u16();
        let message = match error_message(&value) {
            Some(message) => format!("{message} (HTTP {status})"),
            None => format!("{NAME} server error (HTTP {status})."),
        };
        Err(Refused {
            status: Some(status),
            message,
        })
    }

    /// [`Self::finish`] for a request that is answered at once.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, Refused> {
        let answered = self.finish(method, path, body);
        let answered = tokio::time::timeout(REQUEST_LIMIT, answered).await;
        answered.unwrap_or_else(|_| {
            Err(Refused {
                status: None,
                message: format!("{NAME} did not answer within {}s.", REQUEST_LIMIT.as_secs()),
            })
        })
    }

    pub async fn get(&self, path: &str) -> Result<Value, Refused> {
        self.call(Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, Refused> {
        self.call(Method::POST, path, Some(body)).await
    }

    /// Subscribes to the events, and returns once the server has begun to send them.
    pub async fn events(&self) -> Result<Events, Refused> {
        let subscribed = async {
            let path = if self.v2 { "/api/event" } else { "/event" };
            let response = self.send(Method::GET, path, None).await?;
            let status = response.status().as_u16();
            let mut events = Events {
                response,
                buffer: Vec::new(),
                scanned: 0,
            };
            let first = if status == 200 {
                events.next().await
            } else {
                None
            };
            first.map(|_| events).ok_or(Refused {
                status: Some(status),
                message: format!("{NAME} sent no events (HTTP {status})."),
            })
        };
        let subscribed = tokio::time::timeout(START_LIMIT, subscribed).await;
        subscribed.unwrap_or_else(|_| {
            Err(Refused {
                status: None,
                message: format!("{NAME} did not begin to send events."),
            })
        })
    }
}

fn client(own: bool) -> Result<reqwest::Client, NoServer> {
    let mut builder = reqwest::Client::builder().connect_timeout(Duration::from_secs(10));
    if own {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|error| NoServer::Failed(format!("{NAME} client error: {error}")))
}

impl Events {
    /// The next event, or `None` when the stream ended. Safe to cancel: what was read stays.
    pub async fn next(&mut self) -> Option<Value> {
        loop {
            let end = self.buffer[self.scanned..].iter().position(|b| *b == b'\n');
            if let Some(end) = end {
                let line: Vec<u8> = self.buffer.drain(..=self.scanned + end).collect();
                self.scanned = 0;
                let event = line
                    .strip_prefix(b"data:")
                    .and_then(|data| serde_json::from_slice(data).ok());
                if event.is_some() {
                    return event;
                }
                continue;
            }
            self.scanned = self.buffer.len();
            let chunk = self.response.chunk().await.ok()??;
            self.buffer.extend_from_slice(&chunk);
        }
    }
}
