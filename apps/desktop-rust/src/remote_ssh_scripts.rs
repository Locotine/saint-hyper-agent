// FILE: remote_ssh_scripts.rs
// Purpose: POSIX shell scripts piped to a Remote SSH host to install, start and stop a Saint
//          server there, plus parsers for their `SAINT_REMOTE ` reports.
// Layer: Desktop Remote SSH utility (ported from the Electron `remoteSshScripts.ts`).

use serde::Deserialize;

pub const REPORT_PREFIX: &str = "SAINT_REMOTE ";

/// Reads the script from stdin inside the user's login shell so PATH from shell profiles
/// (nvm, mise, Homebrew) reaches `node`. Outer single quotes keep it valid for fish.
pub const LOGIN_SHELL_COMMAND: &str = r#"sh -c 'exec "${SHELL:-/bin/sh}" -lc "exec sh -s"'"#;

pub const NODE_REQUIREMENT: &str = "Node.js 22.16+, 23.11+ or 24+";

const PROVIDER_RUNTIME_IDLE_STOP_MS: u64 = 3 * 60_000;
const SERVER_IDLE_EXIT_MS: u64 = 10 * 60_000;
const SERVER_NODE_FLAGS: &str = "--max-old-space-size=1024 --max-semi-space-size=8";

/// WebSocket protocol requirements shipped by this desktop build (mirrors `@saint/contracts`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsProtocolIdentity {
    pub epoch: u32,
    pub min_revision: u32,
    pub max_revision: u32,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
}

/// One pre-staged native Rust server bundle for a specific POSIX target (`linux-x64`, `darwin-arm64`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTargetAsset {
    pub file: String,
    pub sha256: String,
    #[serde(default)]
    pub bin_sha256: Option<String>,
}

/// What `stage-remote-install.ts` wrote to `identity.json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallIdentity {
    pub version: String,
    pub deps_hash: String,
    #[serde(default)]
    pub bundle_tree: Option<String>,
    #[serde(default)]
    pub deps_trees: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub tree_hash_script: Option<String>,
    /// WebSocket compatibility requirements used to verify whether an already-running remote
    /// server (even from another app version) can be reused safely without restarting it.
    #[serde(default)]
    pub ws_protocol: Option<WsProtocolIdentity>,
    /// Version of the security-scanner pack this build ships; absent when it ships none.
    #[serde(default)]
    pub scanners_version: Option<String>,
    /// Backend runtime kind: `"rust"` for standalone native `saint-server`, or `None`/legacy `"node"`.
    #[serde(default)]
    pub runtime: Option<String>,
    /// Pre-staged native Rust server archives keyed by `<os>-<arch>` (e.g. `linux-x64`, `darwin-arm64`).
    #[serde(default)]
    pub targets: std::collections::BTreeMap<String, RemoteTargetAsset>,
    /// Base URL for downloading `saint-server-<os>-<arch>.tar.gz` directly on the remote host
    /// when the desktop bundle does not include a local archive for that platform.
    #[serde(default)]
    pub release_base_url: Option<String>,
}

pub struct Target<'a> {
    pub remote_root: &'a str,
    pub store_root: &'a str,
    pub identity: &'a InstallIdentity,
}

pub fn quote_shell(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

fn all(value: &str, ok: impl Fn(char) -> bool) -> bool {
    !value.is_empty() && value.chars().all(ok)
}

fn is_hex(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len()) && all(value, |c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// One tmux session per install folder, so the default and custom folders never collide.
pub fn tmux_session_name(remote_root: &str) -> String {
    let mut out = String::new();
    let mut in_bad_run = false;
    for c in remote_root.trim_start_matches('.').chars() {
        let ok = c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if ok {
            out.push(c);
        } else if !in_bad_run {
            out.push('-');
        }
        in_bad_run = !ok;
    }
    if out.is_empty() {
        "saint-remote".to_string()
    } else {
        out
    }
}

fn preamble(t: &Target) -> Result<String, String> {
    let id = t.identity;
    if !all(&id.version, |c| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-')
    }) {
        return Err(format!(
            "Unsupported Saint version for a remote install: {}",
            id.version
        ));
    }
    if !is_hex(&id.deps_hash, 8, 64) {
        return Err(format!(
            "Unsupported dependency hash for a remote install: {}",
            id.deps_hash
        ));
    }
    let mut lines = vec![
        "set -eu".to_string(),
        // Non-interactive login shells on macOS (`zsh -lc`) skip `~/.zshrc`, where Homebrew,
        // nvm/fnm/volta/mise, Claude/Cargo/npm-global/pnpm/Go, and `/usr/sbin` (`lsof`) often live.
        // Add all standard tool locations and any installed nvm/fnm Node bin dir (even when system
        // `node` already exists so CLIs installed under nvm remain discoverable).
        r#"for _p in /opt/homebrew/bin /opt/homebrew/sbin /usr/local/bin /usr/sbin "$HOME/.local/bin" "$HOME/.claude/local" "$HOME/.cargo/bin" "$HOME/.bun/bin" "$HOME/.npm-global/bin" "$HOME/.local/share/pnpm" "$HOME/.volta/bin" "$HOME/.asdf/shims" "$HOME/.local/share/mise/shims" "$HOME/.fnm/current/bin" "$HOME/go/bin" "$HOME/bin"; do
  [ -d "$_p" ] || continue
  case ":$PATH:" in *":$_p:"*) ;; *) PATH="$_p:$PATH" ;; esac
done
_nvm_pick=""
for _nvm in "$HOME/.nvm/versions/node"/*/bin "$HOME/.local/share/fnm/node-versions"/*/installation/bin "$HOME/Library/Application Support/fnm/node-versions"/*/installation/bin; do
  [ -x "$_nvm/node" ] || continue
  _nvm_pick="$_nvm"
done
if [ -n "$_nvm_pick" ]; then
  case ":$PATH:" in
    *":$_nvm_pick:"*) ;;
    *)
      if command -v node >/dev/null 2>&1; then
        PATH="$PATH:$_nvm_pick"
      else
        PATH="$_nvm_pick:$PATH"
      fi
      ;;
  esac
fi
if ! command -v node >/dev/null 2>&1; then
  for _nvm in "$HOME/.nvm/versions/node"/*/bin "$HOME/.local/share/fnm/node-versions"/*/installation/bin "$HOME/Library/Application Support/fnm/node-versions"/*/installation/bin; do
    [ -x "$_nvm/node" ] || continue
    if "$_nvm/node" -e 'const [a,b]=process.versions.node.split(".").map(Number);process.exit((a>=24||(a===23&&b>=11)||(a===22&&b>=16))?0:1)' 2>/dev/null; then
      PATH="$_nvm:$PATH"
    fi
  done
fi
export PATH"#
            .to_string(),
        format!(r#"root="$HOME/"{}"#, quote_shell(t.remote_root)),
        format!(r#"store_root="$HOME/"{}"#, quote_shell(t.store_root)),
        r#"store="$store_root/versions""#.into(),
        r#"deps_store="$store_root/deps""#.into(),
        format!("version={}", quote_shell(&id.version)),
        r#"staging="$root/staging/$version""#.into(),
        r#"run_dir="$root/run""#.into(),
        format!("session={}", quote_shell(&tmux_session_name(t.remote_root))),
        format!(r#"report() {{ printf '{REPORT_PREFIX}%s\n' "$1"; }}"#),
        "node_abi=$(node -p process.versions.modules 2>/dev/null || echo none)".into(),
        format!(
            r#"deps_key="{}-$(uname -s | tr 'A-Z' 'a-z')-$(uname -m)-node$node_abi""#,
            id.deps_hash
        ),
        r#"deps_link="../../deps/$deps_key/node_modules""#.into(),
        r#"shared="${SAINT_REMOTE_SHARED_STORE:-}""#.into(),
        r#"case "$shared" in /*) ;; *) shared="" ;; esac"#.into(),
    ];
    lines.extend(auto_store_preamble_lines(id)?);
    lines.extend(scanner_preamble_lines(id)?);
    lines.push(
        r#"version_ready() {
  [ -f "$1/versions/$version/.installed" ] || return 1
  [ "$(readlink "$1/versions/$version/node_modules" 2>/dev/null)" = "$deps_link" ] || return 1
  [ -f "$1/deps/$deps_key/.installed" ]
}
install_dir="$store/$version"
if [ -n "$shared" ] && version_ready "$shared"; then install_dir="$shared/versions/$version"; fi"#
            .into(),
    );
    let tree_hash = id.tree_hash_script.as_deref().unwrap_or("process.exit(1)");
    // Verifies that an explicit shared auto-store directory and its installed trees are owned
    // by root or the current user and cannot be mutated by other local users (no group/world write
    // bits, no symlinked store roots).
    const AUTO_STORE_SAFE_JS: &str = r#"const fs=require("fs"),uid=typeof process.getuid==="function"?process.getuid():0;const root=process.argv[1];for(const p of [root,root+"/versions",root+"/deps"]){let st;try{st=fs.lstatSync(p)}catch{process.exit(1)}if(st.isSymbolicLink()||!st.isDirectory())process.exit(1);if(st.uid!==0&&st.uid!==uid)process.exit(1);const writable=(st.mode&0o022)!==0;const rootSticky=st.uid===0&&(st.mode&0o1000)!==0;if(writable&&!rootSticky)process.exit(1)}process.exit(0)"#;
    const AUTO_TREE_SAFE_JS: &str = r#"const fs=require("fs"),path=require("path"),uid=typeof process.getuid==="function"?process.getuid():0;const stack=process.argv.slice(1);while(stack.length){const p=stack.pop();let st;try{st=fs.lstatSync(p)}catch{process.exit(1)}if(st.uid!==0&&st.uid!==uid)process.exit(1);if(!st.isSymbolicLink()&&(st.mode&0o022)!==0)process.exit(1);if(st.isDirectory()){for(const e of fs.readdirSync(p))stack.push(path.join(p,e))}}process.exit(0)"#;
    lines.push(format!(
        r#"tree_hash() {{ node -e {} "$@"; }}
auto_store_safe() {{ node -e {} "$1" >/dev/null 2>&1; }}
auto_tree_safe() {{ node -e {} "$@" >/dev/null 2>&1; }}
auto_ready() {{
  version_ready "$1" || return 1
  auto_store_safe "$1" || return 1
  auto_tree_safe "$1/versions/$version" "$1/deps/$deps_key" || return 1
  [ "$(tree_hash "$1/versions/$version" .installed node_modules 2>/dev/null)" = "$bundle_tree" ] || return 1
  [ "$(tree_hash "$1/deps/$deps_key" .installed 2>/dev/null)" = "$deps_tree" ]
}}
pick_install_dir() {{
  [ "$install_dir" = "$store/$version" ] || return 0
  version_ready "$store_root" && return 0
  if [ -n "$auto_shared" ] && auto_ready "$auto_shared"; then install_dir="$auto_shared/versions/$version"; fi
  return 0
}}
auto_prepare() {{
  mkdir -p "$1/versions" "$1/deps" 2>/dev/null || return 1
  for auto_dir in "$1" "$1/versions" "$1/deps"; do
    if [ -O "$auto_dir" ]; then chmod 700 "$auto_dir" 2>/dev/null || true; fi
    [ -w "$auto_dir" ] || return 1
  done
  auto_store_safe "$1" || return 1
}}"#,
        quote_shell(tree_hash),
        quote_shell(AUTO_STORE_SAFE_JS),
        quote_shell(AUTO_TREE_SAFE_JS)
    ));
    Ok(lines.join("\n"))
}

/// Optional shared auto-store used only when explicitly opted into via `SAINT_REMOTE_AUTO_STORE`
/// (and verified against the build's tree hashes + strict ownership/permission checks). Never
/// defaults to world-writable `/var/tmp` or `/Users/Shared` so multi-user SSH hosts stay safe.
fn auto_store_preamble_lines(id: &InstallIdentity) -> Result<Vec<String>, String> {
    let (Some(bundle_tree), Some(_)) = (id.bundle_tree.as_deref(), id.tree_hash_script.as_deref())
    else {
        return Ok(vec![
            r#"auto_shared="""#.into(),
            r#"bundle_tree="""#.into(),
            r#"deps_tree="""#.into(),
        ]);
    };
    if id.deps_trees.is_empty() {
        return Ok(vec![
            r#"auto_shared="""#.into(),
            r#"bundle_tree="""#.into(),
            r#"deps_tree="""#.into(),
        ]);
    }
    if !is_hex(bundle_tree, 64, 64) || !id.deps_trees.values().all(|t| is_hex(t, 64, 64)) {
        return Err("A remote install tree hash must be 64 hex digits.".into());
    }
    let trees = serde_json::to_string(&id.deps_trees).map_err(|e| e.to_string())?;
    Ok(vec![
        format!("bundle_tree={}", quote_shell(bundle_tree)),
        format!(
            r#"deps_tree=$(node -p 'JSON.parse(process.argv[1])[process.platform + "-" + process.arch] || ""' {} 2>/dev/null || true)"#,
            quote_shell(&trees)
        ),
        r#"auto_shared=""
if [ -z "$shared" ] && [ -n "$deps_tree" ]; then
  case "${SAINT_REMOTE_AUTO_STORE:-}" in /*) auto_shared="$SAINT_REMOTE_AUTO_STORE" ;; esac
fi"#
            .into(),
    ])
}

fn checked_scanners_version(id: &InstallIdentity) -> Result<&str, String> {
    match id.scanners_version.as_deref() {
        Some(v) if is_hex(v, 8, 64) => Ok(v),
        Some(v) => Err(format!(
            "Unsupported scanner pack version for a remote install: {v}"
        )),
        None => Err("This Saint build ships no scanner pack.".into()),
    }
}

fn check_scanner_platform(platform: &str) -> Result<(), String> {
    match platform.split_once('-') {
        Some(("darwin" | "linux", "arm64" | "x64")) => Ok(()),
        _ => Err(format!(
            "Unsupported scanner platform for a remote install: {platform}"
        )),
    }
}

/// The scanner pack lives in the store next to versions/ and deps/, one folder per pack
/// version, so it uploads once per host and every install folder reuses it.
fn scanner_preamble_lines(id: &InstallIdentity) -> Result<Vec<String>, String> {
    if id.scanners_version.is_none() {
        return Ok(Vec::new());
    }
    let version = checked_scanners_version(id)?;
    Ok(vec![
        r#"scanner_pa=$(node -p 'process.platform + "-" + process.arch' 2>/dev/null || echo none)"#
            .into(),
        format!(r#"scanner_root="$store_root/scanners/{version}""#),
        r#"scanner_dir="$scanner_root/scanners/$scanner_pa""#.into(),
    ])
}

/// Unpacks one `scanner-<platform>-<arch>.tar.gz` from stdin into this folder's staging.
pub fn scanner_upload_command(t: &Target, platform: &str) -> Result<String, String> {
    let version = checked_scanners_version(t.identity)?;
    check_scanner_platform(platform)?;
    let staging = format!(
        r#""$HOME/"{}"#,
        quote_shell(&format!("{}/staging/scanners-{version}", t.remote_root))
    );
    let dir = format!("{staging}/{}", quote_shell(&format!("scanners/{platform}")));
    Ok(format!(
        "sh -c {}",
        quote_shell(&format!(
            "set -eu; rm -rf {staging}; mkdir -p {dir}; tar -xzf - -C {dir}"
        ))
    ))
}

/// Publishes the uploaded scanner pack to `scanners/<version>/` with one atomic rename.
pub fn scanner_install_script(t: &Target, platform: &str) -> Result<String, String> {
    let version = checked_scanners_version(t.identity)?;
    check_scanner_platform(platform)?;
    let quoted = quote_shell(platform);
    Ok(format!(
        r#"{preamble}
{PUBLISH_FUNCTION}
scanner_staging="$root/staging/scanners-{version}"
if [ ! -d "$scanner_staging/scanners/{platform}" ] || [ -z "$(ls -A "$scanner_staging/scanners/{platform}")" ]; then
  echo "Saint did not upload its scanner pack." >&2
  exit 1
fi
if [ "$scanner_pa" != {quoted} ]; then
  echo "The scanner pack is for {platform}, this host is $scanner_pa." >&2
  exit 1
fi
mkdir -p "$store_root/scanners"
chmod -R go-w "$scanner_staging"
: >"$scanner_staging/.installed"
publish "$scanner_staging" "$scanner_root"
rmdir "$root/staging" 2>/dev/null || true
report '{{"kind":"scanners"}}'
"#,
        preamble = preamble(t)?,
    ))
}

/// Moves this desktop's older folder's data (`<remote_root>/home`, `remote_root` being that
/// older folder) into the account's shared folder, stopping its server first. When the shared
/// folder already has data, or another desktop is moving right now, the older folder keeps
/// being used: two databases are never merged. Reports `migrated` or `legacy`, or nothing
/// when there was nothing to move.
#[cfg(test)]
pub fn migrate_root_script(t: &Target) -> Result<String, String> {
    Ok(format!(
        r#"{preamble}
{SERVER_ALIVE_FUNCTION}
shared_home="$store_root/home"
if [ ! -d "$root/home" ]; then exit 0; fi
lock="$store_root/.migrating"
mkdir -p "$store_root"
[ -n "$(find "$lock" -maxdepth 0 -mmin +10 2>/dev/null)" ] && rmdir "$lock" 2>/dev/null || true
if [ -e "$shared_home" ] || ! mkdir "$lock" 2>/dev/null; then
  report '{{"kind":"legacy"}}'
  exit 0
fi
trap 'rmdir "$lock" 2>/dev/null || true' EXIT
{STOP_SERVER_LINES}
if mv "$root/home" "$shared_home"; then
  report '{{"kind":"migrated"}}'
else
  report '{{"kind":"legacy"}}'
fi
"#,
        preamble = preamble(t)?,
    ))
}

const SERVER_ALIVE_FUNCTION: &str = r#"server_alive() {
  [ -f "$run_dir/server.pid" ] || return 1
  pid=$(cat "$run_dir/server.pid" 2>/dev/null || true)
  [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || return 1
  if [ -r "/proc/$pid/cmdline" ]; then
    command_line=$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null || true)
    case "$command_line" in *dist/index.mjs*|*saint-server*) return 0 ;; esac
  fi
  command_line=$(COLUMNS= ps -ww -p "$pid" -o args= 2>/dev/null || ps -p "$pid" -o args= 2>/dev/null) || return 0
  case "$command_line" in *dist/index.mjs*|*saint-server*) return 0 ;; esac
  return 1
}"#;

/// `command -v python3` also finds the macOS stub, which only offers to install the developer
/// tools and fails. It is not started at all: each start opens a dialog on that Mac.
const PYTHON3_WORKS_FUNCTION: &str = r#"python3_works() {
  python3_path=$(command -v python3 2>/dev/null) || return 1
  if [ "$python3_path" = /usr/bin/python3 ] && [ "$(uname -s)" = Darwin ]; then
    xcode-select -p >/dev/null 2>&1 || return 1
  fi
  python3 -c 'import json, socket, urllib.request' </dev/null >/dev/null 2>&1
}"#;

/// What a server's `/health` says, with whatever the host has to ask it; empty without an answer.
const HEALTH_BODY_FUNCTION: &str = r#"health_body() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsS --noproxy '*' --max-time 3 "http://127.0.0.1:$1/health"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -T 3 -t 1 -O - "http://127.0.0.1:$1/health"
  elif python3_works; then
    python3 -c 'import sys,urllib.request as u; print(u.build_opener(u.ProxyHandler({})).open("http://127.0.0.1:"+sys.argv[1]+"/health",timeout=3).read().decode())' "$1" </dev/null
  fi
}"#;

/// Whether a server answers on this port, for hosts with curl or wget.
const HEALTH_FUNCTIONS: &str = r#"has_http_client() {
  command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1
}
health_ok() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsS --max-time 3 "http://127.0.0.1:$1/health" >/dev/null 2>&1
  else
    wget -q -T 3 -t 1 -O /dev/null "http://127.0.0.1:$1/health" >/dev/null 2>&1
  fi
}"#;

const STOP_SERVER_LINES: &str = r#"if server_alive; then
  kill "$pid" 2>/dev/null || true
  waited=0
  while kill -0 "$pid" 2>/dev/null && [ "$waited" -lt 50 ]; do sleep 0.2; waited=$((waited + 1)); done
  kill -9 "$pid" 2>/dev/null || true
fi
if command -v tmux >/dev/null 2>&1; then tmux kill-session -t "$session" 2>/dev/null || true; fi
rm -f "$run_dir/server.pid" "$run_dir/server.json""#;

fn ws_negotiate_query(id: &InstallIdentity) -> Result<String, String> {
    let Some(ws) = id.ws_protocol.as_ref() else {
        return Ok(String::new());
    };
    let encoded_build = id.version.replace('+', "%2B");
    let mut parts = vec![
        format!("x-saint-client-build={encoded_build}"),
        format!("x-saint-protocol-epoch={}", ws.epoch),
        format!("x-saint-protocol-min-revision={}", ws.min_revision),
        format!("x-saint-protocol-max-revision={}", ws.max_revision),
    ];
    for cap in &ws.required_capabilities {
        if !all(cap, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')
        }) {
            return Err(format!(
                "Unsupported WebSocket capability in remote install identity: {cap}"
            ));
        }
        parts.push(format!("x-saint-required-capability={cap}"));
    }
    Ok(parts.join("&"))
}

const LIFECYCLE_LOCK_FUNCTIONS: &str = r#"lifecycle_lock="$run_dir/.lifecycle.lock"
clean_stale_lifecycle_lock() {
  [ -d "$lifecycle_lock" ] || return 0
  if [ -f "$lifecycle_lock/pid" ]; then
    lpid=$(cat "$lifecycle_lock/pid" 2>/dev/null || true)
    if [ -n "$lpid" ] && ! kill -0 "$lpid" 2>/dev/null; then
      rm -f "$lifecycle_lock/pid" 2>/dev/null || true
      rmdir "$lifecycle_lock" 2>/dev/null || true
      return 0
    fi
  fi
  if [ -n "$(find "$lifecycle_lock" -maxdepth 0 -mmin +3 2>/dev/null)" ]; then
    rm -rf "$lifecycle_lock" 2>/dev/null || true
  fi
}
wait_lifecycle_lock() {
  waited=0
  while [ -d "$lifecycle_lock" ] && [ "$waited" -lt 75 ]; do
    clean_stale_lifecycle_lock
    [ -d "$lifecycle_lock" ] || break
    sleep 0.2
    waited=$((waited + 1))
  done
}
acquire_lifecycle_lock() {
  mkdir -p "$run_dir"
  waited=0
  while ! mkdir "$lifecycle_lock" 2>/dev/null; do
    clean_stale_lifecycle_lock
    if [ "$waited" -ge 150 ]; then
      echo "Timed out waiting for another Saint server operation to finish." >&2
      return 1
    fi
    sleep 0.2
    waited=$((waited + 1))
  done
  printf '%s\n' "$$" >"$lifecycle_lock/pid" 2>/dev/null || true
  trap 'rm -f "$lifecycle_lock/pid" 2>/dev/null || true; rmdir "$lifecycle_lock" 2>/dev/null || true' EXIT
}"#;

/// Probes a live remote server over loopback HTTP (`/ws/negotiate` with `/health` fallback) and
/// prints a JSON object describing its port, version, token, reachability, and WS compatibility.
/// Retries briefly while the server PID is alive so a peer that just launched the server finishes
/// booting instead of being misclassified as dead.
const PROBE_RUNNING_SERVER_JS: &str = r#"const fs=require("fs");const [serverJsonPath,tokenPath,pidPath,negotiateQuery,retryMsRaw]=process.argv.slice(1);const retryMs=Number(retryMsRaw)||0;const pidAlive=()=>{try{const pid=Number(fs.readFileSync(pidPath,"utf8").trim());if(!Number.isInteger(pid)||pid<=0)return false;process.kill(pid,0);return true}catch{return false}};(async()=>{let info,token;try{info=JSON.parse(fs.readFileSync(serverJsonPath,"utf8"));token=fs.readFileSync(tokenPath,"utf8").trim()}catch{process.stdout.write("null");return}const port=Number(info&&info.port);const version=info&&typeof info.version==="string"?info.version:"";if(!Number.isInteger(port)||port<1||port>65535||!version||!token){process.stdout.write("null");return}const deadline=Date.now()+retryMs;let reachable=false,compatible=null,compatibilityAction=null,compatibilityMessage=null;while(true){try{if(negotiateQuery){const res=await fetch("http://127.0.0.1:"+port+"/ws/negotiate?"+negotiateQuery,{signal:AbortSignal.timeout(3000)});if(res.status===200){reachable=true;compatible=true;break}if(res.status===426){reachable=true;compatible=false;try{const body=await res.json();if(body&&typeof body.action==="string")compatibilityAction=body.action;if(body&&typeof body.message==="string")compatibilityMessage=body.message}catch{}break}if(res.status===404||res.status===501){const h=await fetch("http://127.0.0.1:"+port+"/health",{signal:AbortSignal.timeout(3000)});if(h.ok){reachable=true;compatible=null;break}}}else{const h=await fetch("http://127.0.0.1:"+port+"/health",{signal:AbortSignal.timeout(3000)});if(h.ok){reachable=true;compatible=null;break}}}catch{}if(Date.now()>=deadline||!pidAlive())break;await new Promise((r)=>setTimeout(r,400))}process.stdout.write(JSON.stringify({info:{port,version},token,reachable,compatible,compatibilityAction,compatibilityMessage}))})();"#;

/// Evaluates a probed running server inside `start_script`'s lifecycle lock so concurrent starts
/// from multiple desktops reuse a compatible server (or refuse to downgrade a newer one) instead
/// of killing each other. Prints a `SAINT_REMOTE` JSON line (`started` or `incompatible`) when
/// the script should exit without stopping the running server, or nothing to proceed with start.
const START_GUARD_JS: &str = r#"const [raw,myVersion,allowReplaceRaw]=process.argv.slice(1);const allowReplace=allowReplaceRaw==="true";let s;try{s=JSON.parse(raw)}catch{process.exit(0)}if(!s||s.reachable!==true||!s.info||!s.token)process.exit(0);const split=(v)=>{const m=v.match(/^(.*)-([0-9a-f]{12})$/);const core=m?m[1]:v;const i=core.indexOf("-");const nums=(i>=0?core.slice(0,i):core).split(".").map((n)=>/^\d+$/.test(n)?Number(n):NaN);const pre=i>=0?core.slice(i+1).split("."):null;return[nums,pre]};const cmp=(a,b)=>{const[ln,lp]=split(a),[rn,rp]=split(b);for(let i=0;i<3;i++){const x=i<ln.length?ln[i]:0,y=i<rn.length?rn[i]:0;if(Number.isNaN(x)||Number.isNaN(y))return 0;if(x!==y)return x-y}if(!lp&&!rp)return 0;if(lp&&!rp)return-1;if(!lp&&rp)return 1;for(let i=0;i<Math.max(lp.length,rp.length);i++){if(i>=lp.length)return-1;if(i>=rp.length)return 1;const l=lp[i],r=rp[i];if(/^\d+$/.test(l)&&/^\d+$/.test(r)){const d=Number(l)-Number(r);if(d!==0)return d}else if(l!==r)return l<r?-1:1}return 0};const ver=String(s.info.version||"");const order=cmp(ver,myVersion);if(s.compatible===true||(s.compatible===null&&order===0)){process.stdout.write(JSON.stringify({kind:"started",port:s.info.port,token:s.token,version:ver,reused:true}));process.exit(0)}if(order>0||s.compatibilityAction==="update-client"||!allowReplace){process.stdout.write(JSON.stringify({kind:"incompatible",version:ver,action:s.compatibilityAction||null,message:s.compatibilityMessage||null}));process.exit(0)}"#;

/// Reports node/tar availability, whether this version is installed, and any live server
/// (including loopback reachability and `/ws/negotiate` compatibility).
pub fn is_rust_runtime(t: &Target) -> bool {
    t.identity.runtime.as_deref() == Some("rust")
}

pub fn probe_script(t: &Target) -> Result<String, String> {
    let negotiate_query = ws_negotiate_query(t.identity)?;
    if is_rust_runtime(t) {
        return Ok(format!(
            r#"{preamble}
{SERVER_ALIVE_FUNCTION}
{LIFECYCLE_LOCK_FUNCTIONS}
{PYTHON3_WORKS_FUNCTION}
{HEALTH_BODY_FUNCTION}
pick_install_dir
wait_lifecycle_lock
tar_ok=false
if command -v tar >/dev/null 2>&1; then tar_ok=true; fi
installed=false
if [ -x "$install_dir/bin/saint-server" ] && [ -f "$install_dir/.installed" ]; then installed=true; fi
os_name=$(uname -s 2>/dev/null | tr 'A-Z' 'a-z' || echo unknown)
arch_name=$(uname -m 2>/dev/null || echo unknown)
case "$arch_name" in x86_64|amd64) arch_name=x64 ;; aarch64|arm64) arch_name=arm64 ;; esac
host_platform="${{os_name}}-${{arch_name}}"
server=null
if server_alive && [ -f "$run_dir/server.json" ] && [ -f "$run_dir/token" ]; then
  if python3_works; then
    server=$(python3 - "$run_dir/server.json" "$run_dir/token" "$run_dir/server.pid" {negotiate_query} 5000 <<'PY' 2>/dev/null || echo null
import json, os, sys, time, urllib.error, urllib.request
info_path, token_path, pid_path, neg_q, retry_raw = sys.argv[1:6]
retry_ms = int(retry_raw) if retry_raw.isdigit() else 0
def pid_alive():
    try:
        pid = int(open(pid_path).read().strip())
        if pid <= 0:
            return False
        os.kill(pid, 0)
        return True
    except Exception:
        return False
try:
    info = json.load(open(info_path))
    token = open(token_path).read().strip()
    port = int(info.get("port", 0))
    ver = str(info.get("version", ""))
    if not (1 <= port <= 65535 and ver and token):
        print("null")
        sys.exit(0)
except Exception:
    print("null")
    sys.exit(0)
deadline = time.time() + (retry_ms / 1000.0)
reachable = False
compatible = None
compat_action = None
compat_msg = None
while True:
    try:
        if neg_q:
            req = urllib.request.Request(f"http://127.0.0.1:{{port}}/ws/negotiate?{{neg_q}}")
            try:
                with urllib.request.urlopen(req, timeout=3) as r:
                    if r.status == 200:
                        reachable = True
                        compatible = True
                        break
            except urllib.error.HTTPError as e:
                if e.code == 426:
                    reachable = True
                    compatible = False
                    try:
                        body = json.loads(e.read().decode("utf-8", "ignore"))
                        compat_action = body.get("action")
                        compat_msg = body.get("message")
                    except Exception:
                        pass
                    break
                if e.code in (404, 501):
                    with urllib.request.urlopen(f"http://127.0.0.1:{{port}}/health", timeout=3) as h:
                        if h.status == 200:
                            reachable = True
                            compatible = None
                            break
        else:
            with urllib.request.urlopen(f"http://127.0.0.1:{{port}}/health", timeout=3) as h:
                if h.status == 200:
                    reachable = True
                    compatible = None
                    break
    except Exception:
        pass
    if time.time() >= deadline or not pid_alive():
        break
    time.sleep(0.4)
print(json.dumps({{
    "info": {{"port": port, "version": ver}},
    "token": token,
    "reachable": reachable,
    "compatible": compatible,
    "compatibilityAction": compat_action,
    "compatibilityMessage": compat_msg,
}}))
PY
)
  elif command -v node >/dev/null 2>&1; then
    server=$(node -e {probe_js} "$run_dir/server.json" "$run_dir/token" "$run_dir/server.pid" {negotiate_query} 5000 2>/dev/null || echo null)
  elif command -v curl >/dev/null 2>&1; then
    _p=$(sed -n 's/.*"port"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$run_dir/server.json" | head -n 1)
    _v=$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$run_dir/server.json" | head -n 1)
    _t=$(tr -d '\r\n' <"$run_dir/token" 2>/dev/null || true)
    if [ -n "$_p" ] && [ -n "$_v" ] && [ -n "$_t" ]; then
      _code=$(curl -s -o /dev/null -w '%{{http_code}}' --max-time 3 "http://127.0.0.1:$_p/ws/negotiate?{raw_neg}" 2>/dev/null || echo 000)
      if [ "$_code" = "200" ]; then
        server="{{\"info\":{{\"port\":$_p,\"version\":\"$_v\"}},\"token\":\"$_t\",\"reachable\":true,\"compatible\":true}}"
      elif [ "$_code" = "426" ]; then
        server="{{\"info\":{{\"port\":$_p,\"version\":\"$_v\"}},\"token\":\"$_t\",\"reachable\":true,\"compatible\":false}}"
      elif curl -fsS --max-time 3 "http://127.0.0.1:$_p/health" >/dev/null 2>&1; then
        server="{{\"info\":{{\"port\":$_p,\"version\":\"$_v\"}},\"token\":\"$_t\",\"reachable\":true,\"compatible\":null}}"
      else
        server="{{\"info\":{{\"port\":$_p,\"version\":\"$_v\"}},\"token\":\"$_t\",\"reachable\":false,\"compatible\":null}}"
      fi
    fi
  fi
  [ -n "$server" ] || server=null
fi
busy=false
if [ "$server" != null ]; then
  _p=$(sed -n 's/.*"port"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$run_dir/server.json" 2>/dev/null | head -n 1)
  case "$(health_body "$_p" 2>/dev/null || true)" in *'"busy":true'*) busy=true ;; esac
fi
report "{{\"kind\":\"probe\",\"node\":\"rust\",\"tar\":$tar_ok,\"installed\":$installed,\"deps\":true,\"platform\":\"$host_platform\",\"scanners\":true,\"busy\":$busy,\"server\":$server}}"
"#,
            preamble = preamble(t)?,
            probe_js = quote_shell(PROBE_RUNNING_SERVER_JS),
            negotiate_query = quote_shell(&negotiate_query),
            raw_neg = negotiate_query,
        ));
    }
    Ok(format!(
        r#"{}
{SERVER_ALIVE_FUNCTION}
{LIFECYCLE_LOCK_FUNCTIONS}
pick_install_dir
wait_lifecycle_lock
node_version=$(node --version 2>/dev/null || true)
tar_ok=false
if command -v tar >/dev/null 2>&1; then tar_ok=true; fi
installed=false
if [ "$install_dir" != "$store/$version" ] || version_ready "$store_root"; then installed=true; fi
deps=false
if [ -f "$deps_store/$deps_key/.installed" ]; then deps=true; fi
host_platform=$(node -p 'process.platform + "-" + process.arch' 2>/dev/null || true)
scanners=false
{scanners_check}
server=null
if server_alive && [ -f "$run_dir/server.json" ] && [ -f "$run_dir/token" ]; then
  server=$(node -e {probe_js} "$run_dir/server.json" "$run_dir/token" "$run_dir/server.pid" {negotiate_query} 5000 2>/dev/null || echo null)
  [ -n "$server" ] || server=null
fi
report "{{\"kind\":\"probe\",\"node\":\"$node_version\",\"tar\":$tar_ok,\"installed\":$installed,\"deps\":$deps,\"platform\":\"$host_platform\",\"scanners\":$scanners,\"server\":$server}}"
"#,
        preamble(t)?,
        probe_js = quote_shell(PROBE_RUNNING_SERVER_JS),
        negotiate_query = quote_shell(&negotiate_query),
        scanners_check = if t.identity.scanners_version.is_some() {
            r#"if [ -f "$scanner_root/.installed" ] && [ -d "$scanner_dir" ]; then scanners=true; fi"#
        } else {
            ""
        },
    ))
}

/// Unpacks the gzipped bundle from stdin into this install folder's own staging folder.
pub fn upload_command(t: &Target) -> String {
    let staging = format!(
        r#""$HOME/"{}"#,
        quote_shell(&format!("{}/staging/{}", t.remote_root, t.identity.version))
    );
    format!(
        "sh -c {}",
        quote_shell(&format!(
            "set -eu; rm -rf {staging}; mkdir -p {staging}; tar -xzf - -C {staging}"
        ))
    )
}

/// Writes the dependency pack from stdin into the staging folder `upload_command` made.
pub fn deps_upload_command(t: &Target) -> String {
    let file = format!(
        r#""$HOME/"{}"#,
        quote_shell(&format!(
            "{}/staging/{}/deps.tar.gz",
            t.remote_root, t.identity.version
        ))
    );
    format!("sh -c {}", quote_shell(&format!("set -eu; cat >{file}")))
}

const PUBLISH_FUNCTION: &str = r#"publish() {
  node -e '
const fs = require("fs");
const [staging, target, link] = process.argv.slice(1);
try {
  fs.renameSync(staging, target);
} catch {
  if (fs.existsSync(target + "/.installed")) {
    if (link) {
      const next = target + "/node_modules.next-" + process.pid;
      fs.rmSync(next, { force: true });
      fs.symlinkSync(link, next);
      fs.renameSync(next, target + "/node_modules");
    }
    fs.rmSync(staging, { recursive: true, force: true });
  } else {
    fs.rmSync(target, { recursive: true, force: true });
    fs.renameSync(staging, target);
  }
}
' "$@"
}"#;

/// Downloads `saint-server-<platform>.tar.gz` directly on the remote host from
/// `identity.release_base_url`, verifies its `.sha256` from the release (plus optional
/// `expected_bin_sha256` on the extracted `bin/saint-server`), and unpacks it into `$staging`.
pub fn download_bundle_script(
    t: &Target,
    platform: &str,
    expected_bin_sha256: Option<&str>,
) -> Result<String, String> {
    if !all(platform, |c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        return Err(format!(
            "Unsupported remote platform for server download: {platform}"
        ));
    }
    let base_url = t
        .identity
        .release_base_url
        .as_deref()
        .map(str::trim)
        .filter(|u| {
            u.starts_with("https://")
                || u.starts_with("http://127.0.0.1")
                || u.starts_with("http://localhost")
        })
        .ok_or_else(|| {
            format!(
                "No valid release download URL configured for remote platform {platform}."
            )
        })?;
    if let Some(sha) = expected_bin_sha256 {
        if !is_hex(sha, 64, 64) {
            return Err(format!("Invalid SHA256 checksum for {platform}: {sha}"));
        }
    }
    let archive_url = format!("{}/saint-server-{platform}.tar.gz", base_url.trim_end_matches('/'));
    let sha_url = format!("{archive_url}.sha256");
    let expected_bin = expected_bin_sha256.unwrap_or("");
    Ok(format!(
        r#"{}
rm -rf "$staging"
mkdir -p "$staging"
tmp_archive="$staging/.bundle.tar.gz"
archive_url={}
sha_url={}
expected_bin_sha={}
if command -v curl >/dev/null 2>&1; then
  curl -fsSL "$archive_url" -o "$tmp_archive"
  expected_archive_sha=$(curl -fsSL "$sha_url" 2>/dev/null | awk '{{print $1}}' || true)
elif command -v wget >/dev/null 2>&1; then
  wget -qO "$tmp_archive" "$archive_url"
  expected_archive_sha=$(wget -qO- "$sha_url" 2>/dev/null | awk '{{print $1}}' || true)
else
  echo "Neither curl nor wget is available on the remote host to download saint-server." >&2
  exit 1
fi
sha256_of() {{
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{{print $1}}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{{print $1}}'
  fi
}}
if [ -n "$expected_archive_sha" ]; then
  actual_archive_sha=$(sha256_of "$tmp_archive")
  if [ -n "$actual_archive_sha" ] && [ "$actual_archive_sha" != "$expected_archive_sha" ]; then
    echo "Downloaded saint-server archive checksum mismatch (expected $expected_archive_sha, got $actual_archive_sha)." >&2
    rm -f "$tmp_archive"
    exit 1
  fi
fi
tar -xzf "$tmp_archive" -C "$staging"
rm -f "$tmp_archive"
if [ -n "$expected_bin_sha" ] && [ -f "$staging/bin/saint-server" ]; then
  actual_bin_sha=$(sha256_of "$staging/bin/saint-server")
  if [ -n "$actual_bin_sha" ] && [ "$actual_bin_sha" != "$expected_bin_sha" ]; then
    echo "Extracted saint-server binary checksum mismatch (expected $expected_bin_sha, got $actual_bin_sha)." >&2
    rm -rf "$staging"
    exit 1
  fi
fi
report '{{"kind":"downloaded"}}'
"#,
        preamble(t)?,
        quote_shell(&archive_url),
        quote_shell(&sha_url),
        quote_shell(expected_bin),
    ))
}

/// Unpacks the uploaded dependency pack into `deps/` (once per pack, platform and Node ABI),
/// links the version's `node_modules` there and publishes the version with one rename.
pub fn install_script(t: &Target) -> Result<String, String> {
    if is_rust_runtime(t) {
        return Ok(format!(
            r#"{}
mkdir -p "$store_root/versions"
if [ ! -f "$staging/bin/saint-server" ]; then
  echo "Saint did not upload the native Rust saint-server binary." >&2
  exit 1
fi
chmod +x "$staging/bin/saint-server"
: >"$staging/.installed"
install_lock="$store_root/.install-$version.lock"
waited=0
while ! mkdir "$install_lock" 2>/dev/null; do
  if [ -n "$(find "$install_lock" -maxdepth 0 -mmin +3 2>/dev/null)" ]; then
    rmdir "$install_lock" 2>/dev/null || true
    continue
  fi
  if [ "$waited" -ge 150 ]; then
    echo "Timed out waiting for concurrent Rust server install." >&2
    exit 1
  fi
  sleep 0.2
  waited=$((waited + 1))
done
trap 'rmdir "$install_lock" 2>/dev/null || true' EXIT
target_dir="$store_root/versions/$version"
if [ ! -f "$target_dir/.installed" ] || [ ! -x "$target_dir/bin/saint-server" ]; then
  rm -rf "$target_dir"
  mv "$staging" "$target_dir"
else
  rm -rf "$staging"
fi
rmdir "$root/staging" 2>/dev/null || true
report '{{"kind":"installed"}}'
"#,
            preamble(t)?,
        ));
    }
    Ok(format!(
        r#"{}
{PUBLISH_FUNCTION}
{}"#,
        preamble(t)?,
        r#"mkdir -p "$root/staging"
pid_file="$root/staging/install.pid"
old_pid=$(cat "$pid_file" 2>/dev/null || true)
if [ -n "$old_pid" ] && [ "$old_pid" != "$$" ] && kill -0 "$old_pid" 2>/dev/null; then
  case "$(ps -p "$old_pid" -o args= 2>/dev/null || true)" in
    "sh -s"*)
      echo "Stopping an earlier install that is still running." >&2
      pkill -TERM -P "$old_pid" 2>/dev/null || true
      kill -TERM "$old_pid" 2>/dev/null || true
      sleep 2
      ;;
  esac
fi
echo "$$" >"$pid_file"
pack_file="$root/staging/deps-pack-$version.tgz"
if [ -f "$staging/deps.tar.gz" ]; then mv -f "$staging/deps.tar.gz" "$pack_file"; fi
deps_staging="$root/staging/deps-$deps_key"
publish_to() {
  if [ "$shared_install" = true ]; then
    shared_tmp="$auto_shared/.tmp-$(id -u)-$$-${2##*/}"
    rm -rf "$shared_tmp"
    cp -RP "$1" "$shared_tmp" || return 1
    chmod -R go-w "$shared_tmp" || return 1
    publish "$shared_tmp" "$2" "$3" || return 1
    rm -rf "$shared_tmp"
  else
    publish "$1" "$2" "$3"
  fi
}
install_into() {
  t_root="$1"
  mkdir -p "$t_root/versions" "$t_root/deps" || return 1
  if [ ! -f "$t_root/deps/$deps_key/.installed" ]; then
    if [ ! -f "$pack_file" ]; then
      echo "Saint did not upload its dependency pack; connect again to upload it." >&2
      return 1
    fi
    rm -rf "$deps_staging"
    mkdir -p "$deps_staging" || return 1
    echo "Unpacking the dependencies Saint uploaded." >&2
    tar -xzf "$pack_file" -C "$deps_staging" || return 1
    prebuild=$(node -p 'process.platform + "-" + process.arch') || return 1
    if [ ! -d "$deps_staging/node_modules/@lydell/node-pty-$prebuild" ]; then
      echo "Saint ships no terminal (node-pty) binary for $prebuild." >&2
      return 1
    fi
    for platform_dir in "$deps_staging"/node_modules/@lydell/node-pty-*; do
      [ -e "$platform_dir" ] || continue
      [ "${platform_dir##*/node-pty-}" = "$prebuild" ] || rm -rf "$platform_dir"
    done
    if [ "$shared_install" = true ] && [ "$(tree_hash "$deps_staging" .installed)" != "$deps_tree" ]; then
      echo "The unpacked dependencies differ from what Saint ships." >&2
      return 1
    fi
    : >"$deps_staging/.installed"
    publish_to "$deps_staging" "$t_root/deps/$deps_key" "" || return 1
  fi
  rm -rf "$staging/node_modules"
  ln -s "$deps_link" "$staging/node_modules" || return 1
  if [ "$shared_install" = true ] && [ "$(tree_hash "$staging" .installed node_modules)" != "$bundle_tree" ]; then
    echo "The uploaded Saint files differ from what Saint ships." >&2
    return 1
  fi
  : >"$staging/.installed"
  publish_to "$staging" "$t_root/versions/$version" "$deps_link" || return 1
  if [ "$shared_install" = true ]; then auto_ready "$t_root" || return 1; fi
  return 0
}
shared_install=false
if [ -n "$auto_shared" ] && auto_prepare "$auto_shared"; then
  shared_install=true
  if install_into "$auto_shared"; then
    echo "Installed Saint for every account of this host in $auto_shared." >&2
  else
    shared_install=false
    echo "Could not use the shared Saint folder $auto_shared; installing for this account." >&2
    install_into "$store_root"
  fi
else
  install_into "$store_root"
fi
rm -rf "$staging" "$deps_staging" "$pack_file"
rm -f "$pid_file"
rmdir "$root/staging" 2>/dev/null || true
report '{"kind":"installed"}'
"#
    ))
}

#[cfg(test)]
pub fn start_script(t: &Target, token: &str, dev_url: Option<&str>) -> Result<String, String> {
    start_script_with_policy(t, token, dev_url, true)
}

pub fn start_script_with_policy(
    t: &Target,
    token: &str,
    dev_url: Option<&str>,
    allow_replace_older_incompatible: bool,
) -> Result<String, String> {
    if !all(token, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err("Remote auth token must be URL-safe.".into());
    }
    let negotiate_query = ws_negotiate_query(t.identity)?;
    let dev_url_flag = match dev_url {
        Some(url)
            if (url.starts_with("http://") || url.starts_with("https://"))
                && all(url, |c| {
                    c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '[' | ']' | '/' | '-')
                }) =>
        {
            format!(" --dev-url {url}")
        }
        _ => String::new(),
    };
    let allow_replace_str = if allow_replace_older_incompatible {
        "true"
    } else {
        "false"
    };
    Ok(format!(
        r#"{preamble}
{SERVER_ALIVE_FUNCTION}
{LIFECYCLE_LOCK_FUNCTIONS}
{PYTHON3_WORKS_FUNCTION}
{HEALTH_FUNCTIONS}
pick_install_dir
mkdir -p "$run_dir" "$root/home"
chmod 700 "$root" "$run_dir"
acquire_lifecycle_lock
if server_alive && [ -f "$run_dir/server.json" ] && [ -f "$run_dir/token" ]; then
  is_isolated_client=false
  case "$root" in */clients/*) is_isolated_client=true ;; esac
  if [ -x "$install_dir/bin/saint-server" ] && [ "$is_isolated_client" = true ]; then
    # Per-client isolated root: reuse ONLY if the exact target version is healthy;
    # otherwise fall through to stop the stale per-client server and start the upgraded binary.
    if python3_works; then
      guard_report=$(python3 - "$run_dir/server.json" "$run_dir/token" "$version" {negotiate_query} <<'PY' 2>/dev/null || true
import json, sys, urllib.request
try:
    info = json.load(open(sys.argv[1]))
    token = open(sys.argv[2]).read().strip()
    target_ver = sys.argv[3]
    neg_q = sys.argv[4]
    port = int(info["port"])
    ver = str(info.get("version", ""))
    if token and ver == target_ver:
        url = f"http://127.0.0.1:{{port}}/ws/negotiate?{{neg_q}}" if neg_q else f"http://127.0.0.1:{{port}}/health"
        with urllib.request.urlopen(url, timeout=3) as r:
            if r.status == 200:
                print(json.dumps({{"kind": "started", "port": port, "token": token, "version": ver, "reused": True}}))
except Exception:
    pass
PY
)
    elif has_http_client; then
      _p=$(sed -n 's/.*"port"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$run_dir/server.json" | head -n 1)
      _v=$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$run_dir/server.json" | head -n 1)
      _t=$(tr -d '\r\n' <"$run_dir/token" 2>/dev/null || true)
      if [ -n "$_p" ] && [ "$_v" = "$version" ] && [ -n "$_t" ] && health_ok "$_p"; then
        guard_report="{{\"kind\":\"started\",\"port\":$_p,\"token\":\"$_t\",\"version\":\"$_v\",\"reused\":true}}"
      else
        guard_report=""
      fi
    else
      guard_report=""
    fi
  elif command -v node >/dev/null 2>&1; then
    existing_server=$(node -e {probe_js} "$run_dir/server.json" "$run_dir/token" "$run_dir/server.pid" {negotiate_query} 5000 2>/dev/null || echo null)
    guard_report=$(node -e {guard_js} "$existing_server" "$version" {allow_replace_str} 2>/dev/null || true)
  elif [ -x "$install_dir/bin/saint-server" ] && python3_works; then
    guard_report=$(python3 - "$run_dir/server.json" "$run_dir/token" "$version" <<'PY' 2>/dev/null || true
import json, sys, urllib.request
try:
    info = json.load(open(sys.argv[1]))
    token = open(sys.argv[2]).read().strip()
    target_ver = sys.argv[3]
    port = int(info["port"])
    ver = str(info.get("version", ""))
    if token and ver == target_ver:
        r = urllib.request.urlopen(f"http://127.0.0.1:{{port}}/health", timeout=3)
        if r.status == 200:
            print(json.dumps({{"kind": "started", "port": port, "token": token, "version": ver, "reused": True}}))
except Exception:
    pass
PY
)
  else
    guard_report=""
  fi
  if [ -n "$guard_report" ]; then
    report "$guard_report"
    exit 0
  fi
fi
{STOP_SERVER_LINES}
port=""
port_guessed=false
if command -v node >/dev/null 2>&1; then
  port=$(node -e 'const s=require("net").createServer();s.listen(0,"127.0.0.1",()=>{{process.stdout.write(String(s.address().port));s.close()}})' </dev/null 2>/dev/null || true)
fi
if [ -z "$port" ] && python3_works; then
  port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()' </dev/null 2>/dev/null || true)
fi
if [ -z "$port" ]; then
  # Nothing here can ask the system for a free port, and a fixed one meets the servers of
  # other accounts and desktops. Stay below the ports systems give to outgoing connections.
  port_guessed=true
  random=$(od -An -N2 -tu2 /dev/urandom 2>/dev/null | tr -dc '0-9')
  port=$((20000 + ${{random:-$$}} % 12000))
fi
umask 077
printf '%s' {token} >"$run_dir/token"
quote() {{ printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }}
{{
  echo '#!/bin/sh'
  echo "export PATH=$(quote "$PATH")"
  echo "SAINT_AUTH_TOKEN=\$(cat $(quote "$run_dir/token"))"
  echo 'export SAINT_AUTH_TOKEN'
  echo 'export SAINT_PROVIDER_RUNTIME_IDLE_STOP_MS={PROVIDER_RUNTIME_IDLE_STOP_MS}'
  echo 'export SAINT_IDLE_EXIT_MS={SERVER_IDLE_EXIT_MS}'
  echo 'export SAINT_CLIENT_SCOPED=1'
{scanner_env}
  echo "echo \$\$ >$(quote "$run_dir/server.pid")"
  if [ -n "$auto_shared" ] && [ "$install_dir" = "$auto_shared/versions/$version" ]; then
    echo "if ! node -e {auto_preexec_js} $(quote "$auto_shared") $(quote "$auto_shared/versions/$version") $(quote "$auto_shared/deps/$deps_key"); then echo 'Refusing to launch from tampered shared store.' >&2; exit 1; fi"
  fi
  if [ -x "$install_dir/bin/saint-server" ]; then
    echo "exec $(quote "$install_dir/bin/saint-server") --mode web --host 127.0.0.1 --port $port --home-dir $(quote "$root/home") --no-browser >>$(quote "$run_dir/server.log") 2>&1"
  else
    echo "exec node {SERVER_NODE_FLAGS} $(quote "$install_dir/dist/index.mjs") --mode web --host 127.0.0.1 --port $port --home-dir $(quote "$root/home") --no-browser{dev_url_flag} >>$(quote "$run_dir/server.log") 2>&1"
  fi
}} >"$run_dir/server.sh"
printf '{{"port":%s,"version":"%s"}}' "$port" "$version" >"$run_dir/server.json"
if command -v tmux >/dev/null 2>&1; then
  tmux new-session -d -s "$session" "sh $(quote "$run_dir/server.sh")"
else
  nohup sh "$run_dir/server.sh" </dev/null >/dev/null 2>&1 &
fi
ready=0
if has_http_client; then
  waited=0
  while [ "$waited" -lt 180 ]; do
    if health_ok "$port"; then ready=1; break; fi
    sleep 0.5
    waited=$((waited + 1))
  done
elif command -v node >/dev/null 2>&1; then
  if node -e '
const url = "http://127.0.0.1:" + process.argv[1] + "/health";
const deadline = Date.now() + 90000;
const poll = () => fetch(url).then((r) => {{ if (r.ok) process.exit(0); throw 0; }})
  .catch(() => Date.now() > deadline ? process.exit(1) : setTimeout(poll, 500));
poll();
' "$port"; then ready=1; fi
elif python3_works; then
  if python3 -c '
import sys, time, urllib.request
url = f"http://127.0.0.1:{{sys.argv[1]}}/health"
end = time.time() + 90
while time.time() < end:
    try:
        if urllib.request.urlopen(url, timeout=2).status == 200: sys.exit(0)
    except Exception: pass
    time.sleep(0.5)
sys.exit(1)
' "$port"; then ready=1; fi
fi
if [ "$ready" -eq 1 ]; then
  # Another server may hold a guessed port. Ours ends then, and the answer was not its own.
  if [ "$port_guessed" = true ]; then sleep 1; fi
  server_alive || ready=0
fi
if [ "$ready" -ne 1 ]; then
  echo "The Saint server did not become ready on the remote host:" >&2
  tail -n 40 "$run_dir/server.log" >&2 2>/dev/null || true
  exit 1
fi
in_use() {{
  command -v pgrep >/dev/null 2>&1 || return 0
  pgrep -f -- "$1/dist/index.mjs" >/dev/null 2>&1 || pgrep -f -- "$1/bin/saint-server" >/dev/null 2>&1
}}
for other in "$store"/*; do
  [ -e "$other" ] || continue
  [ "$other" = "$install_dir" ] && continue
  [ -n "$(find "$other" -maxdepth 0 -mmin -1440 2>/dev/null)" ] && continue
  in_use "$other" || rm -rf "$other"
done
for deps_dir in "$deps_store"/*; do
  [ -d "$deps_dir" ] || continue
  linked=false
  for other in "$store"/*; do
    [ "$(readlink "$other/node_modules" 2>/dev/null)" = "../../deps/${{deps_dir##*/}}/node_modules" ] && linked=true
  done
  [ "$linked" = true ] && continue
  [ -n "$(find "$deps_dir" -maxdepth 0 -mmin -60 2>/dev/null)" ] && continue
  rm -rf "$deps_dir"
done
if [ -n "$auto_shared" ] && [ -d "$auto_shared/versions" ]; then
  for other in "$auto_shared"/versions/*; do
    [ -d "$other" ] || continue
    [ "$other" = "$install_dir" ] && continue
    [ "$other" = "$auto_shared/versions/$version" ] && continue
    [ -O "$other" ] || continue
    [ -n "$(find "$other" -maxdepth 0 -mmin -1440 2>/dev/null)" ] && continue
    in_use "$other" || rm -rf "$other"
  done
  for deps_dir in "$auto_shared"/deps/*; do
    [ -d "$deps_dir" ] || continue
    [ -O "$deps_dir" ] || continue
    linked=false
    for other in "$auto_shared"/versions/*; do
      [ "$(readlink "$other/node_modules" 2>/dev/null)" = "../../deps/${{deps_dir##*/}}/node_modules" ] && linked=true
    done
    [ "$linked" = true ] && continue
    [ -n "$(find "$deps_dir" -maxdepth 0 -mmin -60 2>/dev/null)" ] && continue
    rm -rf "$deps_dir"
  done
  for leftover in "$auto_shared"/.tmp-*; do
    [ -d "$leftover" ] || continue
    [ -O "$leftover" ] || continue
    [ -n "$(find "$leftover" -maxdepth 0 -mmin +1440 2>/dev/null)" ] && rm -rf "$leftover"
  done
fi
{scanner_cleanup}
if [ "$root/versions" != "$store" ]; then rm -rf "$root/versions"; fi
report "{{\"kind\":\"started\",\"port\":$port}}"
"#,
        preamble = preamble(t)?,
        probe_js = quote_shell(PROBE_RUNNING_SERVER_JS),
        guard_js = quote_shell(START_GUARD_JS),
        negotiate_query = quote_shell(&negotiate_query),
        token = quote_shell(token),
        auto_preexec_js = quote_shell(
            r#"const fs=require("fs"),path=require("path"),uid=typeof process.getuid==="function"?process.getuid():0;const root=process.argv[1],vdir=process.argv[2],ddir=process.argv[3];for(const p of [root,root+"/versions",root+"/deps"]){let st;try{st=fs.lstatSync(p)}catch{process.exit(1)}if(st.isSymbolicLink()||!st.isDirectory())process.exit(1);if(st.uid!==0&&st.uid!==uid)process.exit(1);const w=(st.mode&0o022)!==0;if(w&&!(st.uid===0&&(st.mode&0o1000)!==0))process.exit(1)}const stack=[vdir,ddir];while(stack.length){const p=stack.pop();let st;try{st=fs.lstatSync(p)}catch{process.exit(1)}if(st.uid!==0&&st.uid!==uid)process.exit(1);if(!st.isSymbolicLink()&&(st.mode&0o022)!==0)process.exit(1);if(st.isDirectory()){for(const e of fs.readdirSync(p))stack.push(path.join(p,e))}}process.exit(0)"#
        ),
        scanner_env = if t.identity.scanners_version.is_some() {
            r#"  if [ -f "$scanner_root/.installed" ] && [ -d "$scanner_dir" ]; then
    echo "export SAINT_SCANNER_DIR=$(quote "$scanner_dir")"
  fi"#
        } else {
            ""
        },
        scanner_cleanup = if t.identity.scanners_version.is_some() {
            r#"for old in "$store_root"/scanners/*; do
  [ -d "$old" ] || continue
  [ "$old" = "$scanner_root" ] && continue
  [ -n "$(find "$old" -maxdepth 0 -mmin +1440 2>/dev/null)" ] && rm -rf "$old"
done"#
        } else {
            ""
        },
    ))
}

/// Stops the server from this install folder; installed files and data stay.
pub fn stop_script(t: &Target) -> Result<String, String> {
    Ok(format!(
        "{}\n{SERVER_ALIVE_FUNCTION}\n{LIFECYCLE_LOCK_FUNCTIONS}\nif [ -d \"$run_dir\" ]; then acquire_lifecycle_lock; fi\n{STOP_SERVER_LINES}\nreport '{{\"kind\":\"stopped\"}}'\n",
        preamble(t)?
    ))
}

fn find_report(stdout: &str, kind: &str) -> Option<serde_json::Value> {
    stdout
        .lines()
        // Login shells may print bytes without a trailing newline (a macOS profile setting
        // the terminal title with `ESC ]0;host BEL`), so the report can start mid-line.
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            line.rfind(REPORT_PREFIX)
                .map(|at| &line[at + REPORT_PREFIX.len()..])
        })
        .filter_map(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .find(|v| v.get("kind").and_then(|k| k.as_str()) == Some(kind))
}

fn as_port(value: Option<&serde_json::Value>) -> Option<u16> {
    value?
        .as_u64()
        .filter(|p| (1..65536).contains(p))
        .map(|p| p as u16)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeServer {
    pub port: u16,
    pub version: String,
    pub token: String,
    pub reachable: Option<bool>,
    pub compatible: Option<bool>,
    /// A turn, terminal or dev server runs there. False when a server is too old to say.
    pub busy: bool,
    pub compatibility_action: Option<String>,
    pub compatibility_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    Started {
        port: u16,
        token: Option<String>,
        version: Option<String>,
        reused: bool,
    },
    Incompatible {
        version: String,
        action: Option<String>,
        message: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub node_version: Option<String>,
    pub tar: bool,
    pub installed: bool,
    pub deps_installed: bool,
    /// `<platform>-<arch>` of the host's `node`, the scanner pack to upload.
    pub platform: Option<String>,
    pub scanners_installed: bool,
    pub server: Option<ProbeServer>,
}

pub fn parse_probe(stdout: &str) -> Option<ProbeReport> {
    let r = find_report(stdout, "probe")?;
    let server = (|| {
        let s = r.get("server")?;
        let info = s.get("info")?;
        Some(ProbeServer {
            port: as_port(info.get("port"))?,
            version: info.get("version")?.as_str()?.to_string(),
            token: s
                .get("token")?
                .as_str()
                .filter(|t| !t.is_empty())?
                .to_string(),
            reachable: s.get("reachable").and_then(|v| v.as_bool()),
            compatible: s.get("compatible").and_then(|v| v.as_bool()),
            busy: r.get("busy").and_then(|v| v.as_bool()).unwrap_or(false),
            compatibility_action: s
                .get("compatibilityAction")
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .map(str::to_string),
            compatibility_message: s
                .get("compatibilityMessage")
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .map(str::to_string),
        })
    })();
    Some(ProbeReport {
        node_version: r
            .get("node")
            .and_then(|n| n.as_str())
            .filter(|n| !n.is_empty())
            .map(str::to_string),
        tar: r.get("tar").and_then(|v| v.as_bool()) == Some(true),
        installed: r.get("installed").and_then(|v| v.as_bool()) == Some(true),
        deps_installed: r.get("deps").and_then(|v| v.as_bool()) == Some(true),
        platform: r
            .get("platform")
            .and_then(|v| v.as_str())
            .filter(|p| !p.is_empty())
            .map(str::to_string),
        scanners_installed: r.get("scanners").and_then(|v| v.as_bool()) == Some(true),
        server,
    })
}

pub fn parse_start_outcome(stdout: &str) -> Option<StartOutcome> {
    if let Some(started) = find_report(stdout, "started") {
        let port = as_port(started.get("port"))?;
        let token = started
            .get("token")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let version = started
            .get("version")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let reused = started.get("reused").and_then(|v| v.as_bool()) == Some(true);
        return Some(StartOutcome::Started {
            port,
            token,
            version,
            reused,
        });
    }
    if let Some(incompatible) = find_report(stdout, "incompatible") {
        let version = incompatible
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let action = incompatible
            .get("action")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let message = incompatible
            .get("message")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        return Some(StartOutcome::Incompatible {
            version,
            action,
            message,
        });
    }
    None
}

#[cfg(test)]
pub fn parse_started_port(stdout: &str) -> Option<u16> {
    match parse_start_outcome(stdout)? {
        StartOutcome::Started { port, .. } => Some(port),
        StartOutcome::Incompatible { .. } => None,
    }
}

pub fn has_report(stdout: &str, kind: &str) -> bool {
    find_report(stdout, kind).is_some()
}

/// The server needs `node:sqlite` `StatementSync.columns()`: 22.16, 23.11 or 24+.
pub fn is_node_supported(version: Option<&str>) -> bool {
    let Some(v) = version else { return false };
    let mut parts = v.trim_start_matches('v').split('.');
    let (Some(Ok(major)), Some(Ok(minor))) = (
        parts.next().map(str::parse::<u32>),
        parts.next().map(str::parse::<u32>),
    ) else {
        return false;
    };
    (major == 22 && minor >= 16) || (major == 23 && minor >= 11) || major >= 24
}

fn split_install_version(v: &str) -> (Vec<Option<u64>>, Option<Vec<String>>) {
    // Drop the `-<12 hex>` bundle hash; only the app version orders installs.
    let core = match v.rsplit_once('-') {
        Some((head, tail)) if is_hex(tail, 12, 12) => head,
        _ => v,
    };
    let (nums, pre) = match core.split_once('-') {
        Some((n, p)) => (n, Some(p.split('.').map(str::to_string).collect())),
        None => (core, None),
    };
    (nums.split('.').map(|n| n.parse().ok()).collect(), pre)
}

/// Orders two install folder names (`<app version>-<12 hex>`); negative when `a` is older.
pub fn compare_install_versions(a: &str, b: &str) -> i64 {
    let (ln, lp) = split_install_version(a);
    let (rn, rp) = split_install_version(b);
    for i in 0..3 {
        let (Some(x), Some(y)) = (
            ln.get(i).copied().unwrap_or(Some(0)),
            rn.get(i).copied().unwrap_or(Some(0)),
        ) else {
            return 0;
        };
        if x != y {
            return x as i64 - y as i64;
        }
    }
    match (lp, rp) {
        (None, None) => 0,
        (Some(_), None) => -1,
        (None, Some(_)) => 1,
        (Some(l), Some(r)) => {
            for i in 0..l.len().max(r.len()) {
                let (Some(x), Some(y)) = (l.get(i), r.get(i)) else {
                    return if l.len() < r.len() { -1 } else { 1 };
                };
                let diff = match (x.parse::<i64>(), y.parse::<i64>()) {
                    (Ok(a), Ok(b)) => a - b,
                    _ => x.cmp(y) as i64,
                };
                if diff != 0 {
                    return diff;
                }
            }
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> InstallIdentity {
        InstallIdentity {
            version: "1.2.3-0123456789ab".into(),
            deps_hash: "7947d66a8643".into(),
            bundle_tree: None,
            deps_trees: Default::default(),
            tree_hash_script: Some("process.exit(0)".into()),
            ws_protocol: Some(WsProtocolIdentity {
                epoch: 1,
                min_revision: 3,
                max_revision: 3,
                required_capabilities: vec![
                    "orchestration.cursor-safe-streams".into(),
                    "rpc.typed-errors".into(),
                ],
            }),
            scanners_version: Some("0123456789ab".into()),
            runtime: None,
            targets: Default::default(),
            release_base_url: None,
        }
    }

    #[test]
    fn download_bundle_script_validates_inputs_and_parses_with_sh() {
        let mut id = identity();
        id.runtime = Some("rust".into());
        id.release_base_url =
            Some("https://github.com/Locotine/saint-hyper-agent/releases/download/v1.5.12".into());
        let t = Target {
            remote_root: ".saint-remote",
            store_root: ".saint-remote",
            identity: &id,
        };
        let sha = "a".repeat(64);
        let script = download_bundle_script(&t, "linux-arm64", Some(&sha)).unwrap();
        assert!(script.contains("saint-server-linux-arm64.tar.gz"));
        #[cfg(unix)]
        {
            let mut child = std::process::Command::new("sh")
                .arg("-n")
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            std::io::Write::write_all(child.stdin.as_mut().unwrap(), script.as_bytes()).unwrap();
            assert!(child.wait().unwrap().success(), "sh -n rejected:\n{script}");
        }
        assert!(download_bundle_script(&t, "bad;platform", None).is_err());
        assert!(download_bundle_script(&t, "linux-x64", Some("not-hex")).is_err());
    }

    #[test]
    fn parse_probe_reads_rust_probe_server_info() {
        let out = r#"SAINT_REMOTE {"kind":"probe","node":"rust","tar":true,"installed":true,"deps":true,"platform":"linux-x64","scanners":true,"server":{"info":{"port":3989,"version":"1.5.12-abc"},"token":"tok123","pid":42,"reachable":true,"compatible":true}}"#;
        let report = parse_probe(out).expect("probe parsed");
        assert!(report.installed);
        assert_eq!(report.platform.as_deref(), Some("linux-x64"));
        let server = report.server.expect("running server parsed");
        assert_eq!(server.port, 3989);
        assert_eq!(server.version, "1.5.12-abc");
        assert_eq!(server.token, "tok123");
        assert_eq!(server.reachable, Some(true));
        assert_eq!(server.compatible, Some(true));
    }

    #[test]
    fn scripts_parse_with_sh() {
        let id = identity();
        let t = Target {
            remote_root: ".saint-remote",
            store_root: ".saint-remote",
            identity: &id,
        };
        for script in [
            probe_script(&t).unwrap(),
            install_script(&t).unwrap(),
            start_script(&t, "abc123", Some("http://localhost:5733")).unwrap(),
            stop_script(&t).unwrap(),
            migrate_root_script(&t).unwrap(),
            scanner_install_script(&t, "linux-x64").unwrap(),
        ] {
            #[cfg(unix)]
            {
                let mut child = std::process::Command::new("sh")
                    .arg("-n")
                    .stdin(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                std::io::Write::write_all(child.stdin.as_mut().unwrap(), script.as_bytes())
                    .unwrap();
                assert!(child.wait().unwrap().success(), "sh -n rejected:\n{script}");
            }
            #[cfg(not(unix))]
            assert!(!script.is_empty());
        }
        assert!(start_script(&t, "bad token", None).is_err());
    }

    #[test]
    fn auto_shared_requires_explicit_opt_in_and_rejects_world_writable_dirs() {
        let mut deps_trees = std::collections::BTreeMap::new();
        deps_trees.insert("linux-x64".to_string(), "a".repeat(64));
        deps_trees.insert("darwin-arm64".to_string(), "b".repeat(64));
        let id = InstallIdentity {
            version: "1.2.3-0123456789ab".into(),
            deps_hash: "7947d66a8643".into(),
            bundle_tree: Some("c".repeat(64)),
            deps_trees,
            tree_hash_script: Some("process.exit(0)".into()),
            ws_protocol: None,
            scanners_version: Some("0123456789ab".into()),
            runtime: None,
            targets: Default::default(),
            release_base_url: None,
        };
        let t = Target {
            remote_root: ".saint-remote",
            store_root: ".saint-remote",
            identity: &id,
        };
        for script in [
            probe_script(&t).unwrap(),
            install_script(&t).unwrap(),
            start_script(&t, "abc123", None).unwrap(),
        ] {
            assert!(
                !script.contains("SAINT_PROVIDERS"),
                "a remote host may run every provider installed on it"
            );
            assert!(
                !script.contains("/var/tmp/saint-remote"),
                "must not fall back to world-writable /var/tmp/saint-remote"
            );
            assert!(
                !script.contains("/Users/Shared/saint-remote"),
                "must not fall back to world-writable /Users/Shared/saint-remote"
            );
            assert!(
                !script.contains("chmod 1777"),
                "must not create world-writable directories"
            );
            #[cfg(unix)]
            {
                let mut child = std::process::Command::new("sh")
                    .arg("-n")
                    .stdin(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                std::io::Write::write_all(child.stdin.as_mut().unwrap(), script.as_bytes())
                    .unwrap();
                assert!(child.wait().unwrap().success(), "sh -n rejected:\n{script}");
            }
            #[cfg(not(unix))]
            assert!(!script.is_empty());
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let scratch = std::env::temp_dir().join(format!(
                "saint-auto-store-test-{}",
                uuid::Uuid::new_v4().simple()
            ));
            let versions = scratch.join("versions");
            let deps = scratch.join("deps");
            std::fs::create_dir_all(&versions).unwrap();
            std::fs::create_dir_all(&deps).unwrap();
            std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o777)).unwrap();
            std::fs::set_permissions(&versions, std::fs::Permissions::from_mode(0o777)).unwrap();
            std::fs::set_permissions(&deps, std::fs::Permissions::from_mode(0o777)).unwrap();

            let script = format!("{}\nauto_store_safe {}\n", preamble(&t).unwrap(), quote_shell(&scratch.to_string_lossy()));
            let out = std::process::Command::new("sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(
                !out.status.success(),
                "auto_store_safe must reject 0777 directory"
            );

            std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&versions, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&deps, std::fs::Permissions::from_mode(0o700)).unwrap();
            let out_ok = std::process::Command::new("sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(
                out_ok.status.success(),
                "auto_store_safe should accept owner-only 0700 directory: {}",
                String::from_utf8_lossy(&out_ok.stderr)
            );
            let _ = std::fs::remove_dir_all(&scratch);
        }
    }

    #[test]
    fn parses_report_after_unterminated_shell_output() {
        let out = "\x1b]0;ADLCsMacStudio.lan\x07SAINT_REMOTE {\"kind\":\"probe\",\"node\":\"v22.23.4\",\"tar\":true,\"installed\":false,\"deps\":true,\"server\":{\"info\":{\"port\":58632,\"version\":\"1.3.2-77bfb758e38d\"},\"token\":\"tok\"}}\r\n";
        let p = parse_probe(out).unwrap();
        assert_eq!(p.node_version.as_deref(), Some("v22.23.4"));
        assert_eq!(p.server.unwrap().port, 58632);
        assert_eq!(
            parse_started_port("]0;host\x07SAINT_REMOTE {\"kind\":\"started\",\"port\":5123}"),
            Some(5123)
        );
    }

    #[test]
    fn parses_reports_and_versions() {
        let out = "banner\nSAINT_REMOTE {\"kind\":\"probe\",\"node\":\"v22.16.0\",\"tar\":true,\"installed\":false,\"deps\":true,\"server\":{\"info\":{\"port\":4001,\"version\":\"1.2.3-0123456789ab\"},\"token\":\"tok\"}}\n";
        let p = parse_probe(out).unwrap();
        assert!(p.tar && !p.installed && p.deps_installed);
        assert_eq!(p.server.unwrap().port, 4001);
        assert_eq!(
            parse_started_port("SAINT_REMOTE {\"kind\":\"started\",\"port\":5123}"),
            Some(5123)
        );
        assert!(is_node_supported(Some("v22.16.0")));
        assert!(!is_node_supported(Some("v22.15.9")));
        assert!(is_node_supported(Some("v24.0.0")));
        assert!(!is_node_supported(None));
        assert!(compare_install_versions("1.2.4-0123456789ab", "1.2.3-ba9876543210") > 0);
        assert_eq!(
            compare_install_versions("1.2.3-0123456789ab", "1.2.3-ba9876543210"),
            0
        );
        assert!(compare_install_versions("1.2.3-beta.1", "1.2.3") < 0);
        assert_eq!(tmux_session_name(".saint-remote"), "saint-remote");
    }

    #[cfg(unix)]
    #[test]
    fn server_alive_matches_long_command_line_under_80_columns() {
        let scratch = std::env::temp_dir().join(format!(
            "saint-server-alive-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&scratch).unwrap();
        // Spawn a sleeping process whose argv exceeds 80 columns before `dist/index.mjs`.
        let mut child = std::process::Command::new("sh")
            .args([
                "-c",
                "sleep 10",
                "--max-old-space-size=1024",
                "--max-semi-space-size=8",
                "/home/very-long-username-for-testing/.saint-remote/versions/1.2.13-518d8ae7d96d/dist/index.mjs",
            ])
            .spawn()
            .unwrap();
        let pid_path = scratch.join("server.pid");
        std::fs::write(&pid_path, format!("{}\n", child.id())).unwrap();
        let script = format!(
            "set -eu\nrun_dir={}\n{SERVER_ALIVE_FUNCTION}\nserver_alive\n",
            quote_shell(&scratch.to_string_lossy())
        );
        let out = std::process::Command::new("sh")
            .args(["-c", &script])
            .env("COLUMNS", "80")
            .output()
            .unwrap();
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            out.status.success(),
            "server_alive must detect dist/index.mjs beyond column 80: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn parses_probe_compatibility_and_start_outcomes() {
        let compat_probe = concat!(
            "SAINT_REMOTE {\"kind\":\"probe\",\"node\":\"v24.0.0\",\"tar\":true,",
            "\"installed\":false,\"deps\":true,\"platform\":\"linux-x64\",\"scanners\":false,",
            "\"server\":{\"info\":{\"port\":38441,\"version\":\"1.3.8-82a066dffbe4\"},",
            "\"token\":\"tok-existing\",\"reachable\":true,\"compatible\":true,",
            "\"compatibilityAction\":null,\"compatibilityMessage\":null}}\n"
        );
        let parsed = parse_probe(compat_probe).unwrap();
        let server = parsed.server.unwrap();
        assert_eq!(server.port, 38441);
        assert_eq!(server.version, "1.3.8-82a066dffbe4");
        assert_eq!(server.token, "tok-existing");
        assert_eq!(server.reachable, Some(true));
        assert_eq!(server.compatible, Some(true));
        assert_eq!(server.compatibility_action, None);

        let incompat_probe = concat!(
            "SAINT_REMOTE {\"kind\":\"probe\",\"node\":\"v24.0.0\",\"tar\":true,",
            "\"installed\":true,\"deps\":true,\"server\":{\"info\":{\"port\":39000,",
            "\"version\":\"1.4.0-abcdef012345\"},\"token\":\"tok-new\",\"reachable\":true,",
            "\"compatible\":false,\"compatibilityAction\":\"update-client\",",
            "\"compatibilityMessage\":\"Protocol mismatch.\"}}\n"
        );
        let incompat = parse_probe(incompat_probe).unwrap().server.unwrap();
        assert_eq!(incompat.compatible, Some(false));
        assert_eq!(incompat.compatibility_action.as_deref(), Some("update-client"));
        assert_eq!(incompat.compatibility_message.as_deref(), Some("Protocol mismatch."));

        assert_eq!(
            parse_start_outcome(
                "SAINT_REMOTE {\"kind\":\"started\",\"port\":38441,\"token\":\"tok-existing\",\"version\":\"1.3.8-82a066dffbe4\",\"reused\":true}\n"
            ),
            Some(StartOutcome::Started {
                port: 38441,
                token: Some("tok-existing".into()),
                version: Some("1.3.8-82a066dffbe4".into()),
                reused: true,
            })
        );
        assert_eq!(
            parse_start_outcome(
                "SAINT_REMOTE {\"kind\":\"incompatible\",\"version\":\"1.4.0-abcdef012345\",\"action\":\"update-client\",\"message\":\"Epoch mismatch\"}\n"
            ),
            Some(StartOutcome::Incompatible {
                version: "1.4.0-abcdef012345".into(),
                action: Some("update-client".into()),
                message: Some("Epoch mismatch".into()),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_and_start_guard_reuse_compatible_server_and_never_kill_newer_incompatible_server() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::process::{Command, Stdio};

        // Skip gracefully on hosts without a Node 22+ binary on PATH.
        let node_ok = Command::new("node")
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .is_some_and(|v| is_node_supported(Some(&v)));
        if !node_ok {
            return;
        }

        // Helper: spin up a minimal loopback HTTP responder returning `status` and `body` for `/ws/negotiate`.
        let spawn_stub_http = |status: &'static str, body: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = std::sync::Arc::clone(&stop);
            listener.set_nonblocking(true).unwrap();
            let handle = std::thread::spawn(move || {
                while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut buf = [0u8; 2048];
                            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                            let _ = stream.read(&mut buf);
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            (port, stop, handle)
        };

        let home = std::env::temp_dir().join(format!(
            "saint-compat-guard-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let run_dir = home.join(".saint-remote/run");
        std::fs::create_dir_all(&run_dir).unwrap();

        // Spawn a dummy process whose argv includes `dist/index.mjs` so `server_alive` returns true.
        let mut fake_server = Command::new("sh")
            .args([
                "-c",
                "sleep 30",
                "node",
                "/tmp/fake/.saint-remote/versions/1.3.8-82a066dffbe4/dist/index.mjs",
            ])
            .spawn()
            .unwrap();
        std::fs::write(run_dir.join("server.pid"), format!("{}\n", fake_server.id())).unwrap();
        std::fs::write(run_dir.join("token"), "existing-server-token").unwrap();

        let id_139 = InstallIdentity {
            version: "1.3.9-a71451ad3b8d".into(),
            deps_hash: "7947d66a8643".into(),
            bundle_tree: None,
            deps_trees: Default::default(),
            tree_hash_script: Some("process.exit(0)".into()),
            ws_protocol: Some(WsProtocolIdentity {
                epoch: 1,
                min_revision: 3,
                max_revision: 3,
                required_capabilities: vec!["orchestration.cursor-safe-streams".into()],
            }),
            scanners_version: None,
            runtime: None,
            targets: Default::default(),
            release_base_url: None,
        };
        let target = Target {
            remote_root: ".saint-remote",
            store_root: ".saint-remote",
            identity: &id_139,
        };

        let run_sh = |script: String| {
            let mut child = Command::new("sh")
                .arg("-s")
                .env("HOME", &home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.as_mut().unwrap().write_all(script.as_bytes()).unwrap();
            drop(child.stdin.take());
            child.wait_with_output().unwrap()
        };

        // 1. Compatible older server (1.3.8 answering 200 on /ws/negotiate):
        //    both probe_script AND start_script_with_policy must reuse it without killing it.
        let (compat_port, stop1, h1) = spawn_stub_http(
            "200 OK",
            r#"{"protocolEpoch":1,"negotiatedRevision":3,"serverBuild":"1.3.8","serverInstanceId":"s1","capabilities":["orchestration.cursor-safe-streams"]}"#,
        );
        std::fs::write(
            run_dir.join("server.json"),
            format!("{{\"port\":{compat_port},\"version\":\"1.3.8-82a066dffbe4\"}}"),
        )
        .unwrap();

        let probe_out = run_sh(probe_script(&target).unwrap());
        assert!(probe_out.status.success(), "{}", String::from_utf8_lossy(&probe_out.stderr));
        let probed = parse_probe(&String::from_utf8_lossy(&probe_out.stdout))
            .unwrap()
            .server
            .unwrap();
        assert_eq!(probed.port, compat_port);
        assert_eq!(probed.reachable, Some(true));
        assert_eq!(probed.compatible, Some(true));

        let start_out = run_sh(
            start_script_with_policy(&target, "brand-new-token", None, true).unwrap(),
        );
        assert!(start_out.status.success(), "{}", String::from_utf8_lossy(&start_out.stderr));
        assert_eq!(
            parse_start_outcome(&String::from_utf8_lossy(&start_out.stdout)),
            Some(StartOutcome::Started {
                port: compat_port,
                token: Some("existing-server-token".into()),
                version: Some("1.3.8-82a066dffbe4".into()),
                reused: true,
            })
        );
        // The existing process and token must be untouched.
        assert!(fake_server.try_wait().unwrap().is_none(), "compatible server must not be killed");
        assert_eq!(std::fs::read_to_string(run_dir.join("token")).unwrap(), "existing-server-token");
        assert!(!run_dir.join(".lifecycle.lock").exists(), "lifecycle lock must be released");
        stop1.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = h1.join();

        // 2. Newer incompatible server (1.4.0 answering 426 update-client):
        //    start_script_with_policy must refuse without killing even when allow_replace=true.
        let (incompat_port, stop2, h2) = spawn_stub_http(
            "426 Upgrade Required",
            r#"{"code":"WS_PROTOCOL_INCOMPATIBLE","action":"update-client","message":"Epoch 2 required"}"#,
        );
        std::fs::write(
            run_dir.join("server.json"),
            format!("{{\"port\":{incompat_port},\"version\":\"1.4.0-fedcba987654\"}}"),
        )
        .unwrap();

        let start_out2 = run_sh(
            start_script_with_policy(&target, "brand-new-token-2", None, true).unwrap(),
        );
        assert!(start_out2.status.success(), "{}", String::from_utf8_lossy(&start_out2.stderr));
        assert_eq!(
            parse_start_outcome(&String::from_utf8_lossy(&start_out2.stdout)),
            Some(StartOutcome::Incompatible {
                version: "1.4.0-fedcba987654".into(),
                action: Some("update-client".into()),
                message: Some("Epoch 2 required".into()),
            })
        );
        assert!(fake_server.try_wait().unwrap().is_none(), "newer incompatible server must not be killed");
        assert!(!run_dir.join(".lifecycle.lock").exists(), "lifecycle lock must be released");
        stop2.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = h2.join();

        let _ = fake_server.kill();
        let _ = fake_server.wait();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn probe_waits_for_active_lifecycle_lock_and_cleans_stale_dead_pid_lock() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let home = std::env::temp_dir().join(format!(
            "saint-lock-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let run_dir = home.join(".saint-remote/run");
        let lock_dir = run_dir.join(".lifecycle.lock");
        std::fs::create_dir_all(&lock_dir).unwrap();
        // Record a dead PID (spawn + reap a quick `true` process) to verify immediate stale cleanup.
        let mut short = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        let dead_pid = short.id();
        let _ = short.wait();
        std::fs::write(lock_dir.join("pid"), format!("{dead_pid}\n")).unwrap();

        let id = identity();
        let t = Target {
            remote_root: ".saint-remote",
            store_root: ".saint-remote",
            identity: &id,
        };
        let script = probe_script(&t).unwrap();
        let mut child = Command::new("sh")
            .arg("-s")
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(parse_probe(&String::from_utf8_lossy(&out.stdout)).is_some());
        assert!(!lock_dir.exists(), "stale dead-PID lock must be cleaned by probe");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    fn find_program(name: &str) -> Option<std::path::PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    }

    /// A host with only a few tools. It runs the start script with a stand-in server, whose
    /// port this test answers.
    #[cfg(unix)]
    struct BareHost {
        home: std::path::PathBuf,
        id: InstallIdentity,
    }

    #[cfg(unix)]
    impl BareHost {
        const BASE_TOOLS: &'static str = "cat chmod find head id ls mkdir nohup od ps readlink \
                                          rm rmdir sed sh sleep tail tr uname";

        /// `None` when this machine lacks the HTTP client.
        fn new(http_client: &str, server: &str) -> Option<Self> {
            find_program(http_client)?;
            let home = std::env::temp_dir()
                .join(format!("saint-bare-host-{}", uuid::Uuid::new_v4().simple()));
            let mut id = identity();
            id.runtime = Some("rust".into());
            id.scanners_version = None;
            let host = Self { home, id };
            std::fs::create_dir_all(host.tools()).unwrap();
            for tool in Self::BASE_TOOLS.split_whitespace().chain([http_client]) {
                let path = find_program(tool).unwrap_or_else(|| panic!("{tool} is missing"));
                std::os::unix::fs::symlink(path, host.tools().join(tool)).unwrap();
            }
            let install = host
                .home
                .join(".saint-remote/versions")
                .join(&host.id.version);
            std::fs::create_dir_all(install.join("bin")).unwrap();
            std::fs::write(install.join(".installed"), "").unwrap();
            Self::write_program(&install.join("bin/saint-server"), server);
            Some(host)
        }

        fn tools(&self) -> std::path::PathBuf {
            self.home.join("test-tools")
        }

        fn run_dir(&self) -> std::path::PathBuf {
            self.home.join(".saint-remote/run")
        }

        fn write_program(path: &std::path::Path, body: &str) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn run(&self, shell: &[&str], script: &str) -> std::process::Output {
            use std::process::{Command, Stdio};
            // The preamble adds these folders of the real machine to PATH.
            let real_dirs = "/opt/homebrew/bin /opt/homebrew/sbin /usr/local/bin /usr/sbin ";
            assert!(script.contains(real_dirs));
            let mut child = Command::new(find_program(shell[0]).unwrap())
                .args(&shell[1..])
                .arg("-s")
                .env_clear()
                .env("HOME", &self.home)
                .env("PATH", self.tools())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            std::io::Write::write_all(&mut stdin, script.replace(real_dirs, "").as_bytes())
                .unwrap();
            drop(stdin);
            child.wait_with_output().unwrap()
        }

        /// Runs the start script while this test answers `/health` on the port it picked.
        fn start(&self, shell: &[&str]) -> std::process::Output {
            use std::io::{Read, Write};
            use std::sync::atomic::{AtomicBool, Ordering};
            let target = Target {
                remote_root: ".saint-remote",
                store_root: ".saint-remote",
                identity: &self.id,
            };
            let script = start_script(&target, "tok123", None).unwrap();
            let server_json = self.run_dir().join("server.json");
            let listen = || {
                let json: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&server_json).ok()?).ok()?;
                let port = as_port(json.get("port"))?;
                let listener = std::net::TcpListener::bind(("127.0.0.1", port)).ok()?;
                listener.set_nonblocking(true).ok()?;
                Some(listener)
            };
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let mut listener = None;
                    while !done.load(Ordering::Relaxed) {
                        listener = listener.or_else(listen);
                        if let Some(Ok((mut stream, _))) = listener.as_ref().map(|l| l.accept()) {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.read(&mut [0u8; 2048]);
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            );
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                });
                let out = self.run(shell, &script);
                done.store(true, Ordering::Relaxed);
                out
            })
        }

        fn assert_starts(&self, shell: &[&str]) {
            let out = self.start(shell);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{shell:?}: {stderr}");
            let port = parse_started_port(&String::from_utf8_lossy(&out.stdout));
            assert!(
                port.is_some_and(|port| (20000..32000).contains(&port)),
                "{shell:?} reported {port:?}: {stderr}"
            );
        }
    }

    #[cfg(unix)]
    impl Drop for BareHost {
        fn drop(&mut self) {
            let pid = std::fs::read_to_string(self.run_dir().join("server.pid"));
            if let Some(pid) = pid.ok().and_then(|pid| pid.trim().parse().ok()) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    #[cfg(unix)]
    const RUNNING_SERVER: &str = "while :; do sleep 1; done";

    /// The probe asks a running server whether it has work, with the tools a plain host has.
    #[cfg(unix)]
    #[test]
    fn health_body_reads_a_server_with_curl_wget_or_python() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 1024]);
                let body = r#"{"status":"ok","busy":true}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        for tool in ["curl", "wget", "python3"] {
            if find_program(tool).is_none() {
                continue;
            }
            // Hides the tools before it in the order `health_body` tries them.
            let script = format!(
                "{PYTHON3_WORKS_FUNCTION}\n{HEALTH_BODY_FUNCTION}\ncommand() {{ case \"$2\" in curl|wget) [ \"$2\" = {tool} ];; *) builtin command \"$@\";; esac; }}\nhealth_body {port}"
            );
            let out = std::process::Command::new("bash").args(["-c", &script]).output().unwrap();
            let body = String::from_utf8_lossy(&out.stdout);
            assert!(body.contains(r#""busy":true"#), "{tool}: {out:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn start_script_works_with_a_python3_stub_that_only_fails() {
        let Some(host) = BareHost::new("curl", RUNNING_SERVER) else {
            return;
        };
        let stub = "echo 'xcode-select: note: No developer tools were found' >&2; exit 1";
        BareHost::write_program(&host.tools().join("python3"), stub);
        host.assert_starts(&["sh"]);
    }

    #[cfg(unix)]
    #[test]
    fn start_script_works_with_only_curl_in_every_shell() {
        for shell in [
            &["sh"][..],
            &["bash"],
            &["bash", "--posix"],
            &["zsh", "--emulate", "sh"],
        ] {
            if find_program(shell[0]).is_none() {
                continue;
            }
            let Some(host) = BareHost::new("curl", RUNNING_SERVER) else {
                return;
            };
            host.assert_starts(shell);
        }
    }

    #[cfg(unix)]
    #[test]
    fn start_script_works_with_only_wget() {
        let Some(host) = BareHost::new("wget", RUNNING_SERVER) else {
            return;
        };
        host.assert_starts(&["sh"]);
    }

    #[cfg(unix)]
    #[test]
    fn start_script_does_not_take_another_server_on_the_port_for_its_own() {
        let bind_error = "echo 'bind tcp listener: Address already in use'; exit 1";
        let Some(host) = BareHost::new("curl", bind_error) else {
            return;
        };
        let out = host.start(&["sh"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{stderr}");
        assert_eq!(
            parse_started_port(&String::from_utf8_lossy(&out.stdout)),
            None
        );
        assert!(stderr.contains("Address already in use"), "{stderr}");
    }

    /// Runs probe → upload → install → start → stop against this machine with a scratch `$HOME`
    /// (no ssh). Needs `bun run build:remote-install` and Node 22.16+:
    /// `cargo test local_install_round_trip -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn local_install_round_trip() {
        use std::process::{Command, Stdio};
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/remote-install");
        let id: InstallIdentity =
            serde_json::from_str(&std::fs::read_to_string(dir.join("identity.json")).unwrap())
                .unwrap();
        let home = std::env::temp_dir().join(format!("saint-remote-test-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let t = Target {
            remote_root: ".saint-test-remote",
            store_root: ".saint-test-remote",
            identity: &id,
        };
        let run = |cmd: &str, input: Vec<u8>| {
            let mut child = Command::new("sh")
                .args(["-c", cmd])
                .env("HOME", &home)
                .env("SAINT_REMOTE_AUTO_STORE", home.join("auto"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &input));
            let out = child.wait_with_output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let probe = parse_probe(&run("sh -s", probe_script(&t).unwrap().into_bytes())).unwrap();
        assert!(!probe.installed && probe.server.is_none(), "{probe:?}");
        let bundle_file = id
            .targets
            .values()
            .next()
            .map(|a| a.file.as_str())
            .unwrap_or("bundle.tar.gz");
        run(
            &upload_command(&t),
            std::fs::read(dir.join(bundle_file)).unwrap(),
        );
        run(
            &deps_upload_command(&t),
            std::fs::read(dir.join("deps.tar.gz")).unwrap(),
        );
        assert!(has_report(
            &run("sh -s", install_script(&t).unwrap().into_bytes()),
            "installed"
        ));
        let port = parse_started_port(&run(
            "sh -s",
            start_script(&t, "tok123", None).unwrap().into_bytes(),
        ));
        println!("started on {port:?}");
        let probe = parse_probe(&run("sh -s", probe_script(&t).unwrap().into_bytes())).unwrap();
        assert!(probe.installed, "{probe:?}");
        assert_eq!(probe.server.as_ref().map(|s| s.port), port);
        assert!(has_report(
            &run("sh -s", stop_script(&t).unwrap().into_bytes()),
            "stopped"
        ));
        let _ = std::fs::remove_dir_all(&home);
    }
}
