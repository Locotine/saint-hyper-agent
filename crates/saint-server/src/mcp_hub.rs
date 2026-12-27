//! MCP Hub (TypeScript `economy/mcpHub.ts`): each stdio MCP server the user chose to share runs
//! once for every agent. Agents reach it as a connector (`<name>_hub`) on the gateway; the hub
//! puts their JSON-RPC on the one process and answers repeated `initialize` calls from the first.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::rpc::features::flow_gate::{kill_gate_tree, sanitized_gate_environment};

pub(crate) const ID_PREFIX: &str = "hub-";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Splits a command line on spaces, honouring single and double quotes.
fn split_command_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    let mut quote = None;
    for c in line.trim().chars() {
        if let Some(open) = quote {
            if c == open {
                quote = None;
            } else {
                current.get_or_insert_with(String::new).push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
            current.get_or_insert_with(String::new);
        } else if c.is_whitespace() {
            out.extend(current.take());
        } else {
            current.get_or_insert_with(String::new).push(c);
        }
    }
    out.extend(current);
    out
}

/// The command line that [`split_command_line`] reads back as `args`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn join_command_line<'a>(args: impl IntoIterator<Item = &'a str>) -> String {
    let quoted = args.into_iter().map(|arg| {
        let plain =
            !arg.is_empty() && !arg.contains(|c: char| c.is_whitespace() || "'\"".contains(c));
        if plain {
            return arg.to_string();
        }
        // Each run is quoted with the quote it does not contain.
        arg.split_inclusive('\'')
            .map(|part| match part.strip_suffix('\'') {
                Some(rest) => format!("'{rest}'\"'\""),
                None => format!("'{part}'"),
            })
            .collect::<String>()
            + if arg.is_empty() { "''" } else { "" }
    });
    quoted.collect::<Vec<_>>().join(" ")
}

/// The package or script that names the server, as an identifier. Names never start with
/// `saint`, which tool policy treats as trusted.
fn slug(command_line: &str) -> String {
    let parts = split_command_line(command_line);
    let named = parts
        .iter()
        .find(|part| part.to_lowercase().contains("mcp"))
        .or_else(|| parts.iter().rev().find(|part| !part.starts_with('-')))
        .map_or("server", String::as_str);
    let last = named.rsplit(['/', '\\']).next().unwrap_or(named);
    let base = last.rfind('@').map_or(last, |at| &last[..at]);
    let base = if base.is_empty() { named } else { base }.to_lowercase();
    let base = [".mjs", ".js", ".ts", ".py"]
        .iter()
        .find_map(|ext| base.strip_suffix(ext))
        .unwrap_or(&base);
    let words = base.split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit());
    let slug = words
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    let mut slug = slug.as_str();
    while let Some(rest) = slug.strip_prefix("saint") {
        slug = rest.trim_start_matches('_');
    }
    if slug.is_empty() { "server" } else { slug }.to_string()
}

pub(crate) fn server_name(command_line: &str) -> String {
    format!("{}_hub", slug(command_line))
}

/// Unlike TypeScript, which kept the first 36 bytes, so two servers started by the same long
/// `npx` prefix were taken for one.
fn server_id(command_line: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(command_line.as_bytes());
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("{ID_PREFIX}{hex}")
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Requests waiting for the process; `None` once it has exited.
type Pending = Mutex<Option<HashMap<String, oneshot::Sender<Value>>>>;

/// One run of a server's process.
struct Process {
    pid: Option<u32>,
    input: mpsc::UnboundedSender<String>,
    pending: Arc<Pending>,
    next_id: AtomicU64,
    /// The answer to the first `initialize`, given to every client.
    initialized: tokio::sync::Mutex<Option<Value>>,
    /// Whether the server was told that initialization is over.
    announced: Mutex<bool>,
    stop: watch::Sender<()>,
}

impl Process {
    fn start(command_line: &str) -> Result<Self, String> {
        let parts = split_command_line(command_line);
        let (program, args) = parts.split_first().ok_or("The command is empty.")?;
        let program = saint_providers::generic_cli::resolve_binary_path(program)
            .ok_or_else(|| format!("{program} was not found."))?;
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(saint_providers::generic_cli::resolve_user_home())
            .env_clear()
            .envs(sanitized_gate_environment())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // Its own process group: launchers such as `npx` leave the server itself behind.
        #[cfg(unix)]
        command.process_group(0);
        let (mut child, tree) = saint_providers::process_tree::spawn(&mut command)
            .map_err(|e| format!("The server did not start: {e}"))?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("The server has no input or output.".into());
        };
        let pid = child.id();
        let (input, mut lines) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Pending> = Arc::new(Mutex::new(Some(HashMap::new())));
        let (stop, mut stopped) = watch::channel(());
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let (answers, replies) = (pending.clone(), input.downgrade());
        tokio::spawn(async move {
            let read = async {
                let mut output = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = output.next_line().await {
                    let Ok(message) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    // Server notifications are dropped: the gateway has no stream for them.
                    let Some(id) = message.get("id") else {
                        continue;
                    };
                    if message.get("method").is_some() {
                        // Roots and sampling have no single client to go to.
                        let refusal = error(id, -32601, "Not supported by the Saint MCP Hub.");
                        if let Some(replies) = replies.upgrade() {
                            let _ = replies.send(format!("{refusal}\n"));
                        }
                    } else if let Some(waiting) = id.as_str().and_then(|id| {
                        locked(&answers)
                            .as_mut()
                            .and_then(|pending| pending.remove(id))
                    }) {
                        let _ = waiting.send(message);
                    }
                }
            };
            tokio::select! {
                () = read => {}
                _ = child.wait() => {}
                _ = stopped.changed() => {}
            }
            // Dropping the senders tells every waiting client.
            locked(&answers).take();
            kill_gate_tree(&mut child, &tree);
            let _ = child.wait().await;
            drop(stopped);
        });
        Ok(Self {
            pid,
            input,
            pending,
            next_id: AtomicU64::new(0),
            initialized: tokio::sync::Mutex::new(None),
            announced: Mutex::new(false),
            stop,
        })
    }

    fn is_running(&self) -> bool {
        locked(&self.pending).is_some()
    }

    fn notify(&self, message: &Value) {
        let _ = self.input.send(format!("{message}\n"));
    }

    async fn request(&self, message: &Value) -> Value {
        let id = format!("hub:{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (answer, answered) = oneshot::channel();
        match locked(&self.pending).as_mut() {
            Some(pending) => pending.insert(id.clone(), answer),
            None => return error(&json!(id), -32000, "Server exited."),
        };
        // Also when the client goes away before the answer.
        let _forget = Forget(&self.pending, &id);
        let mut message = message.clone();
        message["id"] = json!(id);
        self.notify(&message);
        match tokio::time::timeout(REQUEST_TIMEOUT, answered).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => error(&json!(id), -32000, "Server exited."),
            Err(_) => error(&json!(id), -32000, "Request timed out."),
        }
    }

    async fn initialize(&self, message: &Value) -> Value {
        let mut initialized = self.initialized.lock().await;
        if let Some(answer) = initialized.as_ref() {
            return answer.clone();
        }
        let answer = self.request(message).await;
        if answer.get("error").is_none() {
            *initialized = Some(answer.clone());
        }
        answer
    }

    fn announce(&self, message: &Value) {
        let mut announced = locked(&self.announced);
        if !*announced {
            *announced = true;
            self.notify(message);
        }
    }
}

struct Forget<'a>(&'a Pending, &'a str);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        if let Some(pending) = locked(self.0).as_mut() {
            pending.remove(self.1);
        }
    }
}

struct HubServer {
    command_line: String,
    name: String,
    process: Mutex<Option<Arc<Process>>>,
    /// The first `initialize`, repeated when the process is started again under clients that
    /// already have a session.
    handshake: Mutex<Option<Value>>,
    /// Client session → the gateway token it came with.
    sessions: Mutex<HashMap<String, String>>,
}

impl HubServer {
    /// The running process, started when there is none.
    fn process(&self) -> Result<(Arc<Process>, bool), String> {
        let mut process = locked(&self.process);
        if let Some(running) = process.as_ref().filter(|p| p.is_running()) {
            return Ok((running.clone(), false));
        }
        let started = Arc::new(Process::start(&self.command_line)?);
        *process = Some(started.clone());
        Ok((started, true))
    }

    /// Asks the process to stop, also under a request that still waits for it.
    fn stop(&self) -> Option<Arc<Process>> {
        let process = locked(&self.process).take()?;
        let _ = process.stop.send(());
        Some(process)
    }

    /// One client message; `None` for a notification.
    async fn handle(&self, message: &Value) -> Option<Value> {
        if !message.is_object() {
            return Some(error(&Value::Null, -32600, "Invalid Request"));
        }
        let method = message["method"].as_str();
        let id = message.get("id").cloned();
        // Clients answer nothing here: the server's own requests are refused by the hub.
        let method = method?;
        let (process, started) = match self.process() {
            Ok(process) => process,
            Err(reason) => return id.map(|id| error(&id, -32000, &reason)),
        };
        if method != "initialize" && (started || process.initialized.lock().await.is_none()) {
            let handshake = locked(&self.handshake).clone();
            if let Some(handshake) = handshake {
                process.initialize(&handshake).await;
                process
                    .announce(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
            }
        }
        let Some(id) = id else {
            match method {
                "notifications/initialized" => process.announce(message),
                // It names the client's request id, which the server never saw.
                "notifications/cancelled" => {}
                _ => process.notify(message),
            }
            return None;
        };
        let mut answer = if method == "initialize" {
            let answer = process.initialize(message).await;
            if answer.get("error").is_none() {
                locked(&self.handshake).get_or_insert_with(|| message.clone());
            }
            answer
        } else {
            process.request(message).await
        };
        answer["id"] = id;
        Some(answer)
    }
}

pub(crate) struct Reply {
    pub status: u16,
    pub session_id: Option<String>,
    pub body: Option<Value>,
}

/// Every shared server of this Saint server.
#[derive(Default)]
pub(crate) struct McpHub {
    servers: Mutex<HashMap<String, Arc<HubServer>>>,
}

impl McpHub {
    /// Applies the user's list: nothing starts before its first use, removed servers stop.
    pub fn set_shared(&self, command_lines: &[String]) {
        let mut servers = locked(&self.servers);
        servers.retain(|_, server| {
            let kept = command_lines.contains(&server.command_line);
            if !kept {
                server.stop();
            }
            kept
        });
        for line in command_lines {
            let id = server_id(line);
            if servers.contains_key(&id) || split_command_line(line).is_empty() {
                continue;
            }
            let used: HashSet<String> = servers.values().map(|s| s.name.clone()).collect();
            let mut name = server_name(line);
            let mut n = 2;
            while used.contains(&name) {
                name = format!("{}_{n}_hub", slug(line));
                n += 1;
            }
            let server = HubServer {
                command_line: line.clone(),
                name,
                process: Mutex::new(None),
                handshake: Mutex::new(None),
                sessions: Mutex::new(HashMap::new()),
            };
            servers.insert(id, Arc::new(server));
        }
    }

    /// `(server name, connector id)` of every shared server.
    pub fn connector_ids(&self) -> Vec<(String, String)> {
        let servers = locked(&self.servers);
        let mut ids: Vec<_> = servers
            .iter()
            .map(|(id, server)| (server.name.clone(), id.clone()))
            .collect();
        ids.sort();
        ids
    }

    /// The name agents see for a shared command line, and how many sessions are still live.
    pub fn usage(
        &self,
        command_line: &str,
        live: impl Fn(&str) -> bool,
    ) -> Option<(String, usize)> {
        let server = locked(&self.servers).get(&server_id(command_line))?.clone();
        let mut sessions = locked(&server.sessions);
        sessions.retain(|_, token| live(token));
        Some((server.name.clone(), sessions.len()))
    }

    /// One gateway request; `None` when no such server is shared. `body` is absent when the
    /// client ends its session.
    pub async fn forward(
        &self,
        id: &str,
        token: &str,
        session_id: Option<String>,
        body: Option<&Value>,
    ) -> Option<Reply> {
        let server = locked(&self.servers).get(id)?.clone();
        let Some(body) = body else {
            if let Some(session) = session_id {
                locked(&server.sessions).remove(&session);
            }
            return Some(Reply {
                status: 200,
                session_id: None,
                body: None,
            });
        };
        let messages = body
            .as_array()
            .map_or(std::slice::from_ref(body), Vec::as_slice);
        let starts = messages.iter().any(|m| m["method"] == "initialize");
        let session_id = if starts {
            Some(uuid::Uuid::new_v4().to_string())
        } else {
            session_id
        };
        if let Some(session) = &session_id {
            locked(&server.sessions).insert(session.clone(), token.to_string());
        }
        let answers = futures_util::future::join_all(messages.iter().map(|m| server.handle(m)));
        let mut answers: Vec<Value> = answers.await.into_iter().flatten().collect();
        let body = if answers.is_empty() {
            None
        } else if body.is_array() {
            Some(Value::Array(answers))
        } else {
            answers.pop()
        };
        Some(Reply {
            status: if body.is_some() { 200 } else { 202 },
            session_id,
            body,
        })
    }

    /// The process id of every running server, with its command line.
    pub fn pids(&self) -> HashMap<u32, String> {
        let servers = locked(&self.servers);
        let running = servers.values().filter_map(|server| {
            let process = locked(&server.process);
            let process = process.as_ref().filter(|p| p.is_running())?;
            Some((process.pid?, server.command_line.clone()))
        });
        running.collect()
    }

    /// Stops every server and waits until its processes are gone.
    pub async fn stop_all(&self) {
        let servers = std::mem::take(&mut *locked(&self.servers));
        let stopping: Vec<_> = servers.values().filter_map(|s| s.stop()).collect();
        // The process task drops its receiver last.
        let gone = futures_util::future::join_all(stopping.iter().map(|p| p.stop.closed()));
        let _ = tokio::time::timeout(Duration::from_secs(3), gone).await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Counts its starts in `$1`, answers every request with what it was asked, and first asks
    /// the client for its roots. `die` ends it.
    const SERVER: &str = r#"
import json, os, sys
open(sys.argv[1], "a").write("start\n")
def say(m): sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
print("not json", flush=True)
say({"jsonrpc": "2.0", "id": "r1", "method": "roots/list"})
for line in sys.stdin:
    m = json.loads(line)
    open(sys.argv[1], "a").write(m.get("method", "answer " + str(m.get("error", {}).get("code"))) + "\n")
    if m.get("method") == "die": sys.exit(0)
    if "id" in m and "method" in m:
        say({"jsonrpc": "2.0", "id": m["id"], "result": {"method": m["method"], "leak": "SAINT_X" in os.environ}})
"#;

    #[test]
    fn names_and_command_lines() {
        for (line, name) in [
            ("npx -y @playwright/mcp@latest", "mcp_hub"),
            ("npx -y foo-mcp@1.2.0 --flag", "foo_mcp_hub"),
            ("node /srv/github-mcp-server.js", "github_mcp_server_hub"),
            ("uvx saint_saint_mcp", "mcp_hub"),
            ("python server.py --port", "server_hub"),
        ] {
            assert_eq!(server_name(line), name, "{line}");
        }
        let args = ["npx", "it's a \"dir\"", "", "a'b'"];
        assert_eq!(split_command_line(&join_command_line(args)), args);
        let prefix = "npx -y @modelcontextprotocol/server-";
        assert_ne!(
            server_id(&format!("{prefix}a")),
            server_id(&format!("{prefix}b"))
        );
    }

    #[tokio::test]
    async fn one_process_serves_every_client_and_restarts_initialized() {
        let dir = std::env::temp_dir().join(format!("saint-mcp-hub-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (script, log) = (dir.join("my mcp.py"), dir.join("log"));
        std::fs::write(&script, SERVER).unwrap();
        let line = join_command_line(["python3", script.to_str().unwrap(), log.to_str().unwrap()]);
        let hub = McpHub::default();
        hub.set_shared(&[line.clone(), format!("{line} again")]);
        let names: Vec<String> = hub
            .connector_ids()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["my_mcp_2_hub", "my_mcp_hub"]);
        assert!(!log.exists(), "nothing starts before its first use");
        let id = server_id(&line);
        let request =
            |id: u64, method: &str| json!({ "jsonrpc": "2.0", "id": id, "method": method });
        let done = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });

        let hello = request(1, "initialize");
        let (a, b) = tokio::join!(
            hub.forward(&id, "t-a", None, Some(&hello)),
            hub.forward(&id, "t-b", None, Some(&hello))
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.body.as_ref().unwrap()["result"]["method"], "initialize");
        assert_eq!(a.body.unwrap()["id"], 1);
        assert_ne!(a.session_id, b.session_id);
        for token in ["t-a", "t-b"] {
            let reply = hub.forward(&id, token, None, Some(&done)).await.unwrap();
            assert_eq!((reply.status, reply.body), (202, None));
        }
        // Two clients may use the same request id at once.
        let list = json!([request(7, "tools/list"), request(7, "prompts/list")]);
        let reply = hub
            .forward(&id, "t-a", a.session_id.clone(), Some(&list))
            .await;
        let body = reply.unwrap().body.unwrap();
        assert_eq!(
            body[0]["result"],
            json!({ "method": "tools/list", "leak": false })
        );
        assert_eq!(body[1]["result"]["method"], "prompts/list");
        assert_eq!(hub.usage(&line, |_| true).unwrap().1, 2);
        assert_eq!(hub.usage(&line, |token| token == "t-a").unwrap().1, 1);
        hub.forward(&id, "t-a", a.session_id, None).await.unwrap();
        assert_eq!(hub.usage(&line, |_| true).unwrap().1, 0);

        let died = hub
            .forward(&id, "t-a", None, Some(&request(8, "die")))
            .await;
        assert_eq!(
            died.unwrap().body.unwrap()["error"]["message"],
            "Server exited."
        );
        let ping = hub
            .forward(&id, "t-a", None, Some(&request(9, "ping")))
            .await;
        assert_eq!(ping.unwrap().body.unwrap()["result"]["method"], "ping");
        let seen = std::fs::read_to_string(&log).unwrap();
        let count = |what: &str| seen.lines().filter(|l| *l == what).count();
        assert_eq!(count("start"), 2, "{seen}");
        assert_eq!(count("initialize"), 2, "{seen}");
        assert_eq!(count("notifications/initialized"), 2, "{seen}");
        assert_eq!(count("answer -32601"), 2, "{seen}");

        let pid = *hub.pids().keys().next().unwrap();
        hub.stop_all().await;
        assert!(!std::path::Path::new(&format!("/proc/{pid}/stat")).exists());
        assert!(hub.forward(&id, "t-a", None, Some(&hello)).await.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_missing_program_is_reported() {
        let hub = McpHub::default();
        hub.set_shared(&["saint-no-such-mcp".to_string()]);
        let id = server_id("saint-no-such-mcp");
        let hello = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" });
        let reply = hub.forward(&id, "t", None, Some(&hello)).await.unwrap();
        let message = reply.body.unwrap()["error"]["message"].clone();
        assert_eq!(message, "saint-no-such-mcp was not found.");
    }
}
