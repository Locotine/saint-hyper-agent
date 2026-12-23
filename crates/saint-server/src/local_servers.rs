//! Development servers listening on this machine (TypeScript `localServerMonitor.ts`): finds them
//! with `lsof`, `ss` or `netstat`, names the tool behind each one, and stops one only after
//! checking again that the process still holds that port.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};

const MAX_ARGS_CHARS: usize = 1_000;
const LINEAGE_MAX_DEPTH: usize = 4;
const STOP_SETTLE: Duration = Duration::from_millis(450);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const TITLE_MAX_CHARS: usize = 200;
const TITLE_TIMEOUT: Duration = Duration::from_millis(650);
const TITLE_MAX_BYTES: usize = 128 * 1024;
const TITLE_FOUND_TTL: Duration = Duration::from_secs(30);
const TITLE_MISSING_TTL: Duration = Duration::from_secs(10);
const TITLE_CONCURRENCY: usize = 4;
const TITLE_MAX_URLS: usize = 3;
const TITLE_REDIRECTS: usize = 3;
const TITLE_CACHE_MAX: usize = 250;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listener {
    pub pid: u32,
    pub command: String,
    pub host: String,
    pub port: u16,
    pub family: &'static str,
}

#[derive(Debug, Clone, Default)]
struct ProcessInfo {
    ppid: u32,
    /// The executable's name where the listener table does not give one (Windows).
    name: Option<String>,
    /// As the process table prints it; only used to recognise the tool, never returned.
    raw: String,
}

type Processes = HashMap<u32, ProcessInfo>;

/// One row for the client, with the raw command line that decided its name.
#[derive(Debug, Clone)]
pub(crate) struct LocalServer {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub ports: Vec<u16>,
    pub cwd: Option<String>,
    pub is_stoppable: bool,
    command: String,
    display_name: String,
    args: String,
    addresses: Vec<Listener>,
    page_title: Option<String>,
    detection_args: String,
}

impl LocalServer {
    pub fn to_json(&self) -> Value {
        let ports: Vec<String> = self.ports.iter().map(u16::to_string).collect();
        let mut row = json!({
            "id": format!("{}:{}", self.pid, ports.join(",")),
            "pid": self.pid,
            "command": self.command,
            "displayName": self.display_name,
            "args": self.args,
            "ports": self.ports,
            "addresses": self.addresses.iter().map(|address| json!({
                "host": address.host,
                "port": address.port,
                "family": address.family,
                "url": address_url(address),
            })).collect::<Vec<_>>(),
            "isStoppable": self.is_stoppable,
        });
        if let Some(ppid) = self.ppid {
            row["ppid"] = json!(ppid);
        }
        if let Some(title) = &self.page_title {
            row["pageTitle"] = json!(title);
        }
        if let Some(cwd) = &self.cwd {
            row["cwd"] = json!(cwd);
        }
        if !self.is_stoppable {
            row["stopDisabledReason"] = json!("Saint cannot signal this process.");
        }
        row
    }
}

fn parse_endpoint(name: &str) -> Option<(String, u16, &'static str)> {
    let cleaned = name.trim();
    let cleaned = cleaned.strip_suffix("(LISTEN)").unwrap_or(cleaned).trim();
    let (host, port) = cleaned.rsplit_once(':')?;
    let port = port.trim().parse::<u16>().ok().filter(|port| *port > 0)?;
    let host = host.trim();
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return Some((inner.to_string(), port, "tcp6"));
    }
    let host = if host.is_empty() { "*" } else { host };
    let family = if host.contains(':') {
        "tcp6"
    } else if host == "*" {
        "tcp"
    } else {
        "tcp4"
    };
    Some((host.to_string(), port, family))
}

/// `lsof -F pcPn` records, one row per listening address.
#[cfg_attr(windows, allow(dead_code))]
fn parse_lsof_listeners(output: &str) -> Vec<Listener> {
    let mut listeners = Vec::new();
    let mut pid = None;
    let mut command = String::new();
    for line in output.lines().map(str::trim) {
        let Some(value) = line.get(1..).filter(|value| !value.is_empty()) else {
            continue;
        };
        match &line[..1] {
            "p" => {
                pid = value.parse::<u32>().ok().filter(|pid| *pid > 0);
                command.clear();
            }
            "c" => command = value.trim().to_string(),
            "n" => {
                let (Some(pid), Some((host, port, family))) = (pid, parse_endpoint(value)) else {
                    continue;
                };
                listeners.push(Listener {
                    pid,
                    command: if command.is_empty() {
                        "unknown".into()
                    } else {
                        command.clone()
                    },
                    host,
                    port,
                    family,
                });
            }
            _ => {}
        }
    }
    listeners
}

/// `ss -H -l -t -n -p` lines, for Linux hosts without `lsof`.
#[cfg_attr(windows, allow(dead_code))]
fn parse_ss_listeners(output: &str) -> Vec<Listener> {
    static USERS: OnceLock<Regex> = OnceLock::new();
    static SCOPE: OnceLock<Regex> = OnceLock::new();
    let users = USERS.get_or_init(|| Regex::new(r#"\("([^"]*)",pid=(\d+)(?:,fd=\d+)?\)"#).unwrap());
    let scope = SCOPE.get_or_init(|| Regex::new(r"%[^:\]]+").unwrap());
    let mut listeners = Vec::new();
    for line in output.lines().map(str::trim) {
        let columns: Vec<&str> = line.split_whitespace().collect();
        if columns.len() < 5 || !columns[0].eq_ignore_ascii_case("LISTEN") {
            continue;
        }
        let Some(start) = line.find("users:(") else {
            continue;
        };
        let Some((host, port, family)) = parse_endpoint(&scope.replace_all(columns[3], "")) else {
            continue;
        };
        let mut seen = HashSet::new();
        for found in users.captures_iter(&line[start..]) {
            let Some(pid) = found[2].parse::<u32>().ok().filter(|pid| *pid > 0) else {
                continue;
            };
            if !seen.insert(pid) {
                continue;
            }
            let command = found[1].trim();
            listeners.push(Listener {
                pid,
                command: if command.is_empty() {
                    "unknown".into()
                } else {
                    command.into()
                },
                host: host.clone(),
                port,
                family,
            });
        }
    }
    listeners
}

/// `netstat -ano` rows. A listening socket is the one whose foreign address is the unspecified
/// address with port 0, so the state word, which Windows translates, is not read.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn parse_netstat_listeners(output: &str) -> Vec<Listener> {
    output
        .lines()
        .filter_map(|line| {
            let columns: Vec<&str> = line.split_whitespace().collect();
            if columns.len() < 5
                || columns[0] != "TCP"
                || !matches!(columns[2], "0.0.0.0:0" | "[::]:0")
            {
                return None;
            }
            let pid = columns[4].parse::<u32>().ok().filter(|pid| *pid > 0)?;
            let (host, port, family) = parse_endpoint(columns[1])?;
            Some(Listener {
                pid,
                command: String::new(),
                host,
                port,
                family,
            })
        })
        .collect()
}

/// `lsof -d cwd -Fn` records: each process's working folder.
#[cfg_attr(windows, allow(dead_code))]
fn parse_lsof_cwd(output: &str) -> HashMap<u32, String> {
    let mut folders = HashMap::new();
    let mut pid = None;
    for line in output.lines().map(str::trim) {
        let Some(value) = line.get(1..).map(str::trim).filter(|v| !v.is_empty()) else {
            continue;
        };
        match (&line[..1], pid) {
            ("p", _) => pid = value.parse::<u32>().ok().filter(|pid| *pid > 0),
            ("n", Some(pid)) => {
                folders.entry(pid).or_insert_with(|| value.to_string());
            }
            _ => {}
        }
    }
    folders
}

/// `ps -o pid=,ppid=,command=` rows.
#[cfg_attr(windows, allow(dead_code))]
fn parse_processes(output: &str) -> Processes {
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let (pid, rest) = line.split_once(char::is_whitespace)?;
            let (ppid, raw) = rest.trim_start().split_once(char::is_whitespace)?;
            Some((
                pid.parse().ok()?,
                ProcessInfo {
                    ppid: ppid.parse().ok()?,
                    name: None,
                    raw: raw.trim().to_string(),
                },
            ))
        })
        .collect()
}

/// `Get-CimInstance Win32_Process | ConvertTo-Json` output.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn parse_windows_processes(output: &str) -> Processes {
    let rows = match serde_json::from_str::<Value>(output.trim()) {
        Ok(Value::Array(rows)) => rows,
        Ok(row @ Value::Object(_)) => vec![row],
        _ => return Processes::new(),
    };
    rows.iter()
        .filter_map(|row| {
            let text = |key: &str| {
                row[key]
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            };
            let pid = u32::try_from(row["ProcessId"].as_u64()?).ok()?;
            let name = text("Name");
            Some((
                pid,
                ProcessInfo {
                    ppid: row["ParentProcessId"].as_u64().unwrap_or(0) as u32,
                    raw: text("CommandLine").or_else(|| name.clone())?,
                    name,
                },
            ))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Which listeners are development servers
// ---------------------------------------------------------------------------

struct Patterns {
    token: Regex,
    token_extension: Regex,
    chromium_child: Regex,
    app_helper: Regex,
    dev_script: Regex,
    dev_args: Regex,
    package_script: Regex,
    next_dev: Regex,
    kinds: Vec<(Regex, &'static str)>,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let regex = |source: &str| Regex::new(source).unwrap();
        Patterns {
            token: regex(r#""([^"]*)"|'([^']*)'|(\S+)"#),
            token_extension: regex(r"(?i)\.(?:[cm]?js|exe|cmd|bat|com)$"),
            // Chromium's own marker of a child process, whichever app started it.
            chromium_child: regex(
                r"(?i)--type=(?:renderer|gpu-process|gpu|utility|zygote|plugin|ppapi|broker|crashpad-handler)\b",
            ),
            app_helper: regex(r"(?i)\bhelper\s*\((?:renderer|gpu|plugin|alerts)\)"),
            dev_script: regex(
                r"(?i)^(?:dev|dev[:_-].+|.+[:_-]dev|electron:dev|dev:electron|dev:desktop|desktop:dev|start:desktop)$",
            ),
            dev_args: regex(
                r"(?i)\b(astro|expo|flask|next\s+dev|nodemon|nuxt|parcel|react-scripts\s+start|remix|rsbuild|rspack|svelte-kit|turbo|vite|webpack-dev-server)\b|(?:manage\.py\s+runserver)|(?:php\s+(?:artisan\s+serve|-S\s+))|(?:rails\s+(?:s|server))|(?:uvicorn\b)|(?:webpack\s+serve)|(?:go\s+run\b)|(?:cargo\s+run\b)|(?:dotnet\s+(?:watch|run)\b)|(?:deno\s+(?:task\s+)?(?:dev|serve|run)\b)|(?:python3?\s+-m\s+http\.server\b)|(?:dev-runner\.[cm]?ts\s+dev[:_-][A-Za-z0-9:_-]+)",
            ),
            package_script: regex(
                r"(?i)\b(?:bun|npm|pnpm|yarn)(?:\.(?:exe|cmd|bat))?\s+(?:run\s+)?([A-Za-z0-9:_-]+)\b",
            ),
            next_dev: regex(r"(?i)\bnext\s+dev\b"),
            kinds: [
                (r"(?i)(^|[\s/\\])vite(?:\.js|\.mjs|\.cjs)?(?:\s|$)", "Vite"),
                (r"(?i)\bnext\s+dev\b", "Next.js"),
                (r"(?i)\bnuxt\b", "Nuxt"),
                (r"(?i)\bastro\b", "Astro"),
                (r"(?i)\bwebpack(?:-dev-server|\s+serve)\b", "Webpack"),
                (r"(?i)\bparcel\b", "Parcel"),
                (r"(?i)\buvicorn\b", "Uvicorn"),
                (r"(?i)\bflask\b", "Flask"),
                (r"(?i)(?:manage\.py\s+runserver)|\bdjango\b", "Django"),
                (r"(?i)(?:php\s+artisan\s+serve)|\blaravel\b", "Laravel"),
                (r"(?i)\brails\s+(?:s|server)\b", "Rails"),
                (r"(?i)\bgo\s+run\b", "Go"),
                (r"(?i)\bcargo\s+run\b", "Cargo"),
                (r"(?i)\bdotnet\s+(?:watch|run)\b", "Dotnet"),
                (r"(?i)\bdeno\s+(?:task\s+)?(?:dev|serve|run)\b", "Deno"),
                (r"(?i)\bpython3?\s+-m\s+http\.server\b", "Python"),
                (r"(?i)\bphp\s+-S\s+", "PHP"),
                (r"(?i)\breact-scripts\s+start\b", "React"),
            ]
            .into_iter()
            .map(|(source, label)| (regex(source), label))
            .collect(),
        }
    })
}

fn tokens(command_line: &str) -> Vec<String> {
    patterns()
        .token
        .captures_iter(command_line)
        .filter_map(|found| {
            (1..=3)
                .find_map(|group| found.get(group))
                .map(|value| value.as_str().to_string())
        })
        .filter(|token| !token.is_empty())
        .collect()
}

fn token_name(token: &str) -> String {
    let path = token.replace('\\', "/");
    let base = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    patterns()
        .token_extension
        .replace(base, "")
        .to_ascii_lowercase()
}

fn command_name(command: &str, args: &str) -> String {
    match tokens(args).first() {
        Some(first) => token_name(first),
        None => token_name(command),
    }
}

fn mentions_path(token: &str, part: &str) -> bool {
    token.replace('\\', "/").to_ascii_lowercase().contains(part)
}

fn is_expo(command: &str, args: &str) -> bool {
    tokens(&format!("{command} {args}")).iter().any(|token| {
        token_name(token) == "expo" || mentions_path(token, "/node_modules/@expo/cli/")
    })
}

fn is_metro(command: &str, args: &str) -> bool {
    let tokens = tokens(&format!("{command} {args}"));
    let names: Vec<String> = tokens.iter().map(|token| token_name(token)).collect();
    names.iter().any(|name| name == "metro")
        || tokens
            .iter()
            .any(|token| mentions_path(token, "/node_modules/metro/"))
        || names
            .iter()
            .position(|name| name == "react-native")
            .is_some_and(|index| names[index + 1..].iter().any(|name| name == "start"))
}

fn is_ignored(command: &str, args: &str, ports: &[u16]) -> bool {
    const COMMANDS: [&str; 11] = [
        "memcached",
        "mongod",
        "mysql",
        "mysqld",
        "postgres",
        "postgresql",
        "redis-server",
        "electron",
        "electron helper",
        "electron helper (renderer)",
        "saint",
    ];
    const APPS: [&str; 11] = [
        "airplayxpchelper",
        "controlcenter",
        "cursor helper",
        "figma",
        "google chrome",
        "linear helper",
        "logioptionsplus",
        "rapportd",
        "raycast",
        "safari",
        "spotify",
    ];
    let text = format!("{command} {args}").to_lowercase();
    ports.iter().all(|port| *port < 1024)
        || COMMANDS.contains(&command_name(command, args).as_str())
        || patterns().chromium_child.is_match(args)
        || patterns().app_helper.is_match(command)
        || APPS.iter().any(|app| text.contains(app))
}

/// The tool behind a listener, or `None` when it does not look like a development server.
fn dev_server_kind(command: &str, args: &str) -> Option<&'static str> {
    let p = patterns();
    let name = command_name(command, args);
    if is_expo(command, args) {
        return Some("Expo");
    }
    if is_metro(command, args) {
        return Some("Metro");
    }
    let direct = match name.as_str() {
        "air" => Some("Air"),
        "artisan" => Some("Laravel"),
        "astro" => Some("Astro"),
        "bunx" => Some("Bun"),
        "expo" => Some("Expo"),
        "flask" => Some("Flask"),
        "next" => return p.next_dev.is_match(args).then_some("Next.js"),
        "nuxt" => Some("Nuxt"),
        "parcel" => Some("Parcel"),
        "rails" => Some("Rails"),
        "serve" => Some("Serve"),
        "vite" => Some("Vite"),
        "webpack-dev-server" => Some("Webpack"),
        _ => None,
    };
    if direct.is_some() {
        return direct;
    }
    let text = format!("{command} {args}").to_lowercase();
    if let Some((_, label)) = p.kinds.iter().find(|(pattern, _)| pattern.is_match(&text)) {
        return Some(label);
    }
    let script = p.package_script.captures(args);
    if script.is_some_and(|found| p.dev_script.is_match(&found[1])) || p.dev_args.is_match(&text) {
        return Some("Dev Server");
    }
    None
}

fn address_url(address: &Listener) -> String {
    let port = address.port;
    match address.host.as_str() {
        "*" | "0.0.0.0" | "::" => format!("http://localhost:{port}"),
        host if host.contains(':') => format!("http://[{host}]:{port}"),
        host => format!("http://{host}:{port}"),
    }
}

/// `pid` and its ancestors, nearest first.
fn lineage(pid: u32, processes: &Processes, depth: usize) -> Vec<u32> {
    let mut chain = vec![pid];
    while chain.len() < depth {
        let Some(parent) = processes.get(chain.last().unwrap()).map(|info| info.ppid) else {
            break;
        };
        if parent <= 1 || chain.contains(&parent) {
            break;
        }
        chain.push(parent);
    }
    chain
}

fn build_servers(
    listeners: &[Listener],
    processes: &Processes,
    folders: &HashMap<u32, String>,
    is_stoppable: impl Fn(u32) -> bool,
) -> Vec<LocalServer> {
    let mut order: Vec<u32> = Vec::new();
    for listener in listeners {
        if !order.contains(&listener.pid) {
            order.push(listener.pid);
        }
    }
    let mut servers: Vec<LocalServer> = order
        .into_iter()
        .filter(|pid| *pid != std::process::id())
        .filter_map(|pid| {
            let mut addresses: Vec<Listener> = Vec::new();
            for listener in listeners.iter().filter(|listener| listener.pid == pid) {
                let known = addresses.iter().any(|a| {
                    a.family == listener.family
                        && a.host == listener.host
                        && a.port == listener.port
                });
                if !known {
                    addresses.push(listener.clone());
                }
            }
            addresses.sort_by(|a, b| a.port.cmp(&b.port).then_with(|| a.host.cmp(&b.host)));
            let mut ports: Vec<u16> = addresses.iter().map(|address| address.port).collect();
            ports.dedup();
            let info = processes.get(&pid);
            let command = listeners
                .iter()
                .find(|listener| listener.pid == pid)
                .map(|listener| listener.command.clone())
                .filter(|command| !command.is_empty())
                .or_else(|| info.and_then(|info| info.name.clone()))
                .unwrap_or_else(|| "unknown".into());
            let args = match info {
                Some(info) => crate::thread_diagnostics::redact_process_args(&info.raw)
                    .chars()
                    .take(MAX_ARGS_CHARS)
                    .collect(),
                None => command.clone(),
            };
            let chain = lineage(pid, processes, LINEAGE_MAX_DEPTH);
            // Some tools let a generic child own the port while the parent has the useful command.
            let raw: Vec<&str> = chain
                .iter()
                .filter_map(|pid| processes.get(pid))
                .map(|info| info.raw.as_str())
                .collect();
            let detection_args = if raw.is_empty() {
                args.clone()
            } else {
                raw.join(" ")
            };
            if is_ignored(&command, &detection_args, &ports) {
                return None;
            }
            let display_name = dev_server_kind(&command, &detection_args)?.to_string();
            Some(LocalServer {
                pid,
                ppid: info.map(|info| info.ppid).filter(|ppid| *ppid > 0),
                ports,
                cwd: chain.iter().find_map(|pid| folders.get(pid).cloned()),
                is_stoppable: is_stoppable(pid),
                command,
                display_name,
                args,
                addresses,
                page_title: None,
                detection_args,
            })
        })
        .collect();
    servers.sort_by_key(|server| (server.ports.first().copied(), server.pid));
    servers
}

// ---------------------------------------------------------------------------
// Page titles
// ---------------------------------------------------------------------------

fn decode_entities(text: &str) -> String {
    static ENTITY: OnceLock<Regex> = OnceLock::new();
    let entity = ENTITY
        .get_or_init(|| Regex::new(r"(?i)&(#x[0-9a-f]+|#\d+|amp|apos|gt|lt|nbsp|quot);").unwrap());
    entity
        .replace_all(text, |found: &regex::Captures| {
            let name = found[1].to_ascii_lowercase();
            let code = match name.as_str() {
                "amp" => return "&".to_string(),
                "apos" => return "'".to_string(),
                "gt" => return ">".to_string(),
                "lt" => return "<".to_string(),
                "nbsp" => return " ".to_string(),
                "quot" => return "\"".to_string(),
                hex if hex.starts_with("#x") => u32::from_str_radix(&hex[2..], 16).ok(),
                decimal => decimal[1..].parse().ok(),
            };
            code.and_then(char::from_u32)
                .map_or_else(|| found[0].to_string(), String::from)
        })
        .into_owned()
}

fn normalize_title(text: &str) -> Option<String> {
    static TAG: OnceLock<Regex> = OnceLock::new();
    let tag = TAG.get_or_init(|| Regex::new(r"<[^>]*>").unwrap());
    let decoded = decode_entities(&tag.replace_all(text, " "));
    let title = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        return None;
    }
    if title.chars().count() <= TITLE_MAX_CHARS {
        return Some(title);
    }
    let kept: String = title.chars().take(TITLE_MAX_CHARS - 3).collect();
    Some(format!("{}...", kept.trim_end()))
}

fn page_title(html: &str) -> Option<String> {
    static PATTERNS: OnceLock<[Regex; 4]> = OnceLock::new();
    let [meta, name, content, title] = PATTERNS.get_or_init(|| {
        [
            Regex::new(r"(?i)<meta\b[^>]*>").unwrap(),
            Regex::new(r#"(?i)\b(?:name|property)=["']?([^"'\s>]+)["']?"#).unwrap(),
            Regex::new(r#"(?i)\bcontent=(?:"([^"]*)"|'([^']*)'|([^"'\s>]+))"#).unwrap(),
            Regex::new(r"(?is)<title\b[^>]*>(.*?)</title>").unwrap(),
        ]
    });
    let from_meta = meta.find_iter(html).find_map(|tag| {
        let key = name.captures(tag.as_str())?[1].to_ascii_lowercase();
        if !matches!(
            key.as_str(),
            "application-name" | "og:title" | "twitter:title"
        ) {
            return None;
        }
        let found = content.captures(tag.as_str())?;
        let value = (1..=3).find_map(|group| found.get(group))?;
        normalize_title(value.as_str())
    });
    from_meta.or_else(|| normalize_title(&title.captures(html)?[1]))
}

/// Title probes stay on local and private hosts, also when a server redirects.
fn is_probe_url(url: &reqwest::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    let v4_is_local = |ip: std::net::Ipv4Addr| {
        ip.octets()[0] == 0 || ip.is_private() || ip.is_loopback() || ip.is_link_local()
    };
    match host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => v4_is_local(ip),
        Ok(std::net::IpAddr::V6(ip)) => match ip.to_ipv4_mapped() {
            Some(mapped) => v4_is_local(mapped),
            None => {
                ip.is_loopback()
                    || ip.is_unspecified()
                    || (ip.segments()[0] & 0xfe00) == 0xfc00
                    || (ip.segments()[0] & 0xffc0) == 0xfe80
            }
        },
        Err(_) => false,
    }
}

async fn fetch_title(client: &reqwest::Client, start: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(start).ok()?;
    for _ in 0..=TITLE_REDIRECTS {
        if !is_probe_url(&url) {
            return None;
        }
        let mut response = client
            .get(url.clone())
            .header("Accept", "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1")
            .header("User-Agent", "SaintLocalServerMonitor/1.0")
            .timeout(TITLE_TIMEOUT)
            .send()
            .await
            .ok()?;
        if response.status().is_redirection() {
            let next = response.headers().get("location")?.to_str().ok()?;
            url = url.join(next).ok()?;
            continue;
        }
        if !response.status().is_success() {
            return None;
        }
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !kind.is_empty()
            && !kind.contains("text/html")
            && !kind.contains("application/xhtml+xml")
        {
            return None;
        }
        let mut body = Vec::new();
        while body.len() < TITLE_MAX_BYTES {
            match response.chunk().await.ok()? {
                Some(chunk) => body.extend_from_slice(&chunk),
                None => break,
            }
        }
        body.truncate(TITLE_MAX_BYTES);
        return page_title(&String::from_utf8_lossy(&body));
    }
    None
}

async fn cached_title(client: &reqwest::Client, url: &str) -> Option<String> {
    type Cache = HashMap<String, (Option<String>, Instant)>;
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    if let Some((title, expires)) = cache.lock().unwrap().get(url) {
        if *expires > Instant::now() {
            return title.clone();
        }
    }
    let title = fetch_title(client, url).await;
    let ttl = if title.is_some() {
        TITLE_FOUND_TTL
    } else {
        TITLE_MISSING_TTL
    };
    let mut cache = cache.lock().unwrap();
    if cache.len() >= TITLE_CACHE_MAX {
        let now = Instant::now();
        cache.retain(|_, (_, expires)| *expires > now);
        if cache.len() >= TITLE_CACHE_MAX {
            cache.clear();
        }
    }
    cache.insert(url.to_string(), (title.clone(), Instant::now() + ttl));
    title
}

/// Asking Expo or Metro for a page makes them build a bundle, so only Expo's web mode is asked.
fn allows_title_probe(server: &LocalServer) -> bool {
    if server.display_name == "Expo" || is_expo(&server.command, &server.detection_args) {
        return tokens(&server.detection_args).iter().any(|t| t == "--web");
    }
    server.display_name != "Metro" && !is_metro(&server.command, &server.detection_args)
}

async fn add_page_titles(servers: Vec<LocalServer>) -> Vec<LocalServer> {
    use futures_util::StreamExt;
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
    else {
        return servers;
    };
    futures_util::stream::iter(servers)
        .map(|mut server| {
            let client = client.clone();
            async move {
                if allows_title_probe(&server) {
                    let mut urls: Vec<String> = Vec::new();
                    for url in server.addresses.iter().map(address_url) {
                        if !urls.contains(&url) && urls.len() < TITLE_MAX_URLS {
                            urls.push(url);
                        }
                    }
                    for url in urls {
                        server.page_title = cached_title(&client, &url).await;
                        if server.page_title.is_some() {
                            break;
                        }
                    }
                }
                server
            }
        })
        .buffered(TITLE_CONCURRENCY)
        .collect()
        .await
}

// ---------------------------------------------------------------------------
// Reading the system
// ---------------------------------------------------------------------------

async fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut command = crate::rpc::projects_and_git::no_window_cmd(program);
    command.args(args).kill_on_drop(true);
    let output = tokio::time::timeout(COMMAND_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    // `lsof` exits 1 when some of the processes asked for are gone, and still prints the others.
    (output.status.success() || !output.stdout.is_empty())
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(not(windows))]
async fn run_lsof(args: &[&str]) -> String {
    if let Some(output) = run("lsof", args).await {
        return output;
    }
    // Non-interactive shells on macOS may leave `/usr/sbin` out of PATH.
    if cfg!(target_os = "macos") {
        return run("/usr/sbin/lsof", args).await.unwrap_or_default();
    }
    String::new()
}

#[cfg(windows)]
fn windows_binary(relative: &str) -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    format!("{root}\\{relative}")
}

#[cfg(windows)]
async fn read_listeners() -> Vec<Listener> {
    let netstat = windows_binary("System32\\netstat.exe");
    let (v4, v6) = tokio::join!(
        run(&netstat, &["-ano", "-p", "TCP"]),
        run(&netstat, &["-ano", "-p", "TCPv6"]),
    );
    let mut listeners = parse_netstat_listeners(&v4.unwrap_or_default());
    listeners.extend(parse_netstat_listeners(&v6.unwrap_or_default()));
    listeners
}

#[cfg(not(windows))]
async fn read_listeners() -> Vec<Listener> {
    let output = run_lsof(&["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcPn"]).await;
    let listeners = parse_lsof_listeners(&output);
    if !listeners.is_empty() || !cfg!(target_os = "linux") {
        return listeners;
    }
    // Small Linux servers and containers often ship `ss` without `lsof`.
    let output = run("ss", &["-H", "-l", "-t", "-n", "-p"]).await;
    parse_ss_listeners(&output.unwrap_or_default())
}

#[cfg(windows)]
async fn read_processes() -> Processes {
    let powershell = windows_binary("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let script = "$ErrorActionPreference='SilentlyContinue';\
        $p=Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,CommandLine;\
        if($null -ne $p){[Console]::Out.Write(($p | ConvertTo-Json -Compress))}";
    let args = ["-NoProfile", "-NonInteractive", "-Command", script];
    let output = run(&powershell, &args).await;
    parse_windows_processes(&output.unwrap_or_default())
}

#[cfg(not(windows))]
async fn read_processes() -> Processes {
    let output = run("ps", &["-axww", "-o", "pid=,ppid=,command="]).await;
    parse_processes(&output.unwrap_or_default())
}

/// A process below this server: its parent and its command line, quoted where an argument has
/// spaces and the system keeps the arguments apart.
pub(crate) struct Descendant {
    pub pid: u32,
    pub ppid: u32,
    pub command_line: String,
}

/// Every process this server started, directly or not.
pub(crate) async fn descendants() -> Vec<Descendant> {
    let mut processes = read_processes().await;
    let mut out = Vec::new();
    let mut parents = vec![std::process::id()];
    while let Some(parent) = parents.pop() {
        let children: Vec<u32> = processes
            .iter()
            .filter_map(|(pid, info)| (info.ppid == parent && *pid != parent).then_some(*pid))
            .collect();
        for pid in children {
            // Removed, so a reused id cannot close a loop.
            let Some(info) = processes.remove(&pid) else {
                continue;
            };
            parents.push(pid);
            // The `ps` that made this table is gone by now.
            if info.raw.starts_with("ps -axww") {
                continue;
            }
            out.push(Descendant {
                pid,
                ppid: parent,
                command_line: exact_command_line(pid).unwrap_or(info.raw),
            });
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn exact_command_line(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    let raw = raw.trim_end_matches('\0');
    // A process that renamed itself, as npm does, has one string with plain spaces.
    if !raw.contains('\0') {
        return (!raw.trim().is_empty()).then(|| raw.trim().to_string());
    }
    Some(crate::mcp_hub::join_command_line(raw.split('\0')))
}

#[cfg(not(target_os = "linux"))]
fn exact_command_line(_pid: u32) -> Option<String> {
    None
}

/// Resident memory of each process, in MB.
#[cfg(not(windows))]
pub(crate) async fn memory_mb(pids: &[u32]) -> HashMap<u32, u64> {
    if pids.is_empty() {
        return HashMap::new();
    }
    let list = pids.iter().map(u32::to_string).collect::<Vec<_>>();
    let output = run("ps", &["-o", "pid=,rss=", "-p", &list.join(",")]).await;
    let output = output.unwrap_or_default();
    let rows = output.lines().filter_map(|line| {
        let (pid, rss) = line.trim().split_once(char::is_whitespace)?;
        Some((pid.parse().ok()?, rss.trim().parse::<u64>().ok()? / 1024))
    });
    rows.collect()
}

#[cfg(windows)]
pub(crate) async fn memory_mb(pids: &[u32]) -> HashMap<u32, u64> {
    let read = |pid: &u32| {
        let bytes = saint_providers::host_memory::process_rss_bytes(*pid)?;
        Some((*pid, bytes / (1024 * 1024)))
    };
    pids.iter().filter_map(read).collect()
}

/// What the system says about the CPU use of processes.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) enum CpuReading {
    /// CPU time since each process started.
    Seconds(HashMap<u32, f64>),
    /// Percent of one core, now.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Percent(HashMap<u32, f64>),
}

#[cfg(target_os = "linux")]
pub(crate) async fn cpu(pids: &[u32]) -> CpuReading {
    // SAFETY: only reads a system constant.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let read = |pid: &u32| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name can hold spaces and parentheses; the state comes after it.
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
        let user: f64 = fields.next()?.parse().ok()?;
        let system: f64 = fields.next()?.parse().ok()?;
        Some((*pid, (user + system) / ticks))
    };
    CpuReading::Seconds(pids.iter().filter_map(read).collect())
}

#[cfg(windows)]
pub(crate) async fn cpu(pids: &[u32]) -> CpuReading {
    let read = |pid: &u32| {
        Some((
            *pid,
            saint_providers::host_memory::process_cpu_seconds(*pid)?,
        ))
    };
    CpuReading::Seconds(pids.iter().filter_map(read).collect())
}

#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) async fn cpu(pids: &[u32]) -> CpuReading {
    if pids.is_empty() {
        return CpuReading::Percent(HashMap::new());
    }
    let list = pids.iter().map(u32::to_string).collect::<Vec<_>>();
    let output = run("ps", &["-o", "pid=,pcpu=", "-p", &list.join(",")]).await;
    let output = output.unwrap_or_default();
    let rows = output.lines().filter_map(|line| {
        let (pid, percent) = line.trim().split_once(char::is_whitespace)?;
        let percent = percent.trim().replace(',', ".").parse().ok()?;
        Some((pid.parse().ok()?, percent))
    });
    CpuReading::Percent(rows.collect())
}

#[cfg(windows)]
async fn read_folders(_pids: &[u32]) -> HashMap<u32, String> {
    HashMap::new()
}

#[cfg(not(windows))]
async fn read_folders(pids: &[u32]) -> HashMap<u32, String> {
    if pids.is_empty() {
        return HashMap::new();
    }
    if cfg!(target_os = "linux") {
        return pids
            .iter()
            .filter_map(|pid| {
                let folder = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
                Some((*pid, folder.to_string_lossy().into_owned()))
            })
            .collect();
    }
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    parse_lsof_cwd(&run_lsof(&["-a", "-d", "cwd", "-Fn", "-p", &list]).await)
}

#[cfg(unix)]
fn can_signal(pid: u32) -> bool {
    // SAFETY: signal 0 only asks whether the process exists and may be signalled.
    i32::try_from(pid).is_ok_and(|pid| unsafe { libc::kill(pid, 0) } == 0)
}

#[cfg(not(unix))]
fn can_signal(_pid: u32) -> bool {
    true
}

pub(crate) async fn list() -> Vec<LocalServer> {
    let (listeners, processes) = tokio::join!(read_listeners(), read_processes());
    let mut pids: Vec<u32> = listeners
        .iter()
        .flat_map(|listener| lineage(listener.pid, &processes, LINEAGE_MAX_DEPTH))
        .collect();
    pids.sort_unstable();
    pids.dedup();
    let folders = read_folders(&pids).await;
    add_page_titles(build_servers(&listeners, &processes, &folders, can_signal)).await
}

/// The addresses held by `root_pid` or by any process it started.
pub(crate) async fn listeners_of_tree(root_pid: u32) -> Vec<Listener> {
    let (listeners, processes) = tokio::join!(read_listeners(), read_processes());
    listeners
        .into_iter()
        .filter(|listener| lineage(listener.pid, &processes, 64).contains(&root_pid))
        .collect()
}

pub(crate) struct Stopped {
    pub result: Value,
    /// The row that was signalled, so its tracked project run can be closed too.
    pub server: Option<LocalServer>,
}

#[cfg(unix)]
async fn terminate(pid: u32) -> Result<(), String> {
    let pid = i32::try_from(pid).map_err(|error| error.to_string())?;
    // SAFETY: the pid was just checked to be a development server the user owns.
    if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error().to_string())
}

#[cfg(windows)]
async fn terminate(pid: u32) -> Result<(), String> {
    let taskkill = windows_binary("System32\\taskkill.exe");
    let status = crate::rpc::projects_and_git::no_window_cmd(taskkill)
        .args(["/F", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .map_err(|error| error.to_string())?;
    if status.success() {
        return Ok(());
    }
    Err("Failed to stop the local server.".into())
}

/// Stops the server that holds `port` as `pid`. It is looked up again first, so a stale row can
/// never stop another process.
pub(crate) async fn stop(pid: u32, port: u16) -> Stopped {
    let result = |stopped: bool, message: &str| json!({ "pid": pid, "stopped": stopped, "message": message });
    let found = list()
        .await
        .into_iter()
        .find(|server| server.pid == pid && server.ports.contains(&port));
    let Some(server) = found else {
        return Stopped {
            result: result(false, "That local server is no longer running."),
            server: None,
        };
    };
    if !server.is_stoppable {
        return Stopped {
            result: result(false, "Saint cannot signal this process."),
            server: None,
        };
    }
    let outcome = match terminate(pid).await {
        Err(message) => result(false, &message),
        Ok(()) => {
            tokio::time::sleep(STOP_SETTLE).await;
            let alive = read_processes().await.contains_key(&pid);
            if alive {
                result(
                    false,
                    "Stop signal sent; the process is still shutting down.",
                )
            } else {
                result(true, "Stopped.")
            }
        }
    };
    Stopped {
        result: outcome,
        server: Some(server),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn processes(rows: &[(u32, u32, &str)]) -> Processes {
        rows.iter()
            .map(|(pid, ppid, raw)| {
                (
                    *pid,
                    ProcessInfo {
                        ppid: *ppid,
                        name: None,
                        raw: (*raw).to_string(),
                    },
                )
            })
            .collect()
    }

    fn build(lsof: &[&str], rows: &[(u32, u32, &str)]) -> Vec<LocalServer> {
        build_servers(
            &parse_lsof_listeners(&lsof.join("\n")),
            &processes(rows),
            &HashMap::new(),
            |_| true,
        )
    }

    fn endpoint(listener: &Listener) -> (u32, &str, &str, u16, &str) {
        (
            listener.pid,
            &listener.command,
            &listener.host,
            listener.port,
            listener.family,
        )
    }

    #[test]
    fn reads_listeners_from_every_tool() {
        let lsof = parse_lsof_listeners(
            "p123\ncnode\nf12\nPTCP\nn127.0.0.1:5173\nf13\nPTCP\nn[::1]:5173\np456\ncPython\nPTCP\nn*:8000",
        );
        assert_eq!(
            lsof.iter().map(endpoint).collect::<Vec<_>>(),
            [
                (123, "node", "127.0.0.1", 5173, "tcp4"),
                (123, "node", "::1", 5173, "tcp6"),
                (456, "Python", "*", 8000, "tcp"),
            ]
        );
        let ss = parse_ss_listeners(concat!(
            "LISTEN 0 511 [::1]:3000 [::]:* users:((\"bun\",pid=202,fd=18),(\"bun\",pid=203,fd=19))\n",
            "LISTEN 0 511 127.0.0.53%lo:53 0.0.0.0:* users:((\"systemd-resolve\",pid=404,fd=13))\n",
            "ESTAB 0 0 127.0.0.1:5173 127.0.0.1:54321 users:((\"node\",pid=101,fd=22))",
        ));
        assert_eq!(
            ss.iter().map(endpoint).collect::<Vec<_>>(),
            [
                (202, "bun", "::1", 3000, "tcp6"),
                (203, "bun", "::1", 3000, "tcp6"),
                (404, "systemd-resolve", "127.0.0.53", 53, "tcp4"),
            ]
        );
        // The state word is translated on other Windows languages.
        let netstat = parse_netstat_listeners(concat!(
            "  TCP    127.0.0.1:5173    0.0.0.0:0          ABH\u{d6}REN       4100\r\n",
            "  TCP    [::1]:3000        [::]:0             LISTENING    4200\r\n",
            "  TCP    127.0.0.1:5173    127.0.0.1:55555    ESTABLISHED  4100",
        ));
        assert_eq!(
            netstat.iter().map(endpoint).collect::<Vec<_>>(),
            [
                (4100, "", "127.0.0.1", 5173, "tcp4"),
                (4200, "", "::1", 3000, "tcp6"),
            ]
        );
        let folders = parse_lsof_cwd("px\nn/ignored\np789\nn/Users/dev/web\nn/Users/dev/other");
        assert_eq!(
            folders,
            HashMap::from([(789, "/Users/dev/web".to_string())])
        );
    }

    #[test]
    fn names_the_tool_and_ignores_apps_and_databases() {
        for (command, args, expected) in [
            ("node", "node ./node_modules/.bin/vite --host", Some("Vite")),
            ("bun", "bun run electron:dev", Some("Dev Server")),
            ("go", "go run ./cmd/web", Some("Go")),
            ("mongod", "mongod --config /opt/mongod.conf", None),
            ("node", "node server.js", None),
            ("next", "next start", None),
            (
                "node",
                "node ./node_modules/@expo/cli/build/bin/cli start",
                Some("Expo"),
            ),
            ("node", "react-native start", Some("Metro")),
            (
                "node",
                "node /projects/expo-app/node_modules/vite/bin/vite.js",
                Some("Vite"),
            ),
        ] {
            assert_eq!(dev_server_kind(command, args), expected, "{args}");
        }
        assert!(is_ignored(
            "Slack Helper (GPU)",
            "Slack Helper (GPU)",
            &[6463]
        ));
        assert!(is_ignored("Saint", "/Applications/Saint", &[61449]));
        assert!(is_ignored("node", "vite", &[80]));
        assert!(!is_ignored("node", "vite", &[80, 5173]));
    }

    #[test]
    fn builds_rows_from_the_whole_lineage_without_leaking_secrets() {
        let servers = build(
            &["p12095", "cnode", "PTCP", "n*:3000", "n127.0.0.1:3000"],
            &[
                (12095, 12094, "next-server (v16.2.3)"),
                (12094, 12064, "node ./node_modules/.bin/next dev"),
                (12064, 1, "sh -c APP_PASSWORD=hunter2 npm run dev"),
            ],
        );
        assert_eq!(servers.len(), 1);
        let row = servers[0].to_json();
        assert_eq!(row["displayName"], "Next.js");
        assert_eq!(row["args"], "next-server (v16.2.3)");
        assert_eq!(row["ppid"], 12094);
        assert_eq!(row["ports"], json!([3000]));
        assert_eq!(row["addresses"][0]["url"], "http://localhost:3000");
        assert_eq!(row["addresses"][1]["url"], "http://127.0.0.1:3000");
        assert!(!row.to_string().contains("hunter2"));

        // A child without a folder of its own takes its parent's.
        let servers = build_servers(
            &parse_lsof_listeners("p456\ncnode\nPTCP\nn127.0.0.1:5173"),
            &processes(&[(456, 123, "node child"), (123, 1, "bun run dev")]),
            &HashMap::from([(123, "/dev/monorepo".to_string())]),
            |_| false,
        );
        let row = servers[0].to_json();
        assert_eq!(row["cwd"], "/dev/monorepo");
        assert_eq!(
            row["stopDisabledReason"],
            "Saint cannot signal this process."
        );

        let windows = build_servers(
            &parse_netstat_listeners("  TCP  127.0.0.1:5173  0.0.0.0:0  LISTENING  4100"),
            &parse_windows_processes(
                r#"{"ProcessId":4100,"ParentProcessId":1000,"Name":"node.exe","CommandLine":"node.exe ./node_modules/vite/bin/vite.js"}"#,
            ),
            &HashMap::new(),
            |_| true,
        );
        assert_eq!(windows[0].to_json()["command"], "node.exe");
    }

    #[test]
    fn probes_titles_only_where_it_is_harmless() {
        let probe = |raw: &str| {
            allows_title_probe(
                &build(&["p1", "cnode", "PTCP", "n127.0.0.1:8081"], &[(1, 0, raw)])[0],
            )
        };
        assert!(!probe("node ./node_modules/metro/src/index.js"));
        assert!(!probe("node ./node_modules/@expo/cli/build/bin/cli start"));
        assert!(probe("bunx expo start --web"));
        assert!(probe("node ./node_modules/.bin/vite"));

        for (url, allowed) in [
            ("http://127.0.0.1:1/app", true),
            ("http://app.localhost:1", true),
            ("http://192.168.1.4:1", true),
            ("http://[::ffff:10.0.0.1]:1", true),
            ("https://example.com/", false),
            ("http://8.8.8.8/", false),
            ("ftp://127.0.0.1/", false),
        ] {
            assert_eq!(is_probe_url(&url.parse().unwrap()), allowed, "{url}");
        }
    }

    #[test]
    fn reads_a_title_from_html() {
        assert_eq!(
            page_title(
                r#"<meta property="og:title" content="Customer &amp; Admin"><title>Other</title>"#
            ),
            Some("Customer & Admin".into())
        );
        assert_eq!(
            page_title("<title>\n  Vite + React&nbsp;Dashboard\n</title>"),
            Some("Vite + React Dashboard".into())
        );
        assert_eq!(page_title("<p>nothing</p>"), None);
    }

    #[tokio::test]
    async fn follows_a_redirect_only_while_it_stays_local() {
        async fn serve(location: &'static str) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let reply = if String::from_utf8_lossy(&buf[..n]).starts_with("GET /app") {
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close\r\n\r\n<title>Local</title>".to_string()
                    } else {
                        format!("HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    };
                    let _ = socket.write_all(reply.as_bytes()).await;
                }
            });
            url
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();
        assert_eq!(
            fetch_title(&client, &serve("/app").await).await,
            Some("Local".into())
        );
        assert_eq!(
            fetch_title(&client, &serve("https://example.com/").await).await,
            None
        );
    }
}
