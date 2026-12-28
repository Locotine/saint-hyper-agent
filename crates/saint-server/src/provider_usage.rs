//! Live provider usage & quota fetchers powering the Usage Ring and Settings → Usage.
//!
//! Full native Rust port of `apps/server/src/providerUsage/*`:
//! - Claude Code (asked through the user's own `claude`, never with its token + local JSONL token totals)
//! - Antigravity (`agy usage`, only when the user presses Refresh + local JSONL token totals)
//! - Codex (`chatgpt.com/backend-api/wham/usage` + rotating OAuth refresh + `codex app-server` reset credits + local session JSONL token totals)
//! - Per-instance 5-minute TTL caching (Claude: 15 minutes, one account at a time) + single-flight / non-blocking concurrent batch fetching.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use chrono::{DateTime, TimeZone, Utc};
use futures_util::future::join_all;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use tokio::sync::Mutex;

use crate::{
    rpc::{orchestration::claude_login, server_and_provider::load_settings},
    rpc_ws::RpcError,
    AppState,
};

const CACHE_TTL_OK: Duration = Duration::from_secs(5 * 60);
const CACHE_TTL_DEGRADED: Duration = Duration::from_secs(60);
const LOCAL_ARCHIVE_CACHE_TTL: Duration = Duration::from_secs(30);
/// Asking about a Claude account starts `claude`, which asks Anthropic, so it happens rarely.
const CLAUDE_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
/// Refresh does not start the CLI of a Claude or Antigravity account again within this time.
const CLI_MIN_INTERVAL: Duration = Duration::from_secs(60);
/// How long the last values of a Claude account stand in while it cannot be asked.
const CLAUDE_KEEP_LAST: chrono::Duration = chrono::Duration::hours(1);
/// How long a Claude session may take to report usage.
const CLAUDE_SESSION_TIMEOUT: Duration = Duration::from_secs(20);
const HTTP_TIMEOUT: Duration = Duration::from_secs(12);
/// How long what the user last read about an Antigravity account stays shown.
const AGY_KEEP: Duration = Duration::from_secs(5 * 60 * 60);

const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// The first `agy` with the `usage` command. An older one could take it for a prompt.
const MINIMUM_AGY_USAGE: &str = "1.5.22";
const AGY_USAGE_SOURCE: &str = "agy-usage";

#[derive(Clone)]
struct CachedSnapshot {
    snapshot: Option<Value>,
    fetched_at: Instant,
    ttl: Duration,
    credentials: Vec<CredentialStamp>,
}

// Invalidation detaches the slot, so an older in-flight request cannot
// repopulate a new account's cache. Never hold the map lock during I/O.
type SnapshotCache = Mutex<HashMap<String, Arc<Mutex<Option<CachedSnapshot>>>>>;

async fn snapshot_slot(cache: &SnapshotCache, key: String) -> Arc<Mutex<Option<CachedSnapshot>>> {
    cache.lock().await.entry(key).or_default().clone()
}

#[derive(Default)]
pub struct ProviderUsageRuntime {
    cache: SnapshotCache,
    local_archive_cache: SnapshotCache,
    /// Claude accounts are asked one after another.
    claude_turn: Mutex<()>,
    /// Account to the login files of a login a session could not renew: asking again only starts
    /// another process that fails, until they change.
    claude_expired_logins: Mutex<HashMap<String, Vec<CredentialStamp>>>,
}

impl ProviderUsageRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn invalidate_all(&self) {
        self.cache.lock().await.clear();
        self.local_archive_cache.lock().await.clear();
    }

    pub async fn invalidate_provider(&self, provider: &str) {
        let prefix = format!("{provider}:");
        self.cache
            .lock()
            .await
            .retain(|k, _| !k.starts_with(&prefix));
        self.local_archive_cache
            .lock()
            .await
            .retain(|k, _| !k.starts_with(&prefix));
    }
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn clamp_percent(v: Option<f64>) -> Option<f64> {
    let n = v?;
    if !n.is_finite() {
        return None;
    }
    Some(n.clamp(0.0, 100.0))
}

fn title_case(s: &str) -> String {
    s.split(['_', '-', ' '])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!(
                    "{}{}",
                    first.to_uppercase(),
                    chars.as_str().to_ascii_lowercase()
                ),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_usd(amount: f64) -> String {
    format!("${amount:.2}")
}

fn format_tokens(count: u64) -> String {
    if count >= 1_000_000_000 {
        format!("{:.1}B tokens", count as f64 / 1_000_000_000.0)
    } else if count >= 1_000_000 {
        format!("{:.1}M tokens", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}K tokens", count as f64 / 1_000.0)
    } else {
        format!("{count} tokens")
    }
}

fn iso_from_str(val: Option<&Value>) -> Option<String> {
    let raw = val?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(raw).ok().map(|dt| {
        dt.with_timezone(&Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    })
}

fn iso_from_unix_seconds(secs: f64) -> Option<String> {
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    let dt = Utc.timestamp_opt(secs as i64, 0).single()?;
    Some(dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn fingerprint(secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(secret.as_bytes());
    hex::encode(hasher.finalize())[..16].to_string()
}

fn expand_tilde(raw: &str, home_dir: &Path) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        home_dir.join(rest)
    } else {
        PathBuf::from(raw)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot(
    provider: &str,
    instance_id: Option<&str>,
    status: &str,
    source: &str,
    limits: Vec<Value>,
    usage_lines: Vec<Value>,
    plan_name: Option<String>,
    detail: Option<String>,
    reset_credits: Option<Value>,
    stale: bool,
) -> Value {
    let mut obj = json!({
        "provider": provider,
        "updatedAt": now_iso(),
        "limits": limits,
        "usageLines": usage_lines,
        "source": source,
        "status": status,
    });
    if let Some(inst) = instance_id.filter(|s| !s.trim().is_empty()) {
        obj["instanceId"] = Value::String(inst.to_string());
    }
    if let Some(plan) = plan_name.filter(|s| !s.trim().is_empty()) {
        obj["planName"] = Value::String(plan);
    }
    if let Some(det) = detail.filter(|s| !s.trim().is_empty()) {
        obj["detail"] = Value::String(det);
    }
    if let Some(rc) = reset_credits {
        obj["resetCredits"] = rc;
    }
    if stale {
        obj["stale"] = Value::Bool(true);
    }
    obj
}

fn usage_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

// ---------------------------------------------------------------------------
// Public entry points for RPC handlers
// ---------------------------------------------------------------------------

struct UsageTarget {
    provider: String,
    instance_id: String,
    home_path: Option<String>,
    env_overrides: HashMap<String, String>,
}

/// Where the account keeps its sign-in, when that is not where the CLI looks by itself.
fn account_home(state: &AppState, settings: &Value, provider: &str, id: &str) -> Option<PathBuf> {
    use crate::provider_accounts::{claude_config_dir, codex_home, environment_value};
    let config = &state.config;
    match provider {
        "claudeAgent" => claude_config_dir(config, settings, id),
        // An account that cannot run has no sign-in; it must not show the default one's.
        "codex" => codex_home(config, settings, id)
            .unwrap_or_else(|_| Some(config.state_dir.join("no-such-account"))),
        "antigravity" => environment_value(config, settings, id, "HOME")
            .map(|home| Path::new(&home).join(".gemini")),
        _ => environment_value(config, settings, id, "XDG_DATA_HOME")
            .map(|data| Path::new(&data).join("opencode")),
    }
}

const CLAUDE_USAGE_SOURCE: &str = "claude-code-cli";
const CLAUDE_USAGE_NEEDS_AUTH_DETAIL: &str = "No Claude usage credentials were found. A token supplied by a wrapper may support chats without access to usage. Sign in with `claude auth login` for this account to enable usage.";

fn resolve_usage_targets(state: &AppState, filter_provider: Option<&str>) -> Vec<UsageTarget> {
    let settings = load_settings(state);
    let account_env = |id: &str| -> HashMap<String, String> {
        crate::provider_accounts::environment(&state.config, &settings, id)
            .into_iter()
            .collect()
    };
    let account_home = |provider: &str, id: &str| {
        account_home(state, &settings, provider, id).map(|dir| dir.to_string_lossy().into_owned())
    };
    let providers_obj = settings.get("providers").and_then(Value::as_object);
    let instances_obj = settings.get("providerInstances").and_then(Value::as_object);
    let env_allow = std::env::var("SAINT_PROVIDERS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        });

    let supported = ["codex", "claudeAgent", "antigravity", "opencode"];
    let mut targets = Vec::new();
    let mut seen_instances = std::collections::HashSet::new();

    for key in supported {
        if let Some(filter) = filter_provider {
            if filter != key {
                continue;
            }
        }
        if let Some(ref allow) = env_allow {
            if !allow.iter().any(|a| a == key) {
                continue;
            }
        }
        let cfg = providers_obj.and_then(|m| m.get(key));
        let inst_override = instances_obj.and_then(|m| m.get(key));
        let enabled = inst_override
            .and_then(|v| v.get("enabled"))
            .and_then(Value::as_bool)
            .or_else(|| cfg.and_then(|v| v.get("enabled")).and_then(Value::as_bool))
            .unwrap_or(true);
        if !enabled {
            continue;
        }
        let home_path = account_home(key, key);
        let env_overrides = account_env(key);
        // Every enabled provider with a usage fetcher gets a row, as in TS: fetchers report
        // `needs-auth` when credentials are missing, whether or not the CLI is on PATH.
        targets.push(UsageTarget {
            provider: key.to_string(),
            instance_id: key.to_string(),
            home_path,
            env_overrides,
        });
        seen_instances.insert(key.to_string());
    }

    // Multi-account Codex profiles (`providers.codex.accounts[]`)
    if seen_instances.contains("codex") {
        if let Some(accounts) = settings
            .pointer("/providers/codex/accounts")
            .and_then(Value::as_array)
        {
            for acc in accounts {
                if acc.get("enabled").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                let Some(acc_id) = acc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if !seen_instances.insert(acc_id.to_string()) {
                    continue;
                }
                let instance = crate::provider_instances::codex_account_instance_id(acc_id);
                targets.push(UsageTarget {
                    provider: "codex".to_string(),
                    instance_id: acc_id.to_string(),
                    home_path: account_home("codex", &instance),
                    env_overrides: account_env(&instance),
                });
            }
        }
    }

    if let Some(instances) = instances_obj {
        let mut keys: Vec<&String> = instances.keys().collect();
        keys.sort();
        for inst_id in keys {
            if seen_instances.contains(inst_id) {
                continue;
            }
            let inst = &instances[inst_id];
            if inst.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(driver) = inst.get("driver").and_then(Value::as_str) else {
                continue;
            };
            if let Some(filter) = filter_provider {
                if filter != driver {
                    continue;
                }
            }
            if !supported.contains(&driver)
                || env_allow
                    .as_ref()
                    .is_some_and(|allow| !allow.iter().any(|p| p == driver))
            {
                continue;
            }
            targets.push(UsageTarget {
                provider: driver.to_string(),
                instance_id: inst_id.clone(),
                home_path: account_home(driver, inst_id),
                env_overrides: account_env(inst_id),
            });
        }
    }

    if settings["claudeUsageChecksEnabled"] == false {
        targets.retain(|target| target.provider != "claudeAgent");
    }
    targets
}

pub async fn list_provider_usage(
    state: Arc<AppState>,
    force_refresh: bool,
    filter_provider: Option<String>,
) -> Vec<Value> {
    let targets = resolve_usage_targets(&state, filter_provider.as_deref());
    let futs = targets.into_iter().map(|target| {
        // On its own task: a caller that stops waiting must not stop a `claude` that is renewing
        // its login, and the answer still reaches the cache.
        tokio::spawn(fetch_target_usage_cached(
            state.clone(),
            target,
            force_refresh,
        ))
    });
    let rows = join_all(futs).await;
    rows.into_iter()
        .filter_map(|row| row.ok().flatten())
        .collect()
}

/// Local-archive-only provider usage snapshot (30s TTL, zero network I/O).
/// Matches `apps/server/src/providerUsageSnapshot.ts` for `server.getProviderUsageSnapshot`.
pub async fn get_provider_usage_snapshot(
    state: Arc<AppState>,
    provider: &str,
    home_path: Option<String>,
) -> Option<Value> {
    let source = match provider {
        "claudeAgent" => "claude-project-transcripts",
        "codex" => "codex-session-archive",
        "antigravity" => "antigravity-brain-transcripts",
        _ => return None,
    };
    let cache_key = format!("{provider}:{}", home_path.as_deref().unwrap_or(""));
    let slot = snapshot_slot(&state.provider_usage.local_archive_cache, cache_key).await;
    let mut cached = slot.lock().await;
    if let Some(entry) = cached
        .as_ref()
        .filter(|entry| entry.fetched_at.elapsed() < entry.ttl)
    {
        return entry.snapshot.clone();
    }

    let home_dir = state.config.home_dir.clone();
    let provider_owned = provider.to_string();
    let home_override = home_path;
    let (lines, latest, limits) = tokio::task::spawn_blocking(move || {
        let (lines, latest) = match provider_owned.as_str() {
            "claudeAgent" => {
                let dir = home_override
                    .as_deref()
                    .map(|h| expand_tilde(h, &home_dir))
                    .unwrap_or_else(|| home_dir.join(".claude"));
                scan_claude_local_usage_lines(&dir)
            }
            "codex" => {
                let dir = home_override
                    .as_deref()
                    .map(|h| expand_tilde(h, &home_dir))
                    .unwrap_or_else(|| home_dir.join(".codex"));
                return scan_codex_local_usage_lines(&dir);
            }
            "antigravity" => {
                let dir = home_override
                    .as_deref()
                    .map(|h| expand_tilde(h, &home_dir))
                    .unwrap_or_else(|| home_dir.join(".gemini"));
                scan_antigravity_local_usage_lines(&dir)
            }
            _ => unreachable!(),
        };
        (
            lines,
            latest
                .and_then(DateTime::from_timestamp_millis)
                .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            Vec::new(),
        )
    })
    .await
    .ok()?;
    let snapshot = latest.map(|updated_at| json!({
        "provider":provider,"source":source,"updatedAt":updated_at,"usageLines":lines,"limits":limits
    }));
    *cached = Some(CachedSnapshot {
        snapshot: snapshot.clone(),
        fetched_at: Instant::now(),
        ttl: LOCAL_ARCHIVE_CACHE_TTL,
        credentials: Vec::new(),
    });
    snapshot
}

// Detect replacement of file-backed accounts within the live quota TTL.
// Inspect metadata only; never retain file contents in the cache.
#[derive(Clone, PartialEq, Eq)]
struct CredentialStamp {
    path: PathBuf,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    inode: u64,
}

impl CachedSnapshot {
    fn can_reuse(
        &self,
        credentials: Option<&[CredentialStamp]>,
        requested_at: Instant,
        force_refresh: bool,
    ) -> bool {
        credentials == Some(self.credentials.as_slice())
            && (self.fetched_at >= requested_at
                || (!force_refresh && self.fetched_at.elapsed() < self.ttl))
    }
}

async fn credential_stamps(paths: Vec<PathBuf>) -> std::io::Result<Vec<CredentialStamp>> {
    let mut stamps = Vec::new();
    for path in paths {
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        stamps.push(CredentialStamp {
            path,
            modified: meta.modified().ok(),
            created: meta.created().ok(),
            len: meta.len(),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(&meta),
        });
    }
    Ok(stamps)
}

async fn fetch_target_usage_cached(
    state: Arc<AppState>,
    target: UsageTarget,
    force_refresh: bool,
) -> Option<Value> {
    let env_fp = if target.env_overrides.is_empty() {
        String::new()
    } else {
        let mut pairs: Vec<String> = target
            .env_overrides
            .iter()
            .map(|(k, v)| format!("{k}={}", fingerprint(v)))
            .collect();
        pairs.sort();
        fingerprint(&pairs.join(";"))
    };
    let cache_key = format!(
        "{}:{}:{}:{}",
        target.provider,
        target.instance_id,
        target.home_path.as_deref().unwrap_or(""),
        env_fp
    );
    let requested_at = Instant::now();
    let slot = snapshot_slot(&state.provider_usage.cache, cache_key).await;
    let mut cached = slot.lock().await;
    if target.provider == "antigravity" {
        return Some(antigravity_usage(&state, &target, force_refresh, &mut cached).await);
    }
    let home = &state.config.home_dir;
    let paths = match target.provider.as_str() {
        "codex" => codex_credential_paths(home, target.home_path.as_deref()),
        "claudeAgent" => claude_credential_paths(home, target.home_path.as_deref()),
        _ => Vec::new(),
    };
    let credentials = credential_stamps(paths).await.ok();
    let is_claude = target.provider == "claudeAgent";
    if let Some(entry) = cached.as_ref() {
        let force_refresh =
            force_refresh && !(is_claude && entry.fetched_at.elapsed() < CLI_MIN_INTERVAL);
        if entry.can_reuse(credentials.as_deref(), requested_at, force_refresh) {
            return entry.snapshot.clone();
        }
    }

    let mut snapshot = match target.provider.as_str() {
        "claudeAgent" => fetch_claude_usage(&state, &target).await,
        "codex" => fetch_codex_usage(&state, &target).await,
        "opencode" => fetch_opencode_usage(&state, &target).await,
        other => build_snapshot(
            other,
            Some(&target.instance_id),
            "unsupported",
            "live-usage",
            Vec::new(),
            Vec::new(),
            None,
            Some(format!("Live usage is not supported for {other}.")),
            None,
            false,
        ),
    };

    if is_claude && snapshot["status"] == "error" {
        let same_login = |entry: &&CachedSnapshot| credentials.as_ref() == Some(&entry.credentials);
        let last = cached.as_ref().filter(same_login);
        if let Some(last) = last.and_then(|entry| last_claude_values(entry.snapshot.as_ref()?)) {
            snapshot = last;
        }
    }

    let status = snapshot["status"].as_str().unwrap_or("ok");
    let stale = snapshot["stale"].as_bool().unwrap_or(false);
    let ttl = if is_claude {
        if status == "ok" && !stale {
            CLAUDE_CACHE_TTL
        } else {
            CACHE_TTL_OK
        }
    } else if stale {
        Duration::from_secs(0)
    } else if status == "error" {
        CACHE_TTL_DEGRADED
    } else {
        CACHE_TTL_OK
    };

    *cached = credentials.map(|credentials| CachedSnapshot {
        credentials,
        snapshot: Some(snapshot.clone()),
        fetched_at: Instant::now(),
        ttl,
    });

    Some(snapshot)
}

// ---------------------------------------------------------------------------
// 1. Claude Code live usage (the user's own `claude`)
// ---------------------------------------------------------------------------

/// The values of an account that could be read before but not now, marked as old.
fn last_claude_values(snapshot: &Value) -> Option<Value> {
    let read_at = DateTime::parse_from_rfc3339(snapshot["updatedAt"].as_str()?).ok()?;
    let recent = Utc::now().signed_duration_since(read_at) < CLAUDE_KEEP_LAST;
    if snapshot["status"] != "ok" || !recent {
        return None;
    }
    let mut last = snapshot.clone();
    last["stale"] = json!(true);
    last["detail"] = json!("Claude Code could not report usage. These are your last values.");
    Some(last)
}

async fn read_macos_keychain_json(service: &str) -> Option<Value> {
    #[cfg(target_os = "macos")]
    {
        let out = tokio::time::timeout(
            Duration::from_secs(4),
            Command::new("security")
                .args(["find-generic-password", "-s", service, "-w"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        if !out.status.success() {
            return None;
        }
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if raw.is_empty() {
            return None;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            return Some(v);
        }
        // macOS `security -w` hex-encodes blobs containing non-ASCII or newlines.
        if let Ok(bytes) = hex::decode(&raw) {
            if let Ok(text) = String::from_utf8(bytes) {
                if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
                    return Some(v);
                }
            }
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = service;
        None
    }
}

fn claude_credential_paths(home_dir: &Path, custom_home: Option<&str>) -> Vec<PathBuf> {
    // Another account's sign-in would show another account's usage.
    let own = custom_home.map(str::trim).filter(|s| !s.is_empty());
    if let Some(h) = own {
        return vec![expand_tilde(h, home_dir).join(".credentials.json")];
    }
    let mut paths = Vec::new();
    if let Ok(dir) = std::env::var("CLAUDE_SECURESTORAGE_CONFIG_DIR") {
        let dir_path = if dir.trim().is_empty() {
            home_dir.join(".claude")
        } else {
            expand_tilde(dir.trim(), home_dir)
        };
        paths.push(dir_path.join(".credentials.json"));
    }
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            paths.push(expand_tilde(dir.trim(), home_dir).join(".credentials.json"));
        }
    }
    paths.push(home_dir.join(".claude/.credentials.json"));

    paths
}

fn parse_claude_usage_response(
    json_body: &Value,
    plan_name: Option<String>,
    instance_id: &str,
    local_lines: Vec<Value>,
) -> Value {
    let mut limits = Vec::new();
    let mut usage_lines = Vec::new();

    let mut push_limit =
        |label: &str, percent: Option<f64>, resets_at_val: Option<&Value>, window_mins: i64| {
            let used = clamp_percent(percent);
            let resets_at = iso_from_str(resets_at_val);
            if used.is_none() && resets_at.is_none() {
                return;
            }
            let mut row = json!({
                "window": label,
                "windowDurationMins": window_mins,
            });
            if let Some(u) = used {
                row["usedPercent"] = json!(u);
            }
            if let Some(r) = resets_at {
                row["resetsAt"] = Value::String(r);
            }
            limits.push(row);
        };

    if let Some(w) = json_body.get("five_hour").and_then(Value::as_object) {
        push_limit(
            "5h",
            w.get("utilization").and_then(Value::as_f64),
            w.get("resets_at"),
            300,
        );
    }
    if let Some(w) = json_body.get("seven_day").and_then(Value::as_object) {
        push_limit(
            "Weekly",
            w.get("utilization").and_then(Value::as_f64),
            w.get("resets_at"),
            10_080,
        );
    }

    // Per-model weekly windows: newer `limits[]` with `kind == "weekly_scoped"`, fallback to legacy keys.
    let mut scoped_labels = std::collections::HashSet::new();
    if let Some(arr) = json_body.get("limits").and_then(Value::as_array) {
        for entry in arr {
            if entry.get("kind").and_then(Value::as_str) != Some("weekly_scoped") {
                continue;
            }
            let Some(label) = entry
                .pointer("/scope/model/display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if scoped_labels.insert(label.to_string()) {
                push_limit(
                    label,
                    entry.get("percent").and_then(Value::as_f64),
                    entry.get("resets_at"),
                    10_080,
                );
            }
        }
    }
    for (label, key) in [
        ("Fable", "seven_day_fable"),
        ("Sonnet", "seven_day_sonnet"),
        ("Opus", "seven_day_opus"),
    ] {
        if !scoped_labels.contains(label) {
            if let Some(w) = json_body.get(key).and_then(Value::as_object) {
                push_limit(
                    label,
                    w.get("utilization").and_then(Value::as_f64),
                    w.get("resets_at"),
                    10_080,
                );
            }
        }
    }

    if let Some(extra) = json_body.get("extra_usage").and_then(Value::as_object) {
        if extra.get("is_enabled").and_then(Value::as_bool) != Some(false) {
            if let Some(used_credits) = extra.get("used_credits").and_then(Value::as_f64) {
                let used_usd = format_usd(used_credits / 100.0);
                let val_str = match extra
                    .get("monthly_limit")
                    .and_then(Value::as_f64)
                    .filter(|&m| m > 0.0)
                {
                    Some(monthly) => format!("{used_usd} of {}", format_usd(monthly / 100.0)),
                    None => format!("{used_usd} spent"),
                };
                usage_lines.push(json!({ "label": "Extra usage", "value": val_str }));
            }
        }
    }
    usage_lines.extend(local_lines);

    build_snapshot(
        "claudeAgent",
        Some(instance_id),
        "ok",
        CLAUDE_USAGE_SOURCE,
        limits,
        usage_lines,
        plan_name,
        None,
        None,
        false,
    )
}

/// What a short session of the user's own `claude` says about the account's limits. Saint never
/// reads, sends or renews a Claude token: the session owns its login.
async fn ask_claude_for_usage(state: &AppState, target: &UsageTarget) -> Result<Value, String> {
    let id = &target.instance_id;
    let home = &state.config.home_dir;
    let account = format!("{id}:{}", target.home_path.as_deref().unwrap_or_default());
    let _turn = state.provider_usage.claude_turn.lock().await;
    let logins = claude_credential_paths(home, target.home_path.as_deref());
    // Without a file, as in the macOS Keychain, a change of the login cannot be seen.
    let logins = credential_stamps(logins).await.unwrap_or_default();
    let expired_logins = &state.provider_usage.claude_expired_logins;
    if !logins.is_empty() && expired_logins.lock().await.get(&account) == Some(&logins) {
        return Err(claude_login::MESSAGE.into());
    }
    // Without `claude` nobody can be signed in to it.
    let Some((binary, _)) =
        crate::rpc::orchestration::resolve_configured_binary(state, "claudeAgent", id)
    else {
        return Ok(Value::Null);
    };
    let mut environment: Vec<(String, String)> = target.env_overrides.clone().into_iter().collect();
    environment.sort();
    let mut command = crate::provider_runtime::build_spawn_command(&binary);
    command
        .env_remove("CLAUDECODE")
        .env("HOME", home)
        .env("ENABLE_CLAUDEAI_MCP_SERVERS", "false")
        .args(saint_providers::claude_discovery::PROBE_ARGS)
        .args(["--settings", r#"{"disableAllHooks":true}"#])
        .envs(environment.iter().map(|(name, value)| (name, value)));
    if home.is_dir() {
        command.current_dir(home);
    }
    let config_dir = target.home_path.as_deref().map(Path::new);
    crate::provider_runtime::apply_claude_process_env(
        &mut command,
        home,
        config_dir,
        &environment,
        false,
    );
    let answer =
        saint_providers::claude_discovery::run_usage_probe(command, CLAUDE_SESSION_TIMEOUT).await;
    if let Err(error) = &answer {
        tracing::warn!(account = %id, %error, "a Claude session could not report usage");
        if claude_login::is_expired(error) {
            expired_logins.lock().await.insert(account, logins);
            return Err(claude_login::MESSAGE.into());
        }
    }
    answer
}

async fn fetch_claude_usage(state: &AppState, target: &UsageTarget) -> Value {
    let local_dir = target
        .home_path
        .as_deref()
        .map(|h| expand_tilde(h, &state.config.home_dir))
        .unwrap_or_else(|| state.config.home_dir.join(".claude"));
    let local_lines =
        tokio::task::spawn_blocking(move || scan_claude_local_usage_lines(&local_dir).0)
            .await
            .unwrap_or_default();

    let id = &target.instance_id;
    let without_limits = |status: &str, detail: &str, lines: Vec<Value>| {
        build_snapshot(
            "claudeAgent",
            Some(id),
            status,
            CLAUDE_USAGE_SOURCE,
            Vec::new(),
            lines,
            None,
            Some(detail.to_string()),
            None,
            false,
        )
    };
    let token = target.env_overrides.get("CLAUDE_CODE_OAUTH_TOKEN").cloned();
    if token
        .or_else(|| std::env::var("CLAUDE_CODE_OAUTH_TOKEN").ok())
        .is_some_and(|v| !v.trim().is_empty())
    {
        let detail = "Live usage is unavailable for environment-token authentication.";
        return without_limits("unsupported", detail, local_lines);
    }

    match ask_claude_for_usage(state, target).await {
        Ok(usage) if usage["rate_limits"].is_object() => {
            let plan = usage["subscription_type"].as_str().map(title_case);
            parse_claude_usage_response(&usage["rate_limits"], plan, id, local_lines)
        }
        // Claude knows of limits but could not read them.
        Ok(usage) if usage["rate_limits_available"] == true => {
            let detail = "Claude Code could not read the limits of this account.";
            without_limits("error", detail, local_lines)
        }
        Ok(_) => without_limits("needs-auth", CLAUDE_USAGE_NEEDS_AUTH_DETAIL, local_lines),
        Err(error) if error == claude_login::MESSAGE => {
            without_limits("needs-auth", claude_login::MESSAGE, local_lines)
        }
        Err(_) => without_limits("error", "Claude Code could not report usage.", local_lines),
    }
}

// ---------------------------------------------------------------------------
// 2. Antigravity usage (the user's own `agy usage`)
// ---------------------------------------------------------------------------

fn parse_agy_quota_summary(quota: &Value) -> Option<Vec<Value>> {
    let groups = quota.get("groups")?.as_array()?;
    let mut by_id: HashMap<String, &Value> = HashMap::new();
    for group in groups {
        if let Some(buckets) = group.get("buckets").and_then(Value::as_array) {
            for bucket in buckets {
                let bid = bucket
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(id) = bid {
                    by_id.entry(id.to_string()).or_insert(bucket);
                }
            }
        }
    }

    let mut out = Vec::new();
    for (bucket_id, window_label, mins) in [
        ("gemini-5h", "5h", 300_i64),
        ("gemini-weekly", "Weekly", 10_080_i64),
    ] {
        let Some(bucket) = by_id.get(bucket_id) else {
            continue;
        };
        let remaining = bucket.get("remaining_fraction").and_then(Value::as_f64);
        let used = match remaining {
            Some(rem) if rem.is_finite() => clamp_percent(Some(((1.0 - rem) * 100.0).round())),
            _ => None,
        };
        let resets_at = iso_from_str(bucket.get("reset_time"));
        if used.is_none() && resets_at.is_none() {
            continue;
        }
        let mut row = json!({
            "window": window_label,
            "windowDurationMins": mins,
        });
        if let Some(u) = used {
            row["usedPercent"] = json!(u);
        }
        if let Some(r) = resets_at {
            row["resetsAt"] = Value::String(r);
        }
        out.push(row);
    }
    Some(out)
}

/// What `agy usage --json` says, or why it says nothing: not signed in (`None`) or a failure.
async fn ask_agy_for_usage(
    state: &AppState,
    target: &UsageTarget,
) -> Result<Vec<Value>, Option<String>> {
    use crate::provider_health::{printed, probe, versions};
    let id = &target.instance_id;
    // Without `agy` nobody can be signed in to it.
    let (binary, _) =
        crate::rpc::orchestration::resolve_configured_binary(state, "antigravity", id)
            .ok_or(None)?;
    let command = || {
        let mut command = crate::provider_runtime::build_spawn_command(&binary);
        command
            .env("NO_BROWSER", "true")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .envs(&target.env_overrides);
        if state.config.home_dir.is_dir() {
            command.current_dir(&state.config.home_dir);
        }
        command
    };
    let failed = |error: std::io::Error| {
        tracing::warn!(account = %id, %error, "agy could not be started for its usage");
        Some("Antigravity CLI could not be started.".to_string())
    };
    let version = printed(&probe(command(), &["--version"]).await.map_err(failed)?);
    if !versions::at_least(versions::find(&version).as_deref(), MINIMUM_AGY_USAGE) {
        return Err(Some(format!(
            "Usage needs Antigravity CLI {MINIMUM_AGY_USAGE} or newer."
        )));
    }
    let finished = probe(command(), &["usage", "--json"])
        .await
        .map_err(failed)?;
    let answer = serde_json::from_str::<Value>(finished.stdout.trim()).unwrap_or_default();
    if let Some(limits) = parse_agy_quota_summary(&answer["command"]["data"]) {
        return Ok(limits);
    }
    let said = printed(&finished);
    if said.to_lowercase().contains("sign in") {
        return Err(None);
    }
    tracing::warn!(account = %id, code = ?finished.code, %said, "agy did not report usage");
    Err(Some("Antigravity CLI did not report usage.".into()))
}

/// Google does not support apps that ask for the quota of a personal plan on their own, so only
/// the user's Refresh starts `agy`. Until the next one, what it said stays shown.
async fn antigravity_usage(
    state: &AppState,
    target: &UsageTarget,
    refresh: bool,
    cached: &mut Option<CachedSnapshot>,
) -> Value {
    if let Some((entry, snapshot)) = cached
        .as_ref()
        .and_then(|e| Some((e, e.snapshot.as_ref()?)))
    {
        let (age, was_asked) = (
            entry.fetched_at.elapsed(),
            snapshot["source"] == AGY_USAGE_SOURCE,
        );
        let reuse = if refresh {
            was_asked && age < CLI_MIN_INTERVAL
        } else {
            age < entry.ttl
        };
        if reuse {
            return aged_agy_reading(snapshot, age);
        }
    }
    let agy_home = target
        .home_path
        .as_deref()
        .map(|h| expand_tilde(h, &state.config.home_dir))
        .unwrap_or_else(|| state.config.home_dir.join(".gemini"));
    let local_lines =
        tokio::task::spawn_blocking(move || scan_antigravity_local_usage_lines(&agy_home).0)
            .await
            .unwrap_or_default();
    let line = |label: &str, value: &str| {
        let mut lines = vec![json!({ "label": label, "value": value })];
        lines.extend(local_lines.clone());
        lines
    };
    let answer = |status, source, limits, lines, detail: Option<String>| {
        let id = Some(target.instance_id.as_str());
        build_snapshot(
            "antigravity",
            id,
            status,
            source,
            limits,
            lines,
            None,
            detail,
            None,
            false,
        )
    };
    let signed_out = || Some("Run `agy` in a terminal to sign in, then press Refresh.".to_string());
    let (snapshot, ttl) = if !refresh {
        // Who never used `agy` here gets no row of its own.
        let snapshot = if local_lines.is_empty() {
            answer(
                "needs-auth",
                "agy-local",
                Vec::new(),
                Vec::new(),
                signed_out(),
            )
        } else {
            let lines = line("Quota", "Press Refresh in Settings → Usage");
            answer("ok", "agy-local", Vec::new(), lines, None)
        };
        (snapshot, CACHE_TTL_OK)
    } else {
        let has_key = || {
            let own = target.env_overrides.get("GEMINI_API_KEY").cloned();
            let key = own.or_else(|| std::env::var("GEMINI_API_KEY").ok());
            key.is_some_and(|key| !key.trim().is_empty())
        };
        match ask_agy_for_usage(state, target).await {
            Ok(limits) => {
                let lines = local_lines.clone();
                (
                    answer("ok", AGY_USAGE_SOURCE, limits, lines, None),
                    AGY_KEEP,
                )
            }
            Err(None) if has_key() => {
                let lines = line("Quota", "A Gemini API key has none; see Google AI Studio");
                (
                    answer("ok", AGY_USAGE_SOURCE, Vec::new(), lines, None),
                    AGY_KEEP,
                )
            }
            Err(None) => {
                let lines = local_lines.clone();
                let snapshot = answer(
                    "needs-auth",
                    AGY_USAGE_SOURCE,
                    Vec::new(),
                    lines,
                    signed_out(),
                );
                (snapshot, CACHE_TTL_OK)
            }
            Err(why) => {
                let lines = local_lines.clone();
                (
                    answer("error", AGY_USAGE_SOURCE, Vec::new(), lines, why),
                    CACHE_TTL_OK,
                )
            }
        }
    };
    *cached = Some(CachedSnapshot {
        snapshot: Some(snapshot.clone()),
        fetched_at: Instant::now(),
        ttl,
        credentials: Vec::new(),
    });
    snapshot
}

/// A reading as it counts now: a window that started anew since is left out, and the reader sees
/// how old the rest is.
fn aged_agy_reading(snapshot: &Value, age: Duration) -> Value {
    let mut snapshot = snapshot.clone();
    let Some(limits) = snapshot["limits"]
        .as_array_mut()
        .filter(|limits| !limits.is_empty())
    else {
        return snapshot;
    };
    limits.retain(|limit| {
        let reset = limit["resetsAt"].as_str();
        let reset = reset.and_then(|at| DateTime::parse_from_rfc3339(at).ok());
        reset.map_or(true, |at| at > Utc::now())
    });
    let minutes = age.as_secs() / 60;
    let ago = match minutes {
        0 => return snapshot,
        1..=59 => format!("{minutes} min ago"),
        _ => format!("{} h ago", minutes / 60),
    };
    if let Some(lines) = snapshot["usageLines"].as_array_mut() {
        lines.insert(0, json!({ "label": "Quota read", "value": ago }));
    }
    snapshot
}

fn expiry_ms_from_value(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(n) = v.as_f64().filter(|n| n.is_finite()) {
        return Some(if n < 1e12 {
            (n * 1000.0) as i64
        } else {
            n as i64
        });
    }
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 3. Codex live usage (`chatgpt.com/backend-api/wham/usage`) + reset credits
// ---------------------------------------------------------------------------

enum CodexAuth {
    OAuth {
        path: Option<PathBuf>,
        record: Value,
        access_token: String,
        refresh_token: Option<String>,
        account_id: Option<String>,
    },
    ApiKey,
}

fn decode_jwt_exp_ms(token: &str) -> Option<i64> {
    let payload_b64 = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    let val: Value = serde_json::from_slice(&decoded).ok()?;
    val.get("exp")
        .and_then(Value::as_f64)
        .map(|s| (s * 1000.0) as i64)
}

fn codex_credential_paths(home_dir: &Path, custom_home: Option<&str>) -> Vec<PathBuf> {
    // Another account's sign-in would show another account's usage.
    let own = custom_home.map(str::trim).filter(|s| !s.is_empty());
    if let Some(h) = own {
        return vec![expand_tilde(h, home_dir).join("auth.json")];
    }
    let mut paths = Vec::new();
    if let Ok(ch) = std::env::var("CODEX_HOME") {
        if !ch.trim().is_empty() {
            paths.push(expand_tilde(ch.trim(), home_dir).join("auth.json"));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            paths.push(PathBuf::from(xdg.trim()).join("codex/auth.json"));
        }
    }
    paths.push(home_dir.join(".config/codex/auth.json"));
    paths.push(home_dir.join(".codex/auth.json"));

    paths
}

async fn resolve_codex_auth(home_dir: &Path, custom_home: Option<&str>) -> Option<CodexAuth> {
    let paths = codex_credential_paths(home_dir, custom_home);
    let mut api_key_seen = false;
    for p in paths {
        if let Ok(raw) = tokio::fs::read_to_string(&p).await {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(access) = val
                    .pointer("/tokens/access_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(CodexAuth::OAuth {
                        path: Some(p),
                        access_token: access.to_string(),
                        refresh_token: val
                            .pointer("/tokens/refresh_token")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        account_id: val
                            .pointer("/tokens/account_id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        record: val,
                    });
                }
                if val
                    .get("OPENAI_API_KEY")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    api_key_seen = true;
                }
            }
        }
    }

    if let Some(val) = read_macos_keychain_json("Codex Auth").await {
        if let Some(access) = val
            .pointer("/tokens/access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(CodexAuth::OAuth {
                path: None,
                access_token: access.to_string(),
                refresh_token: val
                    .pointer("/tokens/refresh_token")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                account_id: val
                    .pointer("/tokens/account_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                record: val,
            });
        }
    }

    if api_key_seen
        || std::env::var("OPENAI_API_KEY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    {
        return Some(CodexAuth::ApiKey);
    }

    None
}

/// Saves a refreshed sign-in (TypeScript `writeJsonFileAtomic`). An account's file may be a link
/// to the one it shares: replacing the link would leave the shared one with a used-up token.
async fn save_sign_in(path: &Path, record: &Value) {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let body = format!("{record:#}\n");
    for attempt in 1..=4u64 {
        // On Windows another program may have the file open for a moment.
        match crate::keybindings::write_secret_file(&target, body.as_bytes()) {
            Ok(()) => return,
            Err(error) if attempt == 4 => {
                tracing::warn!(path = %target.display(), %error, "Could not save the refreshed sign-in");
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(25 * attempt)).await,
        }
    }
}

async fn refresh_codex_file_token(
    client: &reqwest::Client,
    path: &Path,
    record: &Value,
    refresh_token: &str,
) -> Option<(String, Option<String>, Option<String>)> {
    // Re-read auth.json right before rotating refresh token in case Codex CLI already refreshed it.
    let (latest_record, latest_refresh) = match tokio::fs::read_to_string(path).await {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(disk_val) => {
                if let Some(disk_access) = disk_val
                    .pointer("/tokens/access_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if decode_jwt_exp_ms(disk_access)
                        .is_some_and(|exp| exp > now_ms() + 5 * 60 * 1000)
                    {
                        let disk_rt = disk_val
                            .pointer("/tokens/refresh_token")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        let disk_aid = disk_val
                            .pointer("/tokens/account_id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        return Some((disk_access.to_string(), disk_rt, disk_aid));
                    }
                }
                let rt = disk_val
                    .pointer("/tokens/refresh_token")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| refresh_token.to_string());
                (disk_val, rt)
            }
            Err(_) => (record.clone(), refresh_token.to_string()),
        },
        Err(_) => (record.clone(), refresh_token.to_string()),
    };

    let resp = client
        .post(CODEX_REFRESH_URL)
        .json(&json!({
            "grant_type": "refresh_token",
            "refresh_token": latest_refresh,
            "client_id": CODEX_OAUTH_CLIENT_ID,
        }))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.json::<Value>().await.ok()?;
    let new_access = body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let new_refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| Some(latest_refresh.clone()));
    let mut updated = latest_record;
    if let Some(tokens) = updated.get_mut("tokens").and_then(Value::as_object_mut) {
        tokens.insert("access_token".into(), Value::String(new_access.clone()));
        if let Some(ref rt) = new_refresh {
            tokens.insert("refresh_token".into(), Value::String(rt.clone()));
        }
        if let Some(id_tok) = body.get("id_token").and_then(Value::as_str) {
            tokens.insert("id_token".into(), Value::String(id_tok.to_string()));
        }
    }
    if let Some(obj) = updated.as_object_mut() {
        obj.insert("last_refresh".into(), Value::String(now_iso()));
    }
    save_sign_in(path, &updated).await;
    let account_id = updated
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    Some((new_access, new_refresh, account_id))
}

fn parse_codex_reset_credits(val: &Value) -> Option<Value> {
    let raw = val
        .get("rateLimitResetCredits")
        .or_else(|| val.get("rate_limit_reset_credits"))?;
    let rec = raw.as_object()?;
    let count = rec
        .get("availableCount")
        .or_else(|| rec.get("available_count"))
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .map(|n| n.max(0.0) as u64)?;
    let mut out = json!({ "availableCount": count });
    if let Some(aid) = val.get("accountId").and_then(Value::as_str) {
        out["accountId"] = Value::String(aid.to_string());
    }
    if let Some(arr) = rec.get("credits").and_then(Value::as_array) {
        let credits: Vec<Value> = arr
            .iter()
            .filter_map(|entry| {
                let obj = entry.as_object()?;
                let id = obj.get("id").and_then(Value::as_str)?;
                let status = obj
                    .get("status")
                    .and_then(Value::as_str)
                    .filter(|s| matches!(*s, "available" | "redeeming" | "redeemed"))
                    .unwrap_or("unknown");
                let mut item = json!({ "id": id, "status": status });
                for (k_camel, k_snake) in [("grantedAt", "granted_at"), ("expiresAt", "expires_at")]
                {
                    if let Some(v) = obj.get(k_camel).or_else(|| obj.get(k_snake)) {
                        if let Some(ms) = expiry_ms_from_value(Some(v)) {
                            if let Some(dt) = Utc.timestamp_millis_opt(ms).single() {
                                item[k_camel] = Value::String(
                                    dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                                );
                            }
                        }
                    }
                }
                if let Some(t) = obj.get("title").and_then(Value::as_str) {
                    item["title"] = Value::String(t.to_string());
                }
                if let Some(d) = obj.get("description").and_then(Value::as_str) {
                    item["description"] = Value::String(d.to_string());
                }
                Some(item)
            })
            .collect();
        out["credits"] = Value::Array(credits);
    }
    if let Some(can_use) = can_use_codex_reset(val) {
        out["canUse"] = can_use.into();
    }
    Some(out)
}

/// Whether a reset is worth its credit: at least 90% of an ordinary Codex limit is used.
/// Other models have limits of their own, which a reset does not touch. `None` when unknown.
fn can_use_codex_reset(usage: &Value) -> Option<bool> {
    let core = match &usage["rateLimitsByLimitId"] {
        Value::Object(limits) => limits.get("codex")?,
        _ => &usage["rateLimits"],
    };
    let used = ["primary", "secondary"].map(|window| core[window]["usedPercent"].as_f64());
    let known: Vec<f64> = used.into_iter().flatten().collect();
    (!known.is_empty()).then(|| known.iter().any(|used| *used >= 90.0))
}

async fn fetch_codex_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "codex-wham-usage";
    let local_dir = target
        .home_path
        .as_deref()
        .map(|h| expand_tilde(h, &state.config.home_dir))
        .unwrap_or_else(|| state.config.home_dir.join(".codex"));
    let local_lines =
        tokio::task::spawn_blocking(move || scan_codex_local_usage_lines(&local_dir).0)
            .await
            .unwrap_or_default();

    let Some(auth) = resolve_codex_auth(&state.config.home_dir, target.home_path.as_deref()).await
    else {
        return build_snapshot(
            "codex",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            local_lines,
            None,
            Some("Sign in with `codex login` to see usage.".to_string()),
            None,
            false,
        );
    };

    let (file_path, record, mut access_token, refresh_token, mut account_id) = match auth {
        CodexAuth::ApiKey => {
            return build_snapshot(
                "codex",
                Some(&target.instance_id),
                "unsupported",
                source,
                Vec::new(),
                local_lines,
                None,
                Some(
                    "Codex API-key auth has no usage endpoint. Sign in with ChatGPT to see usage."
                        .to_string(),
                ),
                None,
                false,
            );
        }
        CodexAuth::OAuth {
            path,
            record,
            access_token,
            refresh_token,
            account_id,
        } => (path, record, access_token, refresh_token, account_id),
    };

    let client = usage_client();
    let needs_refresh =
        decode_jwt_exp_ms(&access_token).is_some_and(|exp| exp <= now_ms() + 5 * 60 * 1000);
    if needs_refresh {
        if let (Some(ref p), Some(ref rt)) = (&file_path, &refresh_token) {
            if let Some((na, _, aid)) = refresh_codex_file_token(&client, p, &record, rt).await {
                access_token = na;
                if aid.is_some() {
                    account_id = aid;
                }
            }
        }
    }

    let send_usage = |tok: &str, aid: Option<&str>| {
        let mut req = client
            .get(CODEX_USAGE_URL)
            .header("Authorization", format!("Bearer {tok}"))
            .header("Accept", "application/json")
            .header("User-Agent", "Saint");
        if let Some(a) = aid {
            req = req.header("ChatGPT-Account-Id", a);
        }
        req.send()
    };

    let mut resp = match send_usage(&access_token, account_id.as_deref()).await {
        Ok(r) => r,
        Err(_) => {
            return build_snapshot(
                "codex",
                Some(&target.instance_id),
                "error",
                source,
                Vec::new(),
                local_lines,
                None,
                Some("Could not reach the Codex usage endpoint.".to_string()),
                None,
                false,
            );
        }
    };

    if matches!(resp.status().as_u16(), 401 | 403) {
        if let (Some(ref p), Some(ref rt)) = (&file_path, &refresh_token) {
            if let Some((na, _, aid)) = refresh_codex_file_token(&client, p, &record, rt).await {
                access_token = na;
                if aid.is_some() {
                    account_id = aid;
                }
                if let Ok(r2) = send_usage(&access_token, account_id.as_deref()).await {
                    resp = r2;
                }
            }
        }
    }

    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return build_snapshot(
            "codex",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            local_lines,
            None,
            Some("Sign in with `codex login` to see usage.".to_string()),
            None,
            false,
        );
    }
    if !resp.status().is_success() {
        return build_snapshot(
            "codex",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            local_lines,
            None,
            Some(format!("Codex usage request failed ({status}).")),
            None,
            false,
        );
    }

    let hdr_primary = resp
        .headers()
        .get("x-codex-primary-used-percent")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<f64>().ok());
    let hdr_secondary = resp
        .headers()
        .get("x-codex-secondary-used-percent")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<f64>().ok());
    let hdr_credits = resp
        .headers()
        .get("x-codex-credits-balance")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<f64>().ok());

    let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
    let mut limits = Vec::new();
    let mut usage_lines = Vec::new();

    let mut push_window =
        |label: &str, win: Option<&Value>, hdr_pct: Option<f64>, fallback_mins: i64| {
            let used = clamp_percent(hdr_pct.or_else(|| {
                win.and_then(|w| w.get("used_percent"))
                    .and_then(Value::as_f64)
            }));
            let resets_at = win
                .and_then(|w| w.get("reset_at"))
                .and_then(Value::as_f64)
                .and_then(iso_from_unix_seconds)
                .or_else(|| {
                    win.and_then(|w| w.get("reset_after_seconds"))
                        .and_then(Value::as_f64)
                        .filter(|&s| s.is_finite() && s > 0.0)
                        .map(|s| {
                            (Utc::now() + chrono::Duration::seconds(s as i64))
                                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                        })
                });
            let mins = win
                .and_then(|w| w.get("limit_window_seconds"))
                .and_then(Value::as_f64)
                .map(|s| (s / 60.0).round() as i64)
                .unwrap_or(fallback_mins);
            if used.is_none() && resets_at.is_none() {
                return;
            }
            let mut row = json!({
                "window": label,
                "windowDurationMins": mins.max(0),
            });
            if let Some(u) = used {
                row["usedPercent"] = json!(u);
            }
            if let Some(r) = resets_at {
                row["resetsAt"] = Value::String(r);
            }
            limits.push(row);
        };

    push_window(
        "5h",
        body.pointer("/rate_limit/primary_window"),
        hdr_primary,
        300,
    );
    push_window(
        "Weekly",
        body.pointer("/rate_limit/secondary_window"),
        hdr_secondary,
        10_080,
    );

    let balance = hdr_credits.or_else(|| body.pointer("/credits/balance").and_then(Value::as_f64));
    let has_credits = body
        .pointer("/credits/has_credits")
        .and_then(Value::as_bool);
    if let Some(bal) = balance.filter(|&b| b.is_finite() && (has_credits != Some(false) || b > 0.0))
    {
        usage_lines.push(json!({
            "label": "Credits",
            "value": format!("{bal:.2} remaining (≈ {})", format_usd(bal * 0.04)),
        }));
    }
    usage_lines.extend(local_lines);

    let plan_name = body
        .get("plan_type")
        .and_then(Value::as_str)
        .map(title_case);

    // Optional Codex resetCredits probe via `codex app-server` `account/rateLimits/read`.
    let settings = load_settings(state);
    let disable_reset_credits = settings
        .pointer("/providers/codex/disableResetCredits")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reset_credits = if !disable_reset_credits {
        let bin_name = settings
            .pointer("/providers/codex/binaryPath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("codex");
        if let Some(bin_path) = saint_providers::generic_cli::resolve_binary_path(bin_name) {
            let environment: Vec<_> = target.env_overrides.clone().into_iter().collect();
            crate::provider_runtime::query_codex_rate_limits(&bin_path, &environment)
                .await
                // The credits of another account must not be offered for this one.
                .filter(|v| {
                    account_id.is_some() && v["accountId"].as_str() == account_id.as_deref()
                })
                .and_then(|v| parse_codex_reset_credits(&v))
        } else {
            None
        }
    } else {
        None
    };

    build_snapshot(
        "codex",
        Some(&target.instance_id),
        "ok",
        source,
        limits,
        usage_lines,
        plan_name,
        None,
        reset_credits,
        false,
    )
}

pub async fn consume_codex_reset_credit(
    state: &AppState,
    account_id: &str,
    idempotency_key: &str,
    credit_id: Option<&str>,
) -> Result<Value, RpcError> {
    static RESETTING: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
    struct Resetting<'a>(&'a str);
    impl Drop for Resetting<'_> {
        fn drop(&mut self) {
            let mut active = RESETTING.lock().unwrap_or_else(|held| held.into_inner());
            active.remove(self.0);
        }
    }
    let failed = |message: &str| RpcError::exception("Error", message);
    let is_first = RESETTING
        .lock()
        .unwrap_or_else(|held| held.into_inner())
        .insert(account_id.to_owned());
    if !is_first {
        return Err(failed(
            "A reset is already in progress for this Codex account.",
        ));
    }
    let _resetting = Resetting(account_id);
    let settings = load_settings(state);
    let bin_name = settings
        .pointer("/providers/codex/binaryPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("codex");
    let Some(executable) = saint_providers::generic_cli::resolve_binary_path(bin_name) else {
        return Err(RpcError::new("Codex CLI is not installed on this host."));
    };

    let mut cmd = crate::provider_runtime::build_spawn_command(&executable);
    let mut child = cmd
        .arg("app-server")
        .envs(crate::provider_accounts::environment(
            &state.config,
            &settings,
            "codex",
        ))
        .current_dir(&state.config.home_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| RpcError::new(format!("Failed to start codex app-server: {e}")))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| RpcError::new("Failed to open codex app-server stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RpcError::new("Failed to open codex app-server stdout"))?;
    let mut reader = BufReader::new(stdout).lines();

    let send_rpc = async |stdin: &mut tokio::process::ChildStdin,
                          reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
                          id: u64,
                          method: &str,
                          params: Value|
           -> Result<Value, RpcError> {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut line = req.to_string();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
        stdin
            .flush()
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;

        while let Ok(Some(raw)) = reader.next_line().await {
            let Ok(msg) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if msg.get("error").is_some() {
                    return Err(failed("Codex rejected the reset-credit request."));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        Err(failed(
            "Codex app-server exited during the reset-credit request.",
        ))
    };

    let result = tokio::time::timeout(Duration::from_secs(20), async {
        send_rpc(
            &mut stdin,
            &mut reader,
            1,
            "initialize",
            json!({
                "clientInfo": { "name": "saint", "title": "Saint", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "experimentalApi": true },
            }),
        )
        .await?;
        let notif = json!({ "jsonrpc": "2.0", "method": "initialized" }).to_string() + "\n";
        let _ = stdin.write_all(notif.as_bytes()).await;
        let _ = stdin.flush().await;

        let read_res = send_rpc(&mut stdin, &mut reader, 2, "account/rateLimits/read", json!({})).await?;
        if read_res.get("accountId").and_then(Value::as_str) != Some(account_id) {
            return Err(failed(
                "The Codex account changed. Refresh usage before using a reset.",
            ));
        }
        match can_use_codex_reset(&read_res) {
            Some(true) => {}
            Some(false) => return Ok(json!({ "outcome": "nothingToReset" })),
            None => {
                return Err(failed(
                    "Current Codex usage is unavailable. Retry the same attempt when it returns.",
                ))
            }
        }

        let mut consume_params = json!({ "idempotencyKey": idempotency_key });
        if let Some(cid) = credit_id {
            consume_params["creditId"] = Value::String(cid.to_string());
        }
        let consume_res = send_rpc(
            &mut stdin,
            &mut reader,
            3,
            "account/rateLimitResetCredit/consume",
            consume_params,
        )
        .await?;
        let outcome = consume_res
            .get("outcome")
            .and_then(Value::as_str)
            .filter(|o| matches!(*o, "reset" | "nothingToReset" | "noCredit" | "alreadyRedeemed"))
            .ok_or_else(|| {
                failed("Codex returned an unknown reset result. Retry the same attempt.")
            })?;
        Ok(json!({ "outcome": outcome }))
    })
    .await
    .unwrap_or_else(|_| {
        Err(failed(
            "Codex reset-credit request timed out. Retry the same attempt.",
        ))
    });

    let _ = child.kill().await;
    // A lost answer may still have spent the reset, so what was read before is never kept.
    state.provider_usage.invalidate_provider("codex").await;
    result
}

// ---------------------------------------------------------------------------
// 4. OpenCode Live Usage Fetcher
// ---------------------------------------------------------------------------

async fn fetch_opencode_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "opencode-go-usage";
    let mut paths = Vec::new();
    if let Some(ref hp) = target.home_path {
        paths.push(expand_tilde(hp, &state.config.home_dir).join("auth.json"));
    }
    if target.home_path.is_none() {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                paths.push(PathBuf::from(xdg.trim()).join("opencode/auth.json"));
            }
        }
        paths.push(
            state
                .config
                .home_dir
                .join(".local/share/opencode/auth.json"),
        );
        #[cfg(windows)]
        if let Ok(appdata) = std::env::var("APPDATA") {
            paths.push(PathBuf::from(appdata).join("opencode/auth.json"));
        }
    }

    let mut api_key: Option<String> = None;
    for path in paths {
        if let Ok(raw) = tokio::fs::read_to_string(&path).await {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                for key_name in ["opencode-go", "opencode"] {
                    if let Some(k) = val
                        .pointer(&format!("/{key_name}/key"))
                        .or_else(|| val.pointer(&format!("/{key_name}/access")))
                        .or_else(|| val.pointer(&format!("/{key_name}/apiKey")))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        api_key = Some(k.to_string());
                        break;
                    }
                }
                if api_key.is_some() {
                    break;
                }
            }
        }
    }
    let Some(key) = api_key else {
        return build_snapshot(
            "opencode",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Sign in with `opencode auth login` (OpenCode Go) to see usage.".to_string()),
            None,
            false,
        );
    };

    let client = usage_client();
    let resp = client
        .get("https://opencode.ai/zen/go/v1/usage")
        .header("Authorization", format!("Bearer {key}"))
        .header("Accept", "application/json")
        .send()
        .await;
    match resp {
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => build_snapshot(
            "opencode",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("OpenCode Go credentials expired or invalid.".to_string()),
            None,
            false,
        ),
        Ok(r) if r.status().is_success() => {
            let body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
            let mut limits = Vec::new();
            for (field, label, mins) in [
                ("rolling", "5h", 300_i64),
                ("weekly", "Weekly", 10_080_i64),
                ("monthly", "Monthly", 43_200_i64),
            ] {
                if let Some(w) = body.get(field).and_then(Value::as_object) {
                    let used = clamp_percent(
                        w.get("usedPercent")
                            .or_else(|| w.get("utilization"))
                            .and_then(Value::as_f64),
                    );
                    let resets_at = iso_from_str(w.get("resetsAt").or_else(|| w.get("resetAt")));
                    if used.is_some() || resets_at.is_some() {
                        let mut row = json!({ "window": label, "windowDurationMins": mins });
                        if let Some(u) = used {
                            row["usedPercent"] = json!(u);
                        }
                        if let Some(ra) = resets_at {
                            row["resetsAt"] = Value::String(ra);
                        }
                        limits.push(row);
                    }
                }
            }
            build_snapshot(
                "opencode",
                Some(&target.instance_id),
                "ok",
                source,
                limits,
                Vec::new(),
                Some("Go".to_string()),
                None,
                None,
                false,
            )
        }
        Ok(r) => build_snapshot(
            "opencode",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some(format!(
                "OpenCode usage request failed ({}).",
                r.status().as_u16()
            )),
            None,
            false,
        ),
        Err(_) => build_snapshot(
            "opencode",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Could not reach OpenCode usage endpoint.".to_string()),
            None,
            false,
        ),
    }
}

fn scan_antigravity_local_usage_lines(gemini_home: &Path) -> (Vec<Value>, Option<i64>) {
    scan_transcripts(
        &[
            gemini_home.join("antigravity-cli/brain"),
            gemini_home.join("antigravity/brain"),
        ],
        true,
    )
}

fn scan_claude_local_usage_lines(claude_home: &Path) -> (Vec<Value>, Option<i64>) {
    scan_transcripts(&[claude_home.join("projects")], false)
}

fn claude_tokens(usage: &Value) -> u64 {
    usage["total_tokens"].as_u64().unwrap_or_else(|| {
        [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .filter_map(|key| usage[*key].as_u64())
        .fold(0, u64::saturating_add)
    })
}

fn antigravity_tokens(record: &Value) -> u64 {
    let field = |names: &[&str]| {
        [
            record,
            &record["usage"],
            &record["usageMetadata"],
            &record["metadata"]["usage"],
        ]
        .into_iter()
        .find_map(|value| names.iter().find_map(|key| value[*key].as_u64()))
        .unwrap_or(0)
    };
    let components = [
        field(&["input_tokens", "inputTokens", "promptTokenCount"]),
        field(&["output_tokens", "outputTokens", "candidatesTokenCount"]),
        field(&["cache_read_tokens", "cachedReadTokens"]),
        field(&["cache_write_tokens", "cachedWriteTokens"]),
        field(&["thinking_tokens", "thoughtTokens", "thoughtsTokenCount"]),
    ]
    .into_iter()
    .fold(0, u64::saturating_add);
    if components > 0 {
        components
    } else {
        field(&["total_tokens", "totalTokens", "totalTokenCount"])
    }
}

fn scan_transcripts(roots: &[PathBuf], antigravity: bool) -> (Vec<Value>, Option<i64>) {
    use std::io::{BufRead, Read};
    const MAX_LINE: usize = 1024 * 1024;
    let now = now_ms();
    let mut latest = None;
    let mut totals = [0u64; 3];
    for root in roots {
        for entry in walkdir::WalkDir::new(root)
            .max_depth(4)
            .into_iter()
            .flatten()
        {
            let path = entry.path();
            if !entry.file_type().is_file()
                || !path.extension().is_some_and(|ext| ext == "jsonl")
                || (antigravity && entry.file_name() != "transcript.jsonl")
            {
                continue;
            }
            if entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(30 * 86400))
            {
                continue;
            }
            let Ok(file) = std::fs::File::open(path) else {
                continue;
            };
            let mut reader = std::io::BufReader::new(file);
            let mut buf = Vec::new();
            let mut seen = std::collections::HashSet::new();
            // Bound each read even for a corrupt transcript without newlines.
            let mut skipping = false;
            loop {
                buf.clear();
                let Ok(len) = reader
                    .by_ref()
                    .take((MAX_LINE + 1) as u64)
                    .read_until(b'\n', &mut buf)
                else {
                    break;
                };
                if len == 0 {
                    break;
                }
                let terminated = buf.last() == Some(&b'\n');
                if skipping || (!terminated && len > MAX_LINE) {
                    skipping = !terminated;
                    continue;
                }
                let Ok(record) = serde_json::from_slice::<Value>(&buf) else {
                    continue;
                };
                let ts = if antigravity {
                    record["created_at"].as_str()
                } else {
                    None
                }
                .or_else(|| record["timestamp"].as_str());
                let Some(ts) = ts
                    .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
                    .map(|v| v.timestamp_millis())
                else {
                    continue;
                };
                if ts < now - 30 * 86_400_000 {
                    continue;
                }
                let mut add = |tokens: u64, kind: u8, session: &str, id: Option<&str>| {
                    if tokens == 0 {
                        return;
                    }
                    if let Some(id) = id.filter(|s| !s.is_empty()) {
                        if !seen.insert((kind, session.to_owned(), id.to_owned())) {
                            return;
                        }
                    }
                    latest = latest.max(Some(ts));
                    for (total, days) in totals.iter_mut().zip([1, 7, 30]) {
                        if ts >= now - days * 86_400_000 {
                            *total = total.saturating_add(tokens);
                        }
                    }
                };
                if antigravity {
                    let session = record["conversation_id"]
                        .as_str()
                        .or_else(|| record["conversationId"].as_str())
                        .unwrap_or_default();
                    let step = record["step_index"].as_u64().map(|n| n.to_string());
                    add(antigravity_tokens(&record), 0, session, step.as_deref());
                } else {
                    let session = record["sessionId"].as_str().unwrap_or_default();
                    let message = &record["message"];
                    if record["type"] == "assistant" || record.get("type").is_none() {
                        let id = record["requestId"]
                            .as_str()
                            .or_else(|| message["id"].as_str())
                            .or_else(|| record["uuid"].as_str());
                        add(
                            claude_tokens(message.get("usage").unwrap_or(&record["usage"])),
                            0,
                            session,
                            id,
                        );
                    }
                    let tool = &record["toolUseResult"];
                    let id = record["uuid"]
                        .as_str()
                        .or_else(|| tool["agentId"].as_str())
                        .or_else(|| record["requestId"].as_str());
                    add(claude_tokens(&tool["usage"]), 1, session, id);
                }
            }
        }
    }
    (build_token_lines(totals[0], totals[1], totals[2]), latest)
}

struct CodexSessionSummary {
    timestamp_ms: i64,
    tokens: u64,
    limits: Vec<Value>,
}

fn codex_session_summary(line: &[u8]) -> Option<(CodexSessionSummary, bool)> {
    let record: Value = serde_json::from_slice(line).ok()?;
    let payload = &record["payload"];
    if record["type"] != "event_msg" || payload["type"] != "token_count" {
        return None;
    }
    let timestamp_ms = DateTime::parse_from_rfc3339(
        record["timestamp"]
            .as_str()
            .or_else(|| payload["timestamp"].as_str())?,
    )
    .ok()?
    .timestamp_millis();
    let info = &payload["info"];
    let totals = |v: &Value| {
        v["total_tokens"]
            .as_u64()
            .or_else(|| v["totalTokens"].as_u64())
    };
    let tokens = [info, payload]
        .into_iter()
        .find_map(|v| {
            ["total_token_usage", "totalTokenUsage", "total"]
                .into_iter()
                .find_map(|key| totals(&v[key]))
        })
        .or_else(|| totals(info))
        .or_else(|| totals(payload));
    let cumulative = tokens.is_some();
    let tokens = tokens.unwrap_or_else(|| {
        let last = &info["last_token_usage"];
        totals(last).unwrap_or_else(|| {
            last["input_tokens"]
                .as_u64()
                .unwrap_or_default()
                .saturating_add(last["output_tokens"].as_u64().unwrap_or_default())
        })
    });
    let rates = payload.get("rate_limits").unwrap_or(&payload["rateLimits"]);
    let mut limits = Vec::new();
    for (key, label) in [("primary", "5h"), ("secondary", "Weekly")] {
        let source = &rates[key];
        let mut limit = json!({"window":label});
        if let Some(percent) = clamp_percent(
            source["used_percent"]
                .as_f64()
                .or_else(|| source["usedPercent"].as_f64())
                .filter(|v| *v >= 0.0),
        ) {
            limit["usedPercent"] = json!(percent);
        }
        if let Some(minutes) = source["window_minutes"]
            .as_u64()
            .or_else(|| source["windowMinutes"].as_u64())
        {
            limit["windowDurationMins"] = json!(minutes);
        }
        if let Some(reset) = ["resets_at", "resetsAt", "next_reset_at", "nextResetAt"]
            .into_iter()
            .find_map(|k| iso_from_str(source.get(k)))
        {
            limit["resetsAt"] = json!(reset);
        }
        if limit.as_object()?.len() > 1 {
            limits.push(limit);
        }
    }
    Some((
        CodexSessionSummary {
            timestamp_ms,
            tokens,
            limits,
        },
        cumulative,
    ))
}

// Read backwards: a session's final token_count already includes earlier turns.
// Skip large transcript records without holding the whole file in memory.
fn read_codex_session_summary(path: &Path) -> Option<CodexSessionSummary> {
    use std::io::{Read, Seek, SeekFrom};
    const MAX_LINE: usize = 1024 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let mut offset = file.metadata().ok()?.len();
    let mut chunk = vec![0; 64 * 1024];
    let mut line = Vec::new();
    let mut oversized = false;
    // Some older logs only have per-turn deltas. Stop at the first cumulative
    // total and add only newer deltas, retaining the latest limits and timestamp.
    let mut latest: Option<CodexSessionSummary> = None;
    let mut consume = |line: &mut [u8]| {
        line.reverse();
        let Some((entry, cumulative)) = codex_session_summary(line) else {
            return false;
        };
        if let Some(summary) = &mut latest {
            summary.tokens = summary.tokens.saturating_add(entry.tokens);
        } else {
            latest = Some(entry);
        }
        cumulative
    };
    while offset > 0 {
        let len = offset.min(chunk.len() as u64) as usize;
        offset -= len as u64;
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut chunk[..len]).ok()?;
        for &byte in chunk[..len].iter().rev() {
            if byte == b'\n' {
                if !oversized && !line.is_empty() && consume(&mut line) {
                    return latest;
                }
                line.clear();
                oversized = false;
            } else if line.len() < MAX_LINE {
                line.push(byte);
            } else {
                oversized = true;
            }
        }
    }
    if !oversized && !line.is_empty() {
        consume(&mut line);
    }
    latest
}

fn scan_codex_local_usage_lines(codex_home: &Path) -> (Vec<Value>, Option<String>, Vec<Value>) {
    let mut files = Vec::new();
    let cutoff = SystemTime::now() - Duration::from_secs(30 * 86_400);
    for entry in walkdir::WalkDir::new(codex_home.join("sessions"))
        .max_depth(5)
        .into_iter()
        .flatten()
    {
        if entry.file_type().is_file() && entry.path().extension().is_some_and(|ext| ext == "jsonl")
        {
            if let Some(modified) = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .filter(|t| *t >= cutoff)
            {
                files.push((modified, entry.into_path()));
            }
        }
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    let now = now_ms();
    let mut totals = [0u64; 3];
    let mut latest: Option<CodexSessionSummary> = None;
    for (_, path) in files.into_iter().take(2000) {
        let Some(summary) = read_codex_session_summary(&path) else {
            continue;
        };
        if summary.timestamp_ms < now - 30 * 86_400_000 {
            continue;
        }
        for (total, days) in totals.iter_mut().zip([1, 7, 30]) {
            if summary.timestamp_ms >= now - days * 86_400_000 {
                *total = total.saturating_add(summary.tokens);
            }
        }
        if latest
            .as_ref()
            .map_or(true, |prev| summary.timestamp_ms > prev.timestamp_ms)
        {
            latest = Some(summary);
        }
    }
    let Some(latest) = latest else {
        return (vec![], None, vec![]);
    };
    let stamp = DateTime::from_timestamp_millis(latest.timestamp_ms)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    (
        build_token_lines(totals[0], totals[1], totals[2]),
        stamp,
        latest.limits,
    )
}

fn build_token_lines(t24: u64, t7: u64, t30: u64) -> Vec<Value> {
    let mut lines = Vec::new();
    if t24 > 0 {
        lines.push(json!({ "label": "24h", "value": format_tokens(t24) }));
    }
    if t7 > 0 {
        lines.push(json!({ "label": "7d", "value": format_tokens(t7) }));
    }
    if t30 > 0 {
        lines.push(json!({ "label": "30d", "value": format_tokens(t30) }));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refreshed_sign_in_stays_private_and_keeps_its_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("saint-sign-in-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (shared, linked) = (dir.join("shared.json"), dir.join("auth.json"));
        std::fs::write(&shared, "{}").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&shared, &linked).unwrap();
        save_sign_in(&linked, &json!({ "tokens": { "refresh_token": "next" } })).await;
        assert!(linked.is_symlink());
        let saved: Value = serde_json::from_slice(&std::fs::read(&shared).unwrap()).unwrap();
        assert_eq!(saved["tokens"]["refresh_token"], "next");
        let mode = std::fs::metadata(&shared).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_codex_reset_is_offered_only_near_a_limit() {
        let usage = |used: Value| json!({"accountId":"a","rateLimitResetCredits":{"availableCount":1},"rateLimits":{"primary":{"usedPercent":used}}});
        let can_use = |usage: Value| parse_codex_reset_credits(&usage).unwrap()["canUse"].clone();
        assert_eq!(can_use(usage(json!(89))), false);
        assert_eq!(can_use(usage(json!(90))), true);
        assert_eq!(can_use(usage(Value::Null)), Value::Null);
        // Only the ordinary limit counts.
        let mut other = usage(json!(99));
        other["rateLimitsByLimitId"] = json!({"other":{"primary":{"usedPercent":99}}});
        assert_eq!(can_use(other), Value::Null);
    }

    #[tokio::test]
    async fn usage_is_read_with_the_sign_in_of_its_own_account_only() {
        use crate::rpc::server_and_provider::{save_settings, tests::isolated_state};
        let (state, root) = isolated_state();
        std::fs::create_dir_all(&state.config.state_dir).unwrap();
        let settings = json!({
            "providers": { "codex": { "accounts": [{ "id": "work" }] } },
            "providerInstances": {
                "claude_two": { "driver": "claudeAgent" },
                "agy_two": { "driver": "antigravity" },
                "oc_two": { "driver": "opencode" },
            },
        });
        save_settings(&state, &settings).unwrap();
        let targets = resolve_usage_targets(&state, None);
        let home = |id: &str| {
            let target = targets.iter().find(|target| target.instance_id == id);
            target.unwrap_or_else(|| panic!("{id}")).home_path.clone()
        };
        for (id, own) in [("claudeAgent", "claude_two"), ("codex", "work")] {
            assert_eq!(home(id), None);
            let own = home(own).unwrap();
            assert!(Path::new(&own).starts_with(&state.config.base_dir), "{own}");
            let paths = [
                claude_credential_paths(&root, Some(&own)),
                codex_credential_paths(&root, Some(&own)),
            ];
            for path in paths.concat() {
                assert!(path.starts_with(&own), "{}", path.display());
            }
        }
        assert!(home("agy_two").unwrap().ends_with(".gemini"));
        assert!(home("oc_two").unwrap().ends_with("opencode"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn usage_invalidation_detaches_inflight_requests_without_blocking_other_accounts() {
        let runtime = ProviderUsageRuntime::new();
        let old = snapshot_slot(&runtime.cache, "codex:first".into()).await;
        let second = snapshot_slot(&runtime.cache, "codex:second".into()).await;
        let _inflight = old.lock().await;
        let same = snapshot_slot(&runtime.cache, "codex:first".into()).await;
        assert!(same.try_lock().is_err());
        assert!(second.try_lock().is_ok());
        runtime.invalidate_provider("codex").await;
        let fresh = snapshot_slot(&runtime.cache, "codex:first".into()).await;
        assert!(!Arc::ptr_eq(&old, &fresh));
        assert!(fresh.try_lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn transcript_usage_deduplicates_requests_and_steps_per_session() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let now = Utc::now() - chrono::Duration::minutes(1);
        let stamp = |days| {
            (now - chrono::Duration::days(days))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let dir = tmp.join(".claude/projects/sample");
        std::fs::create_dir_all(&dir).unwrap();
        let assistant = json!({"type":"assistant","timestamp":stamp(0),"sessionId":"one","requestId":"req","message":{"usage":{"input_tokens":1,"output_tokens":2,"cache_creation_input_tokens":3,"cache_read_input_tokens":4}}});
        let tool = json!({"type":"user","timestamp":stamp(3),"sessionId":"one","uuid":"req","toolUseResult":{"usage":{"total_tokens":20,"input_tokens":1}}});
        let mut second = assistant.clone();
        second["sessionId"] = json!("two");
        second["timestamp"] = json!(stamp(15));
        std::fs::write(
            dir.join("sample.jsonl"),
            format!(
                "{assistant}\n{assistant}\n{tool}\n{tool}\n{{bad\n{}\n{second}",
                "x".repeat(1024 * 1024 + 2)
            ),
        )
        .unwrap();
        let claude = get_provider_usage_snapshot(state.clone(), "claudeAgent", None)
            .await
            .unwrap();
        assert_eq!(claude["usageLines"], json!(build_token_lines(10, 30, 40)));
        assert_eq!(claude["updatedAt"], stamp(0));
        let home = tmp.join("other");
        let logs = home.join("antigravity-cli/brain/sample/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let step = json!({"created_at":stamp(0),"step_index":0,"conversation_id":"one","input_tokens":1,"usage":{"outputTokens":2,"cachedReadTokens":3,"cache_write_tokens":4,"thoughtTokens":5,"totalTokens":999}});
        let other =
            json!({"created_at":stamp(2),"step_index":0,"conversationId":"two","totalTokens":30});
        let old = json!({"timestamp":stamp(31),"total_tokens":80});
        std::fs::write(
            logs.join("transcript.jsonl"),
            format!("{step}\n{step}\n{other}\n{old}"),
        )
        .unwrap();
        assert!(
            get_provider_usage_snapshot(state.clone(), "antigravity", None)
                .await
                .is_none()
        );
        let agy =
            get_provider_usage_snapshot(state, "antigravity", Some(home.to_str().unwrap().into()))
                .await
                .unwrap();
        assert_eq!(agy["usageLines"], json!(build_token_lines(15, 45, 45)));
        assert_eq!(agy["updatedAt"], stamp(0));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn live_cache_detects_file_account_changes_before_expiry() {
        let (_state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let path = tmp.join("auth.json");
        let stamps = || credential_stamps(vec![path.clone()]);
        std::fs::write(&path, "{}").unwrap();
        let cached = CachedSnapshot {
            snapshot: None,
            fetched_at: Instant::now(),
            ttl: CACHE_TTL_OK,
            credentials: stamps().await.unwrap(),
        };
        let now = Instant::now();
        assert!(cached.can_reuse(stamps().await.ok().as_deref(), now, false));
        assert!(!cached.can_reuse(None, now, false));
        std::fs::write(&path, "{ \"account\": 2 }").unwrap();
        assert!(!cached.can_reuse(stamps().await.ok().as_deref(), now, false));
        std::fs::remove_file(&path).unwrap();
        assert!(!cached.can_reuse(stamps().await.ok().as_deref(), now, false));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn codex_archive_uses_final_totals_latest_limits_and_separate_home_ttls() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let home = tmp.join(".codex");
        let sessions = home.join("sessions/2026/01/01");
        std::fs::create_dir_all(&sessions).unwrap();
        let now = Utc::now() - chrono::Duration::minutes(1);
        let stamp = |days| {
            (now - chrono::Duration::days(days))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let entry = |days, tokens: u64| {
            json!({
                "type":"event_msg","timestamp":stamp(days),"payload":{"type":"token_count",
                "info":{"total_token_usage":{"total_tokens":tokens},"last_token_usage":{"total_tokens":3}},
                "rate_limits":{"primary":{"used_percent":25.5,"window_minutes":300,"resets_at":stamp(-1)},
                "secondary":{"usedPercent":40,"windowMinutes":10080}}}
            })
        };
        let first = sessions.join("one.jsonl");
        std::fs::write(
            &first,
            format!(
                "{}\n{}\n{}\n{{bad\n{}\n",
                entry(0, 7),
                entry(0, 20),
                "x".repeat(1024 * 1024 + 1),
                json!({"type":"event_msg","payload":{"type":"token_count"}})
            ),
        )
        .unwrap();
        std::fs::write(sessions.join("two.jsonl"),json!({"type":"event_msg","payload":{
            "type":"token_count","timestamp":stamp(2),"info":{"totalTokenUsage":{"totalTokens":30}}
        }}).to_string()).unwrap();
        std::fs::write(sessions.join("three.jsonl"), entry(14, 11).to_string()).unwrap();
        std::fs::write(sessions.join("old.jsonl"), entry(40, 100).to_string()).unwrap();
        let snapshot = || get_provider_usage_snapshot(state.clone(), "codex", None);
        let cached = snapshot().await.unwrap();
        assert_eq!(cached["updatedAt"], stamp(0));
        assert_eq!(
            cached["limits"],
            json!([
                {"window":"5h","usedPercent":25.5,"windowDurationMins":300,"resetsAt":stamp(-1)},
                {"window":"Weekly","usedPercent":40.0,"windowDurationMins":10080}
            ])
        );
        assert_eq!(cached["usageLines"], json!(build_token_lines(20, 50, 61)));
        std::fs::write(&first, entry(0, 42).to_string()).unwrap();
        let other = tmp.join("other");
        std::fs::create_dir_all(other.join("sessions")).unwrap();
        let mut delta = entry(0, 9);
        delta["payload"]["info"]["total_token_usage"] = Value::Null;
        std::fs::write(
            other.join("sessions/other.jsonl"),
            format!("{delta}\n{delta}\n{delta}"),
        )
        .unwrap();
        let alternate = get_provider_usage_snapshot(
            state.clone(),
            "codex",
            Some(other.to_str().unwrap().into()),
        )
        .await
        .unwrap();
        assert_eq!(alternate["usageLines"][0]["value"], "9 tokens");
        assert_eq!(snapshot().await.unwrap(), cached);
        let slot = snapshot_slot(&state.provider_usage.local_archive_cache, "codex:".into()).await;
        slot.lock().await.as_mut().unwrap().fetched_at -= LOCAL_ARCHIVE_CACHE_TTL;
        assert_eq!(
            snapshot().await.unwrap()["usageLines"],
            json!(build_token_lines(42, 72, 83))
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn local_archive_cache_distinguishes_absence_and_invalidates_per_provider() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let snapshot = || get_provider_usage_snapshot(state.clone(), "claudeAgent", None);
        assert!(snapshot().await.is_none());
        assert!(get_provider_usage_snapshot(state.clone(), "cursor", None)
            .await
            .is_none());
        let dir = tmp.join(".claude/projects");
        std::fs::create_dir_all(&dir).unwrap();
        let stamp = now_ms() / 1000 - 3600;
        let timestamp = iso_from_unix_seconds(stamp as f64).unwrap();
        std::fs::write(
            dir.join("test.jsonl"),
            json!({"timestamp":timestamp,"message":{"usage":{"input_tokens":12}}}).to_string(),
        )
        .unwrap();
        state.provider_usage.invalidate_provider("codex").await;
        assert!(snapshot().await.is_none());
        state
            .provider_usage
            .invalidate_provider("claudeAgent")
            .await;
        let (first, second) = tokio::join!(snapshot(), snapshot());
        assert_eq!(first, second);
        let row = first.unwrap();
        assert_eq!(row["updatedAt"], timestamp);
        assert_eq!(row["source"], "claude-project-transcripts");
        assert_eq!(row["usageLines"][0]["value"], "12 tokens");
        assert!(row.get("instanceId").is_none());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_usage_comes_from_the_cli_alone() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok_and(|v| !v.trim().is_empty()) {
            return;
        }
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let own = tmp.join("own");
        std::fs::create_dir_all(&own).unwrap();
        let login = json!({ "claudeAiOauth": { "accessToken": "valid", "refreshToken": "r",
            "expiresAt": 4_102_444_800_000_i64, "scopes": ["user:profile"], "subscriptionType": "team" } });
        std::fs::write(own.join(".credentials.json"), login.to_string()).unwrap();
        let cli = tmp.join("claude");
        let write_cli = |limits: &str| {
            let script = format!(
                r#"#!/bin/sh
while read -r line; do
  case "$line" in *get_usage*)
    echo '{{"type":"control_response","response":{{"subtype":"success","request_id":"saint-discovery-usage","response":{limits}}}}}';;
  esac
done
"#
            );
            std::fs::write(&cli, script).unwrap();
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let mut settings = crate::rpc::server_and_provider::load_settings(&state);
        settings["providers"]["claudeAgent"]["binaryPath"] = json!(cli);
        crate::rpc::server_and_provider::save_settings(&state, &settings).unwrap();
        let target = UsageTarget {
            provider: "claudeAgent".into(),
            instance_id: "claudeAgent".into(),
            home_path: Some(own.to_string_lossy().into_owned()),
            env_overrides: HashMap::new(),
        };
        write_cli(
            r#"{"subscription_type":"team","rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":19},"seven_day":{"utilization":39}}}"#,
        );
        let usage = fetch_claude_usage(&state, &target).await;
        assert_eq!(usage["status"], "ok");
        assert_eq!(usage["planName"], "Team");
        assert_eq!(usage["limits"][0]["usedPercent"], 19.0);
        assert_eq!(usage["limits"][1]["window"], "Weekly");
        write_cli(r#"{"rate_limits_available":false,"rate_limits":null}"#);
        let usage = fetch_claude_usage(&state, &target).await;
        assert_eq!(usage["status"], "needs-auth");
        // Limits that could not be read are not a missing sign-in.
        write_cli(r#"{"rate_limits_available":true,"rate_limits":null}"#);
        let usage = fetch_claude_usage(&state, &target).await;
        assert_eq!(usage["status"], "error");

        // A login that cannot be renewed is asked about once, until it changes.
        let expired = r#"#!/bin/sh
echo x >> "$0.log"
echo '{"type":"result","is_error":true,"result":"its sign-in token was still being refreshed"}'
exit 1
"#;
        std::fs::write(&cli, expired).unwrap();
        let starts = || {
            let log = std::fs::read_to_string(tmp.join("claude.log")).unwrap();
            log.lines().count()
        };
        for _ in 0..2 {
            let usage = fetch_claude_usage(&state, &target).await;
            assert_eq!(usage["status"], "needs-auth");
            assert_eq!(starts(), 1);
        }
        let mut login = login;
        login["claudeAiOauth"]["refreshToken"] = json!("new");
        std::fs::write(own.join(".credentials.json"), login.to_string()).unwrap();
        fetch_claude_usage(&state, &target).await;
        assert_eq!(starts(), 2);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_accounts_are_asked_rarely_and_one_after_another() {
        use crate::rpc::server_and_provider::{
            load_settings, save_settings, tests::isolated_state,
        };
        use std::os::unix::fs::PermissionsExt;
        let set = |name: &str| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
        if set("CLAUDE_CODE_OAUTH_TOKEN") || set("SAINT_PROVIDERS") {
            return;
        }
        let (state, tmp) = isolated_state();
        let cli = tmp.join("claude");
        let script = r#"#!/bin/sh
echo start >> "$0.log"
mkdir "$0.busy" || echo overlap >> "$0.log"
sleep 0.3
rmdir "$0.busy"
while read -r line; do
  case "$line" in *get_usage*)
    echo '{"type":"control_response","response":{"subtype":"success","request_id":"saint-discovery-usage","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":19}}}}}';;
  esac
done
"#;
        std::fs::write(&cli, script).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut settings = load_settings(&state);
        settings["providers"]["claudeAgent"]["binaryPath"] = json!(cli);
        settings["providerInstances"] = json!({
            "claude_two": { "driver": "claudeAgent" },
            "claude_three": { "driver": "claudeAgent" },
        });
        save_settings(&state, &settings).unwrap();
        let ask = |force| list_provider_usage(state.clone(), force, Some("claudeAgent".into()));
        // Refresh pressed right after a check answers from that check.
        for force in [false, false, true] {
            let rows = ask(force).await;
            assert_eq!(rows.len(), 3);
            assert!(rows.iter().all(|row| row["status"] == "ok"), "{rows:?}");
            let log = std::fs::read_to_string(tmp.join("claude.log")).unwrap();
            assert_eq!(log, "start\n".repeat(3));
        }

        // Switched off, not even the cached rows are left.
        settings["claudeUsageChecksEnabled"] = json!(false);
        save_settings(&state, &settings).unwrap();
        assert!(ask(true).await.is_empty());
        let log = std::fs::read_to_string(tmp.join("claude.log")).unwrap();
        assert_eq!(log.lines().count(), 3);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn claude_values_stand_in_for_an_hour() {
        let read = |minutes| {
            let at = Utc::now() - chrono::Duration::minutes(minutes);
            json!({ "status": "ok", "updatedAt": at.to_rfc3339(), "limits": [1] })
        };
        let last = last_claude_values(&read(20)).unwrap();
        assert_eq!(
            (&last["stale"], &last["limits"]),
            (&json!(true), &json!([1]))
        );
        assert_eq!(last_claude_values(&read(61)), None);
        assert_eq!(last_claude_values(&json!({ "status": "error" })), None);
    }

    #[test]
    fn usage_targets_include_every_enabled_provider_without_path_checks() {
        if std::env::var("SAINT_PROVIDERS").is_ok_and(|v| !v.trim().is_empty()) {
            return;
        }
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        assert!(state.config.settings_path.starts_with(&tmp));
        let mut settings = crate::rpc::server_and_provider::load_settings(&state);
        settings["providers"]["opencode"] = json!({ "enabled": false });
        crate::rpc::server_and_provider::save_settings(&state, &settings).unwrap();
        let providers: Vec<String> = resolve_usage_targets(&state, None)
            .into_iter()
            .filter(|t| t.provider == t.instance_id)
            .map(|t| t.provider)
            .collect();
        for p in ["codex", "claudeAgent", "antigravity"] {
            assert!(
                providers.iter().any(|x| x == p),
                "{p} missing from {providers:?}"
            );
        }
        assert!(!providers.iter().any(|x| x == "opencode"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parses_claude_usage_windows_and_extra_usage() {
        let body = json!({
            "five_hour": { "utilization": 42.5, "resets_at": "2026-12-18T12:00:00Z" },
            "seven_day": { "utilization": 18.0, "resets_at": "2026-12-25T00:00:00Z" },
            "limits": [
                {
                    "kind": "weekly_scoped",
                    "percent": 27,
                    "resets_at": "2026-12-25T00:00:00Z",
                    "scope": { "model": { "display_name": "Sonnet" } }
                }
            ],
            "extra_usage": { "is_enabled": true, "used_credits": 1250, "monthly_limit": 5000 }
        });
        let snap =
            parse_claude_usage_response(&body, Some("Max (5x)".into()), "claudeAgent", vec![]);
        assert_eq!(snap["status"], "ok");
        assert_eq!(snap["planName"], "Max (5x)");
        let limits = snap["limits"].as_array().unwrap();
        assert_eq!(limits.len(), 3);
        assert_eq!(limits[0]["window"], "5h");
        assert_eq!(limits[0]["usedPercent"], 42.5);
        assert_eq!(limits[1]["window"], "Weekly");
        assert_eq!(limits[2]["window"], "Sonnet");
        assert_eq!(snap["usageLines"][0]["value"], "$12.50 of $50.00");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn antigravity_usage_is_read_by_agy_and_only_on_refresh() {
        use crate::rpc::server_and_provider::{
            load_settings, save_settings, tests::isolated_state,
        };
        use std::os::unix::fs::PermissionsExt;
        let set = |name: &str| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
        if set("GEMINI_API_KEY") || set("SAINT_PROVIDERS") {
            return;
        }
        let (state, tmp) = isolated_state();
        let cli = tmp.join("agy");
        let write_cli = |version: &str, usage: &str| {
            let script = format!(
                r#"#!/bin/sh
if [ "$1" = --version ]; then echo {version}; exit; fi
echo "$*" >> "$0.log"
{usage}
"#
            );
            std::fs::write(&cli, script).unwrap();
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let asked = || std::fs::read_to_string(tmp.join("agy.log")).unwrap_or_default();
        let mut settings = load_settings(&state);
        settings["providers"]["antigravity"]["binaryPath"] = json!(cli);
        save_settings(&state, &settings).unwrap();
        let ask = |refresh| {
            let rows = list_provider_usage(state.clone(), refresh, Some("antigravity".into()));
            async { rows.await.remove(0) }
        };

        write_cli("1.5.21", "exit 1");
        assert_eq!(ask(false).await["status"], "needs-auth");
        let old = ask(true).await;
        assert_eq!(old["status"], "error");
        assert!(old["detail"].as_str().unwrap().contains("1.5.22"));
        assert_eq!(asked(), "");

        state
            .provider_usage
            .invalidate_provider("antigravity")
            .await;
        write_cli(
            "1.6.4",
            r#"echo '{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"buckets":[{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.9,"reset_time":"2999-01-01T00:00:00Z"},{"id":"gemini-5h","remaining_fraction":0.72},{"id":"3p-5h","remaining_fraction":0.1}]}]}}}'"#,
        );
        assert_eq!(ask(false).await["limits"], json!([]));
        assert_eq!(asked(), "");
        // A second Refresh right away and the app's own polling answer from the first.
        for refresh in [true, true, false] {
            let usage = ask(refresh).await;
            assert_eq!(usage["status"], "ok");
            assert_eq!(usage["limits"][0]["window"], "5h");
            assert_eq!(usage["limits"][0]["usedPercent"], 28.0);
            assert_eq!(usage["limits"][1]["usedPercent"], 10.0);
            assert_eq!(usage["limits"].as_array().unwrap().len(), 2);
            assert_eq!(asked(), "usage --json\n");
        }

        state
            .provider_usage
            .invalidate_provider("antigravity")
            .await;
        write_cli(
            "1.6.4",
            "echo 'Error: Please sign in to view account usage.' >&2; exit 1",
        );
        assert_eq!(ask(true).await["status"], "needs-auth");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn an_old_antigravity_reading_says_so_and_drops_windows_that_started_anew() {
        let at = |hours| (Utc::now() + chrono::Duration::hours(hours)).to_rfc3339();
        let reading = json!({ "usageLines": [], "limits": [
            { "window": "5h", "resetsAt": at(-1) }, { "window": "Weekly", "resetsAt": at(9) },
        ] });
        let aged = aged_agy_reading(&reading, Duration::from_secs(2 * 60 * 60 + 5));
        assert_eq!(aged["limits"].as_array().unwrap().len(), 1);
        assert_eq!(aged["limits"][0]["window"], "Weekly");
        assert_eq!(aged["usageLines"][0]["value"], "2 h ago");
    }
}
