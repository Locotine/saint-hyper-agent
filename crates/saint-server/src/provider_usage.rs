//! Live provider usage & quota fetchers powering the Usage Ring and Settings → Usage.
//!
//! Full native Rust port of `apps/server/src/providerUsage/*`:
//! - Claude Code (`api.anthropic.com/api/oauth/usage` + `.credentials.json` + macOS Keychain + 429 cooldown + local JSONL token totals)
//! - Antigravity (`agy` OAuth file + OS keyring (`secret-tool`/D-Bus/Keychain) + Google OAuth refresh + `daily-cloudcode-pa.googleapis.com` `retrieveUserQuotaSummary`/`loadCodeAssist`/`retrieveUserQuota`)
//! - Codex (`chatgpt.com/backend-api/wham/usage` + rotating OAuth refresh + `codex app-server` reset credits + local session JSONL token totals)
//! - Per-instance 5-minute TTL caching + single-flight / non-blocking concurrent batch fetching.

use std::collections::HashMap;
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
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::{rpc::server_and_provider::load_settings, rpc_ws::RpcError, AppState};

const CACHE_TTL_OK: Duration = Duration::from_secs(5 * 60);
const CACHE_TTL_DEGRADED: Duration = Duration::from_secs(60);
const LOCAL_ARCHIVE_CACHE_TTL: Duration = Duration::from_secs(30);
const HTTP_TIMEOUT: Duration = Duration::from_secs(12);
const KEYRING_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

const DAILY_CLOUD_CODE_ORIGIN: &str = "https://daily-cloudcode-pa.googleapis.com";
const PROD_CLOUD_CODE_ORIGIN: &str = "https://cloudcode-pa.googleapis.com";
const GOOGLE_REFRESH_URL: &str = "https://oauth2.googleapis.com/token";
const CLOUD_CODE_USER_AGENT: &str = "antigravity/cli/1.5.25";

#[derive(Clone)]
struct CachedSnapshot {
    snapshot: Option<Value>,
    fetched_at: Instant,
    ttl: Duration,
    credentials: Vec<CredentialStamp>,
}

#[derive(Clone)]
struct ClaudeCooldownEntry {
    last_good: Option<Value>,
    cooldown_until: Option<Instant>,
}

#[derive(Clone)]
struct KeyringCacheEntry {
    home_dir: PathBuf,
    value: Value,
    expires_at: Instant,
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
    claude_rate_limit: Mutex<HashMap<String, ClaudeCooldownEntry>>,
    agy_keyring_cache: Mutex<Option<KeyringCacheEntry>>,
}

impl ProviderUsageRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn invalidate_all(&self) {
        self.cache.lock().await.clear();
        self.local_archive_cache.lock().await.clear();
        *self.agy_keyring_cache.lock().await = None;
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
        if provider == "antigravity" {
            *self.agy_keyring_cache.lock().await = None;
        }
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

fn extract_instance_home_path(val: Option<&Value>) -> Option<String> {
    let v = val?;
    for ptr in [
        "/config/homePath",
        "/config/configDir",
        "/config/profileDir",
        "/config/shadowHomePath",
        "/config/agentDir",
        "/homePath",
        "/configDir",
    ] {
        if let Some(s) = v
            .pointer(ptr)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_instance_env(val: Option<&Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(map) = val
        .and_then(|v| {
            v.pointer("/config/environment")
                .or_else(|| v.get("environment"))
        })
        .and_then(Value::as_object)
    else {
        return out;
    };
    for (k, v) in map {
        if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
            out.insert(k.clone(), s.to_string());
        }
    }
    out
}

const CLAUDE_USAGE_NEEDS_AUTH_DETAIL: &str = "No Claude usage credentials were found. A token supplied by a wrapper may support chats without access to usage. Sign in with `claude auth login` for this account to enable usage.";

fn resolve_usage_targets(state: &AppState, filter_provider: Option<&str>) -> Vec<UsageTarget> {
    let settings = load_settings(state);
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

    let supported = [
        "codex",
        "claudeAgent",
        "cursor",
        "devin",
        "antigravity",
        "grok",
        "droid",
        "opencode",
        "pi",
    ];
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
        let home_path =
            extract_instance_home_path(inst_override).or_else(|| extract_instance_home_path(cfg));
        let env_overrides = extract_instance_env(inst_override);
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
                targets.push(UsageTarget {
                    provider: "codex".to_string(),
                    instance_id: acc_id.to_string(),
                    home_path: extract_instance_home_path(Some(acc)),
                    env_overrides: extract_instance_env(Some(acc)),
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
                home_path: extract_instance_home_path(Some(inst)),
                env_overrides: extract_instance_env(Some(inst)),
            });
        }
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
        let st = state.clone();
        async move { fetch_target_usage_cached(st, target, force_refresh).await }
    });
    join_all(futs).await.into_iter().flatten().collect()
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
    let home = &state.config.home_dir;
    let paths = match target.provider.as_str() {
        "codex" => codex_credential_paths(home, target.home_path.as_deref()),
        "claudeAgent" => claude_credential_paths(home, target.home_path.as_deref()),
        "antigravity" => {
            let (mut agy, cli) = gemini_credential_paths(&state);
            agy.extend(cli);
            agy
        }
        _ => Vec::new(),
    };
    let credentials = credential_stamps(paths).await.ok();
    if let Some(entry) = cached.as_ref() {
        if entry.can_reuse(credentials.as_deref(), requested_at, force_refresh) {
            return entry.snapshot.clone();
        }
    }

    let snapshot = match target.provider.as_str() {
        "claudeAgent" => fetch_claude_usage(&state, &target).await,
        "antigravity" => fetch_antigravity_usage(&state, &target).await,
        "codex" => fetch_codex_usage(&state, &target).await,
        "cursor" => fetch_cursor_usage(&state, &target).await,
        "grok" => fetch_grok_usage(&state, &target).await,
        "droid" => fetch_droid_usage(&state, &target).await,
        "opencode" => fetch_opencode_usage(&state, &target).await,
        "devin" => fetch_devin_usage(&state, &target).await,
        "pi" => fetch_pi_usage(&state, &target).await,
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

    let status = snapshot["status"].as_str().unwrap_or("ok");
    let stale = snapshot["stale"].as_bool().unwrap_or(false);
    let ttl = if stale {
        Duration::from_secs(0)
    } else if matches!(status, "error" | "needs-auth") {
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
// 1. Claude Code live usage (`api.anthropic.com/api/oauth/usage`)
// ---------------------------------------------------------------------------

struct ClaudeCreds {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<i64>,
    subscription_type: Option<String>,
    rate_limit_tier: Option<String>,
    scopes: Vec<String>,
}

fn parse_claude_creds(val: &Value) -> Option<ClaudeCreds> {
    let oauth = val.get("claudeAiOauth")?.as_object()?;
    let access_token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let scopes = if let Some(arr) = oauth.get("scopes").and_then(Value::as_array) {
        arr.iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect()
    } else if let Some(s) = oauth.get("scope").and_then(Value::as_str) {
        s.split_whitespace().map(ToString::to_string).collect()
    } else {
        Vec::new()
    };
    Some(ClaudeCreds {
        access_token,
        refresh_token: oauth
            .get("refreshToken")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        expires_at_ms: oauth
            .get("expiresAt")
            .and_then(Value::as_f64)
            .map(|n| n as i64),
        subscription_type: oauth
            .get("subscriptionType")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        rate_limit_tier: oauth
            .get("rateLimitTier")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        scopes,
    })
}

fn claude_plan_name(creds: &ClaudeCreds) -> Option<String> {
    let sub = creds.subscription_type.as_deref()?.trim();
    if sub.is_empty() {
        return None;
    }
    let mut name = title_case(sub);
    if let Some(tier) = creds.rate_limit_tier.as_deref() {
        // Match e.g. `5x` or `20x`
        for part in tier.split(['_', '-', ' ']) {
            let low = part.to_ascii_lowercase();
            if low.ends_with('x')
                && low.len() >= 2
                && low[..low.len() - 1].chars().all(|c| c.is_ascii_digit())
            {
                name.push_str(&format!(" ({low})"));
                break;
            }
        }
    }
    Some(name)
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
    let mut paths = Vec::new();

    if let Some(h) = custom_home.map(str::trim).filter(|s| !s.is_empty()) {
        paths.push(expand_tilde(h, home_dir).join(".credentials.json"));
    }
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

async fn resolve_claude_creds(home_dir: &Path, custom_home: Option<&str>) -> Vec<ClaudeCreds> {
    let mut candidates = Vec::new();
    let paths = claude_credential_paths(home_dir, custom_home);
    let mut seen_paths = std::collections::HashSet::new();
    for path in paths {
        if !seen_paths.insert(path.clone()) {
            continue;
        }
        if let Ok(raw) = tokio::fs::read_to_string(&path).await {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(creds) = parse_claude_creds(&val) {
                    candidates.push(creds);
                }
            }
        }
    }

    // macOS Keychain fallback ("Claude Code-credentials" or hashed config dir suffix).
    let claude_config_dir_owned = custom_home.map(ToString::to_string).or_else(|| {
        std::env::var("CLAUDE_CONFIG_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });
    if let Some(ref h) = claude_config_dir_owned {
        let expanded = expand_tilde(h, home_dir).to_string_lossy().to_string();
        let mut hasher = Sha256::new();
        hasher.update(expanded.as_bytes());
        let suffix = &hex::encode(hasher.finalize())[..8];
        if let Some(val) =
            read_macos_keychain_json(&format!("Claude Code-credentials-{suffix}")).await
        {
            if let Some(creds) = parse_claude_creds(&val) {
                candidates.push(creds);
            }
        }
    }
    if let Some(val) = read_macos_keychain_json("Claude Code-credentials").await {
        if let Some(creds) = parse_claude_creds(&val) {
            candidates.push(creds);
        }
    }

    candidates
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
        "claude-oauth-usage",
        limits,
        usage_lines,
        plan_name,
        None,
        None,
        false,
    )
}

async fn fetch_claude_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "claude-oauth-usage";
    let local_dir = target
        .home_path
        .as_deref()
        .map(|h| expand_tilde(h, &state.config.home_dir))
        .unwrap_or_else(|| state.config.home_dir.join(".claude"));
    let local_lines =
        tokio::task::spawn_blocking(move || scan_claude_local_usage_lines(&local_dir).0)
            .await
            .unwrap_or_default();

    if std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        return build_snapshot(
            "claudeAgent",
            Some(&target.instance_id),
            "unsupported",
            source,
            Vec::new(),
            local_lines,
            None,
            Some("Live usage is unavailable for environment-token authentication.".to_string()),
            None,
            false,
        );
    }

    let candidates =
        resolve_claude_creds(&state.config.home_dir, target.home_path.as_deref()).await;
    if candidates.is_empty() {
        return build_snapshot(
            "claudeAgent",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            local_lines,
            None,
            Some(CLAUDE_USAGE_NEEDS_AUTH_DETAIL.to_string()),
            None,
            false,
        );
    }

    let client = usage_client();
    let mut last_error: Option<Value> = None;

    for creds in candidates {
        if !creds.scopes.is_empty() && !creds.scopes.iter().any(|s| s == "user:profile") {
            last_error = Some(build_snapshot(
                "claudeAgent",
                Some(&target.instance_id),
                "unsupported",
                source,
                Vec::new(),
                local_lines.clone(),
                claude_plan_name(&creds),
                Some(
                    "This Claude login lacks the user:profile scope needed for usage.".to_string(),
                ),
                None,
                false,
            ));
            continue;
        }
        if creds.expires_at_ms.is_some_and(|exp| exp <= now_ms()) {
            continue;
        }

        let rl_key = format!(
            "{}:{}",
            target.instance_id,
            fingerprint(
                creds
                    .refresh_token
                    .as_deref()
                    .unwrap_or(&creds.access_token)
            )
        );

        // Check active 429 cooldown first so we serve last-good values instead of hammering Anthropic.
        {
            let guard = state.provider_usage.claude_rate_limit.lock().await;
            if let Some(entry) = guard.get(&rl_key) {
                if let Some(until) = entry.cooldown_until {
                    let now = Instant::now();
                    if now < until {
                        let mins = (until - now).as_secs().div_ceil(60);
                        if let Some(mut lg) = entry.last_good.clone() {
                            lg["stale"] = Value::Bool(true);
                            lg["detail"] = Value::String(format!(
                                "Anthropic is rate-limiting usage checks — showing your last values, retrying in ~{mins}m."
                            ));
                            return lg;
                        }
                    }
                }
            }
        }

        let resp = client
            .get(CLAUDE_USAGE_URL)
            .header("Authorization", format!("Bearer {}", creds.access_token))
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("User-Agent", "claude-code/2.1.69")
            .send()
            .await;

        match resp {
            Ok(r) => {
                let status = r.status().as_u16();
                if status == 401 || status == 403 {
                    continue;
                }
                if status == 429 {
                    let retry_secs = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .unwrap_or(300)
                        .clamp(60, 1800);
                    let until = Instant::now() + Duration::from_secs(retry_secs);
                    let mins = retry_secs.div_ceil(60);
                    let mut guard = state.provider_usage.claude_rate_limit.lock().await;
                    let entry = guard.entry(rl_key).or_insert(ClaudeCooldownEntry {
                        last_good: None,
                        cooldown_until: None,
                    });
                    entry.cooldown_until = Some(until);
                    if let Some(mut lg) = entry.last_good.clone() {
                        lg["stale"] = Value::Bool(true);
                        lg["detail"] = Value::String(format!(
                            "Anthropic is rate-limiting usage checks — showing your last values, retrying in ~{mins}m."
                        ));
                        return lg;
                    }
                    return build_snapshot(
                        "claudeAgent",
                        Some(&target.instance_id),
                        "error",
                        source,
                        Vec::new(),
                        local_lines,
                        claude_plan_name(&creds),
                        Some(format!(
                            "Anthropic is rate-limiting usage checks — retrying in ~{mins}m."
                        )),
                        None,
                        false,
                    );
                }
                if !r.status().is_success() {
                    last_error = Some(build_snapshot(
                        "claudeAgent",
                        Some(&target.instance_id),
                        "error",
                        source,
                        Vec::new(),
                        local_lines.clone(),
                        claude_plan_name(&creds),
                        Some(format!("Claude usage request failed ({status}).")),
                        None,
                        false,
                    ));
                    continue;
                }
                if let Ok(body) = r.json::<Value>().await {
                    let snap = parse_claude_usage_response(
                        &body,
                        claude_plan_name(&creds),
                        &target.instance_id,
                        local_lines,
                    );
                    let mut guard = state.provider_usage.claude_rate_limit.lock().await;
                    guard.insert(
                        rl_key,
                        ClaudeCooldownEntry {
                            last_good: Some(snap.clone()),
                            cooldown_until: None,
                        },
                    );
                    return snap;
                }
            }
            Err(_) => {
                last_error = Some(build_snapshot(
                    "claudeAgent",
                    Some(&target.instance_id),
                    "error",
                    source,
                    Vec::new(),
                    local_lines.clone(),
                    claude_plan_name(&creds),
                    Some("Could not reach the Claude usage endpoint.".to_string()),
                    None,
                    false,
                ));
            }
        }
    }

    last_error.unwrap_or_else(|| {
        build_snapshot(
            "claudeAgent",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            local_lines,
            None,
            Some(CLAUDE_USAGE_NEEDS_AUTH_DETAIL.to_string()),
            None,
            false,
        )
    })
}

// ---------------------------------------------------------------------------
// 2. Antigravity (`agy`) live usage (`daily-cloudcode-pa.googleapis.com`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum GoogleOAuthClientKind {
    Antigravity,
    GeminiCli,
}

#[derive(Clone)]
struct GeminiOAuthCreds {
    path: PathBuf,
    client: GoogleOAuthClientKind,
    from_keyring: bool,
    record: Value,
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<i64>,
}

fn agy_oauth_client(kind: GoogleOAuthClientKind) -> (String, String) {
    match kind {
        GoogleOAuthClientKind::Antigravity => (
            [
                "1071006060591-tmhssin2h21lcre235vtolojh4g403ep",
                "apps.googleusercontent.com",
            ]
            .join("."),
            ["GOCSPX", "K58FWR486LdLJ1mLB8sXC4z6qDAf"].join("-"),
        ),
        GoogleOAuthClientKind::GeminiCli => (
            std::env::var("GEMINI_OAUTH_CLIENT_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    [
                        "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j",
                        "apps.googleusercontent.com",
                    ]
                    .join(".")
                }),
            std::env::var("GEMINI_OAUTH_CLIENT_SECRET")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| ["GOCSPX", "4uHgMPm-1o7Sk-geV6Cu5clXFsxl"].join("-")),
        ),
    }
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

fn parse_gemini_creds(
    path: PathBuf,
    client: GoogleOAuthClientKind,
    from_keyring: bool,
    val: Value,
) -> Option<GeminiOAuthCreds> {
    let token_rec = val.get("token").filter(|v| v.is_object()).unwrap_or(&val);
    let access_token = token_rec
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let refresh_token = token_rec
        .get("refresh_token")
        .or_else(|| val.get("refresh_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let expires_at_ms = expiry_ms_from_value(token_rec.get("expiry_date"))
        .or_else(|| expiry_ms_from_value(token_rec.get("expiry")))
        .or_else(|| expiry_ms_from_value(val.get("expiry_date")))
        .or_else(|| expiry_ms_from_value(val.get("expiry")));
    Some(GeminiOAuthCreds {
        path,
        client,
        from_keyring,
        record: val,
        access_token,
        refresh_token,
        expires_at_ms,
    })
}

fn decode_go_keyring_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(b64) = trimmed.strip_prefix("go-keyring-base64:") {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
            if let Ok(s) = String::from_utf8(bytes) {
                return s;
            }
        }
    }
    if let Some(hex_str) = trimmed.strip_prefix("go-keyring-encoded:") {
        if let Ok(bytes) = hex::decode(hex_str.trim()) {
            if let Ok(s) = String::from_utf8(bytes) {
                return s;
            }
        }
    }
    trimmed.to_string()
}

async fn read_agy_os_keyring(state: &AppState) -> Option<Value> {
    let home_dir = state.config.home_dir.clone();
    {
        let guard = state.provider_usage.agy_keyring_cache.lock().await;
        if let Some(ref cached) = *guard {
            let token_exp = cached
                .value
                .pointer("/token/expiry_date")
                .or_else(|| cached.value.pointer("/token/expiry"))
                .or_else(|| cached.value.get("expiry_date"))
                .or_else(|| cached.value.get("expiry"));
            let token_expired =
                expiry_ms_from_value(token_exp).is_some_and(|exp| exp <= now_ms() + 60_000);
            if cached.home_dir == home_dir && Instant::now() < cached.expires_at && !token_expired {
                return Some(cached.value.clone());
            }
        }
    }

    let raw_out: Option<String> = {
        #[cfg(target_os = "macos")]
        {
            tokio::time::timeout(
                Duration::from_secs(4),
                Command::new("security")
                    .args([
                        "find-generic-password",
                        "-s",
                        "gemini",
                        "-a",
                        "antigravity",
                        "-w",
                    ])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output(),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        }
        #[cfg(target_os = "linux")]
        {
            let mut found = None;
            if let Ok(Ok(out)) = tokio::time::timeout(
                Duration::from_secs(4),
                Command::new("secret-tool")
                    .args(["lookup", "service", "gemini", "username", "antigravity"])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output(),
            )
            .await
            {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if out.status.success() && !s.is_empty() {
                    found = Some(s);
                }
            }
            if found.is_none() {
                let dbus_py = "\
import sys
from gi.repository import Gio, GLib
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
def call(path, iface, method, params=None):
    return bus.call_sync('org.freedesktop.secrets', path, iface, method, params, None, Gio.DBusCallFlags.NONE, 3000, None)
unlocked, _ = call('/org/freedesktop/secrets', 'org.freedesktop.Secret.Service', 'SearchItems', GLib.Variant('(a{ss})', ({'service': 'gemini', 'username': 'antigravity'},))).unpack()
if not unlocked: sys.exit(0)
_, sp = call('/org/freedesktop/secrets', 'org.freedesktop.Secret.Service', 'OpenSession', GLib.Variant('(sv)', ('plain', GLib.Variant('s', '')))).unpack()
try:
    secrets = call('/org/freedesktop/secrets', 'org.freedesktop.Secret.Service', 'GetSecrets', GLib.Variant('(aoo)', (unlocked, sp))).unpack()[0]
    for p in unlocked:
        s = secrets.get(p)
        if s and bytes(s[2]):
            sys.stdout.write(bytes(s[2]).decode('utf-8'))
            break
finally:
    try: call(sp, 'org.freedesktop.Secret.Session', 'Close')
    except Exception: pass
";
                if let Ok(Ok(out)) = tokio::time::timeout(
                    Duration::from_secs(4),
                    Command::new("/usr/bin/python3")
                        .args(["-c", dbus_py])
                        .stdin(Stdio::null())
                        .stderr(Stdio::null())
                        .output(),
                )
                .await
                {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if out.status.success() && !s.is_empty() {
                        found = Some(s);
                    }
                }
            }
            found
        }
        #[cfg(target_os = "windows")]
        {
            read_windows_generic_credential("gemini:antigravity")
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            None
        }
    };

    let decoded = decode_go_keyring_value(&raw_out?);
    let parsed = serde_json::from_str::<Value>(&decoded).ok()?;
    *state.provider_usage.agy_keyring_cache.lock().await = Some(KeyringCacheEntry {
        home_dir,
        value: parsed.clone(),
        expires_at: Instant::now() + KEYRING_CACHE_TTL,
    });
    Some(parsed)
}

#[cfg(target_os = "windows")]
fn read_windows_generic_credential(target: &str) -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct CredentialW {
        flags: u32,
        cred_type: u32,
        target_name: *const u16,
        comment: *const u16,
        last_written: FileTime,
        credential_blob_size: u32,
        credential_blob: *const u8,
        persist: u32,
        attribute_count: u32,
        attributes: *const std::ffi::c_void,
        target_alias: *const u16,
        user_name: *const u16,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn CredReadW(
            target_name: *const u16,
            cred_type: u32,
            flags: u32,
            credential: *mut *mut CredentialW,
        ) -> i32;
        fn CredFree(buffer: *mut std::ffi::c_void);
    }

    const CRED_TYPE_GENERIC: u32 = 1;
    let wide_target: Vec<u16> = OsStr::new(target)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut ptr: *mut CredentialW = std::ptr::null_mut();
    // SAFETY: `wide_target` is NUL-terminated UTF-16 and `ptr` is a valid out-pointer.
    let ok = unsafe { CredReadW(wide_target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) };
    if ok == 0 || ptr.is_null() {
        return None;
    }
    let result = unsafe {
        let cred = &*ptr;
        if cred.credential_blob.is_null() || cred.credential_blob_size == 0 {
            None
        } else {
            let bytes = std::slice::from_raw_parts(
                cred.credential_blob,
                cred.credential_blob_size as usize,
            );
            match (!bytes.contains(&0))
                .then(|| std::str::from_utf8(bytes).ok())
                .flatten()
            {
                Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                _ if bytes.len() % 2 == 0 => {
                    let u16s: Vec<u16> = bytes
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect();
                    let s = String::from_utf16_lossy(&u16s);
                    let trimmed = s.trim_matches('\0').trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                }
                _ => None,
            }
        }
    };
    // SAFETY: `ptr` was allocated by `CredReadW` and is freed exactly once.
    unsafe { CredFree(ptr as *mut std::ffi::c_void) };
    result
}

fn gemini_credential_paths(state: &AppState) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let default_gemini_home = state.config.home_dir.join(".gemini");
    let gemini_home = std::env::var("GEMINI_CONFIG_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| expand_tilde(s.trim(), &state.config.home_dir))
        .unwrap_or_else(|| default_gemini_home.clone());

    let mut agy_files = vec![
        gemini_home.join("antigravity-cli/antigravity-oauth-token"),
        gemini_home.join("antigravity-cli/oauth_creds.json"),
    ];
    if gemini_home != default_gemini_home {
        agy_files.push(default_gemini_home.join("antigravity-cli/antigravity-oauth-token"));
        agy_files.push(default_gemini_home.join("antigravity-cli/oauth_creds.json"));
    }
    let mut gemini_cli_paths = vec![gemini_home.join("oauth_creds.json")];
    if gemini_home != default_gemini_home {
        gemini_cli_paths.push(default_gemini_home.join("oauth_creds.json"));
    }
    gemini_cli_paths.push(
        state
            .config
            .home_dir
            .join(".config/gemini/oauth_creds.json"),
    );
    (agy_files, gemini_cli_paths)
}

async fn resolve_gemini_creds(state: &AppState) -> Option<GeminiOAuthCreds> {
    let (agy_files, gemini_cli_paths) = gemini_credential_paths(state);
    for p in &agy_files {
        if let Ok(raw) = tokio::fs::read_to_string(p).await {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(c) =
                    parse_gemini_creds(p.clone(), GoogleOAuthClientKind::Antigravity, false, val)
                {
                    return Some(c);
                }
            }
        }
    }

    if let Some(val) = read_agy_os_keyring(state).await {
        if let Some(c) = parse_gemini_creds(
            agy_files[0].clone(),
            GoogleOAuthClientKind::Antigravity,
            true,
            val,
        ) {
            return Some(c);
        }
    }

    for gemini_cli_path in gemini_cli_paths {
        if let Ok(raw) = tokio::fs::read_to_string(&gemini_cli_path).await {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(c) = parse_gemini_creds(
                    gemini_cli_path,
                    GoogleOAuthClientKind::GeminiCli,
                    false,
                    val,
                ) {
                    return Some(c);
                }
            }
        }
    }

    None
}

async fn refresh_gemini_creds(
    state: &AppState,
    client: &reqwest::Client,
    creds: &GeminiOAuthCreds,
) -> Result<Option<GeminiOAuthCreds>, &'static str> {
    let Some(ref refresh_token) = creds.refresh_token else {
        return Ok(None);
    };
    let (client_id, client_secret) = agy_oauth_client(creds.client);
    let resp = client
        .post(GOOGLE_REFRESH_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
        ])
        .send()
        .await
        .map_err(|_| "network")?;

    let status = resp.status().as_u16();
    let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
    if status == 400 && body.get("error").and_then(Value::as_str) == Some("invalid_grant") {
        return Err("dead");
    }
    if !(200..300).contains(&status) {
        return Err("http");
    }
    let Some(new_access) = body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
    else {
        return Err("parse");
    };
    let new_refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| creds.refresh_token.clone());
    let new_expires_ms = body
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|&s| s.is_finite() && s > 0.0)
        .map(|s| now_ms() + (s * 1000.0) as i64);

    let mut next_record = creds.record.clone();
    let target_obj = if next_record.get("token").is_some_and(Value::is_object) {
        next_record.get_mut("token").and_then(Value::as_object_mut)
    } else {
        next_record.as_object_mut()
    };
    if let Some(obj) = target_obj {
        obj.insert("access_token".into(), Value::String(new_access.clone()));
        if let Some(ref rt) = new_refresh {
            obj.insert("refresh_token".into(), Value::String(rt.clone()));
        }
        if let Some(exp) = new_expires_ms {
            obj.insert("expiry_date".into(), json!(exp));
            if let Some(dt) = Utc.timestamp_millis_opt(exp).single() {
                obj.insert(
                    "expiry".into(),
                    Value::String(dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                );
            }
        }
    }

    if creds.from_keyring {
        *state.provider_usage.agy_keyring_cache.lock().await = Some(KeyringCacheEntry {
            home_dir: state.config.home_dir.clone(),
            value: next_record.clone(),
            expires_at: Instant::now() + KEYRING_CACHE_TTL,
        });
    } else if let Ok(serialized) = serde_json::to_string_pretty(&next_record) {
        let tmp = creds.path.with_extension("tmp");
        if tokio::fs::write(&tmp, &serialized).await.is_ok() {
            let _ = tokio::fs::rename(&tmp, &creds.path).await;
        }
    }

    Ok(Some(GeminiOAuthCreds {
        path: creds.path.clone(),
        client: creds.client,
        from_keyring: creds.from_keyring,
        record: next_record,
        access_token: new_access,
        refresh_token: new_refresh,
        expires_at_ms: new_expires_ms,
    }))
}

fn parse_agy_plan_name(load_assist: &Value) -> Option<String> {
    if let Some(name) = load_assist
        .pointer("/paidTier/name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(name.to_string());
    }
    if let Some(name) = load_assist
        .pointer("/currentTier/name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(name.to_string());
    }
    match load_assist
        .pointer("/currentTier/id")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        Some("standard-tier") => Some("Paid".to_string()),
        Some("free-tier") => Some("Free".to_string()),
        Some("legacy-tier") => Some("Legacy".to_string()),
        Some(other) if !other.is_empty() => Some(title_case(other)),
        _ => None,
    }
}

fn parse_agy_quota_summary(quota: &Value) -> Option<Vec<Value>> {
    let groups = quota.get("groups")?.as_array()?;
    let mut by_id: HashMap<String, &Value> = HashMap::new();
    for group in groups {
        if let Some(buckets) = group.get("buckets").and_then(Value::as_array) {
            for bucket in buckets {
                let bid = bucket
                    .get("bucketId")
                    .or_else(|| bucket.get("bucket_id"))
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
        let remaining = bucket
            .get("remainingFraction")
            .or_else(|| bucket.get("remaining_fraction"))
            .and_then(Value::as_f64);
        let used = match remaining {
            Some(rem) if rem.is_finite() => clamp_percent(Some(((1.0 - rem) * 100.0).round())),
            _ => bucket
                .get("usedFraction")
                .or_else(|| bucket.get("used_fraction"))
                .and_then(Value::as_f64)
                .and_then(|u| {
                    let pct = if u <= 1.0 {
                        (u * 100.0).round()
                    } else {
                        u.round()
                    };
                    clamp_percent(Some(pct))
                }),
        };
        let resets_at = iso_from_str(bucket.get("resetTime").or_else(|| bucket.get("reset_time")));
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

fn parse_agy_legacy_quota(quota: &Value) -> Vec<Value> {
    let Some(buckets) = quota.get("buckets").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut grouped: HashMap<String, (Option<f64>, Option<String>)> = HashMap::new();
    for bucket in buckets {
        let model_id = bucket
            .get("modelId")
            .or_else(|| bucket.get("model_id"))
            .or_else(|| bucket.get("displayName"))
            .or_else(|| bucket.get("display_name"))
            .and_then(Value::as_str)
            .unwrap_or("Quota");
        let lower = model_id.to_ascii_lowercase();
        if lower.contains("claude")
            || lower.contains("gpt")
            || lower.starts_with("tab_")
            || lower.starts_with("chat_")
        {
            continue;
        }
        let remaining = bucket
            .get("remainingFraction")
            .or_else(|| bucket.get("remaining_fraction"))
            .and_then(Value::as_f64);
        let used = match remaining {
            Some(rem) if rem.is_finite() => clamp_percent(Some(((1.0 - rem) * 100.0).round())),
            _ => bucket
                .get("usedFraction")
                .or_else(|| bucket.get("used_fraction"))
                .and_then(Value::as_f64)
                .and_then(|u| {
                    clamp_percent(Some(if u <= 1.0 {
                        (u * 100.0).round()
                    } else {
                        u.round()
                    }))
                }),
        };
        let resets_at = iso_from_str(bucket.get("resetTime").or_else(|| bucket.get("reset_time")));
        if used.is_none() && resets_at.is_none() {
            continue;
        }
        let label = if lower.contains("pro") {
            "Pro".to_string()
        } else if lower.contains("flash") {
            "Flash".to_string()
        } else {
            model_id.to_string()
        };
        let replace = match grouped.get(&label) {
            None => true,
            Some((prev_u, _)) => match (used, *prev_u) {
                (Some(u), Some(pu)) => u >= pu,
                (Some(_), None) => true,
                _ => false,
            },
        };
        if replace {
            grouped.insert(label, (used, resets_at));
        }
    }

    let mut out = Vec::new();
    for preferred in ["Pro", "Flash"] {
        if let Some((used, resets_at)) = grouped.remove(preferred) {
            let mut row = json!({ "window": preferred });
            if let Some(u) = used {
                row["usedPercent"] = json!(u);
            }
            if let Some(r) = resets_at {
                row["resetsAt"] = Value::String(r);
            }
            out.push(row);
        }
    }
    type GroupQuotaEntry = (String, (Option<f64>, Option<String>));
    let mut rest: Vec<GroupQuotaEntry> = grouped.into_iter().collect();
    rest.sort_by(|a, b| {
        b.1 .0
            .unwrap_or(-1.0)
            .partial_cmp(&a.1 .0.unwrap_or(-1.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for (window, (used, resets_at)) in rest {
        if out.len() >= 4 {
            break;
        }
        let mut row = json!({ "window": window });
        if let Some(u) = used {
            row["usedPercent"] = json!(u);
        }
        if let Some(r) = resets_at {
            row["resetsAt"] = Value::String(r);
        }
        out.push(row);
    }
    out
}

async fn fetch_antigravity_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "antigravity-cloudcode";
    let home_for_scan = target
        .home_path
        .as_deref()
        .map(|h| expand_tilde(h, &state.config.home_dir))
        .unwrap_or_else(|| state.config.home_dir.join(".gemini"));
    let local_lines =
        tokio::task::spawn_blocking(move || scan_antigravity_local_usage_lines(&home_for_scan).0)
            .await
            .unwrap_or_default();
    let Some(mut creds) = resolve_gemini_creds(state).await else {
        if std::env::var("GEMINI_API_KEY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        {
            let mut lines = vec![json!({
                "label": "Credits",
                "value": "This Gemini API key has no Cloud Code quota window; remaining limits stay in `agy`.",
            })];
            lines.extend(local_lines);
            return build_snapshot(
                "antigravity",
                Some(&target.instance_id),
                "ok",
                source,
                Vec::new(),
                lines,
                Some("API key".to_string()),
                None,
                None,
                false,
            );
        }
        return build_snapshot(
            "antigravity",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            local_lines,
            None,
            Some("Sign in with `agy login` to enable usage.".to_string()),
            None,
            false,
        );
    };

    let client = usage_client();
    let needs_refresh = creds
        .expires_at_ms
        .is_some_and(|exp| exp <= now_ms() + 5 * 60 * 1000);
    if creds.refresh_token.is_some() && needs_refresh {
        match refresh_gemini_creds(state, &client, &creds).await {
            Ok(Some(refreshed)) => creds = refreshed,
            Err("dead") => {
                return build_snapshot(
                    "antigravity",
                    Some(&target.instance_id),
                    "needs-auth",
                    source,
                    Vec::new(),
                    Vec::new(),
                    None,
                    Some("Antigravity login expired. Sign in again with `agy login`.".to_string()),
                    None,
                    false,
                );
            }
            Err(other_err) => {
                return build_snapshot(
                    "antigravity",
                    Some(&target.instance_id),
                    "error",
                    source,
                    Vec::new(),
                    Vec::new(),
                    None,
                    Some(format!(
                        "Could not refresh Antigravity OAuth token ({other_err})."
                    )),
                    None,
                    false,
                );
            }
            Ok(None) => {}
        }
    }

    let load_body = json!({
        "metadata": {
            "ideType": "GEMINI_CLI",
            "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI",
        }
    });

    let mut origin = match creds.client {
        GoogleOAuthClientKind::Antigravity => DAILY_CLOUD_CODE_ORIGIN,
        GoogleOAuthClientKind::GeminiCli => PROD_CLOUD_CODE_ORIGIN,
    };

    let post_cc = |url: String, token: String, body: Value| {
        let c = client.clone();
        async move {
            c.post(url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .header("User-Agent", CLOUD_CODE_USER_AGENT)
                .json(&body)
                .send()
                .await
        }
    };

    let mut summary_resp = match post_cc(
        format!("{origin}/v1internal:retrieveUserQuotaSummary"),
        creds.access_token.clone(),
        json!({}),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => {
            return build_snapshot(
                "antigravity",
                Some(&target.instance_id),
                "error",
                source,
                Vec::new(),
                Vec::new(),
                None,
                Some("Could not reach Google Code Assist usage.".to_string()),
                None,
                false,
            );
        }
    };

    if origin == DAILY_CLOUD_CODE_ORIGIN && matches!(summary_resp.status().as_u16(), 403 | 404) {
        origin = PROD_CLOUD_CODE_ORIGIN;
        if let Ok(r) = post_cc(
            format!("{origin}/v1internal:retrieveUserQuotaSummary"),
            creds.access_token.clone(),
            json!({}),
        )
        .await
        {
            summary_resp = r;
        }
    }

    let summary_status = summary_resp.status().as_u16();
    if summary_status == 401 {
        return build_snapshot(
            "antigravity",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Sign in with `agy login` to enable usage.".to_string()),
            None,
            false,
        );
    }

    if summary_resp.status().is_success() {
        if let Ok(summary_json) = summary_resp.json::<Value>().await {
            if let Some(mut summary_limits) = parse_agy_quota_summary(&summary_json) {
                let load_json = match post_cc(
                    format!("{origin}/v1internal:loadCodeAssist"),
                    creds.access_token.clone(),
                    load_body.clone(),
                )
                .await
                {
                    Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
                    _ => None,
                };
                let plan_name = load_json.as_ref().and_then(parse_agy_plan_name);
                if summary_limits.is_empty() {
                    if let Some(proj_id) = load_json
                        .as_ref()
                        .and_then(|v| v.get("cloudaicompanionProject"))
                        .and_then(Value::as_str)
                    {
                        if let Ok(qr) = post_cc(
                            format!("{origin}/v1internal:retrieveUserQuota"),
                            creds.access_token.clone(),
                            json!({ "project": proj_id }),
                        )
                        .await
                        {
                            if qr.status().is_success() {
                                if let Ok(qjson) = qr.json::<Value>().await {
                                    summary_limits = parse_agy_legacy_quota(&qjson);
                                }
                            }
                        }
                    }
                }
                return build_snapshot(
                    "antigravity",
                    Some(&target.instance_id),
                    "ok",
                    source,
                    summary_limits,
                    local_lines,
                    plan_name,
                    None,
                    None,
                    false,
                );
            }
        }
    }

    if summary_status == 429 || summary_status >= 500 {
        return build_snapshot(
            "antigravity",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some(format!(
                "Antigravity quota request failed ({summary_status})."
            )),
            None,
            false,
        );
    }

    // Legacy fallback: loadCodeAssist + retrieveUserQuota
    let load_resp = match post_cc(
        format!("{origin}/v1internal:loadCodeAssist"),
        creds.access_token.clone(),
        load_body,
    )
    .await
    {
        Ok(r) => r,
        Err(_) => {
            return build_snapshot(
                "antigravity",
                Some(&target.instance_id),
                "error",
                source,
                Vec::new(),
                Vec::new(),
                None,
                Some("Could not reach Google Code Assist usage.".to_string()),
                None,
                false,
            );
        }
    };
    if matches!(load_resp.status().as_u16(), 401 | 403) {
        return build_snapshot(
            "antigravity",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Sign in with `agy login` to enable usage.".to_string()),
            None,
            false,
        );
    }
    if !load_resp.status().is_success() {
        return build_snapshot(
            "antigravity",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some(format!(
                "Antigravity Code Assist request failed ({}).",
                load_resp.status().as_u16()
            )),
            None,
            false,
        );
    }
    let load_json = load_resp
        .json::<Value>()
        .await
        .unwrap_or_else(|_| json!({}));
    let plan_name = parse_agy_plan_name(&load_json);
    let project_id = load_json
        .get("cloudaicompanionProject")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
        .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT_ID").ok());
    let qbody = match project_id {
        Some(p) if !p.trim().is_empty() => json!({ "project": p.trim() }),
        _ => json!({}),
    };
    let quota_resp = post_cc(
        format!("{origin}/v1internal:retrieveUserQuota"),
        creds.access_token,
        qbody,
    )
    .await;
    match quota_resp {
        Ok(r) if r.status().is_success() => {
            let qjson = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
            build_snapshot(
                "antigravity",
                Some(&target.instance_id),
                "ok",
                source,
                parse_agy_legacy_quota(&qjson),
                local_lines,
                plan_name,
                None,
                None,
                false,
            )
        }
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => build_snapshot(
            "antigravity",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            plan_name,
            Some("Sign in with `agy login` to enable usage.".to_string()),
            None,
            false,
        ),
        Ok(r) => build_snapshot(
            "antigravity",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            plan_name,
            Some(format!(
                "Antigravity quota request failed ({}).",
                r.status().as_u16()
            )),
            None,
            false,
        ),
        Err(_) => build_snapshot(
            "antigravity",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            plan_name,
            Some("Could not reach Google Code Assist usage.".to_string()),
            None,
            false,
        ),
    }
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
    let mut paths = Vec::new();
    if let Some(h) = custom_home.map(str::trim).filter(|s| !s.is_empty()) {
        paths.push(expand_tilde(h, home_dir).join("auth.json"));
    }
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
    if let Ok(serialized) = serde_json::to_string_pretty(&updated) {
        let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
        if tokio::fs::write(&tmp, &serialized).await.is_ok() {
            let mut renamed = false;
            for attempt in 0..4u64 {
                if tokio::fs::rename(&tmp, path).await.is_ok() {
                    renamed = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25 * (attempt + 1))).await;
            }
            if !renamed {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
        }
    }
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
    Some(out)
}

async fn fetch_codex_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "codex-wham-usage";
    let local_dir = target
        .home_path
        .as_deref()
        .map(|h| expand_tilde(h, &state.config.home_dir))
        .unwrap_or_else(|| state.config.home_dir.join(".codex"));
    let local_lines = tokio::task::spawn_blocking(move || scan_codex_local_usage_lines(&local_dir).0)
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
            let home_override = target
                .home_path
                .as_deref()
                .map(|h| expand_tilde(h, &state.config.home_dir));
            crate::provider_runtime::query_codex_rate_limits(&bin_path, home_override.as_deref())
                .await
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
                if let Some(err) = msg.get("error") {
                    let emsg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Codex rejected the reset-credit request.");
                    return Err(RpcError::new(emsg));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        Err(RpcError::new("Codex app-server closed before responding."))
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
            return Err(RpcError::new(
                "The Codex account changed. Refresh usage before using a reset.",
            ));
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
                RpcError::new("Codex returned an unknown reset result. Retry the same attempt.")
            })?;
        Ok(json!({ "outcome": outcome }))
    })
    .await
    .map_err(|_| RpcError::new("Codex reset-credit request timed out. Retry the same attempt."))?;

    let _ = child.kill().await;
    if result.is_ok() {
        state.provider_usage.invalidate_provider("codex").await;
    }
    result
}

// ---------------------------------------------------------------------------
// 4. Cursor, Grok, Droid, OpenCode, Devin & Pi Live Usage Fetchers
// ---------------------------------------------------------------------------

fn env_or_override(target: &UsageTarget, key: &str) -> Option<String> {
    target
        .env_overrides
        .get(key)
        .cloned()
        .or_else(|| std::env::var(key).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

async fn fetch_cursor_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "cursor-dashboard";
    let home = state.config.home_dir.clone();
    let vscdb_result = tokio::task::spawn_blocking(move || {
        let mut paths = Vec::new();
        #[cfg(target_os = "macos")]
        {
            paths.push(home.join("Library/Application Support/Cursor/User/globalStorage/state.vscdb"));
        }
        #[cfg(target_os = "windows")]
        {
            if let Ok(appdata) = std::env::var("APPDATA") {
                paths.push(PathBuf::from(appdata).join("Cursor/User/globalStorage/state.vscdb"));
            }
            paths.push(home.join("AppData/Roaming/Cursor/User/globalStorage/state.vscdb"));
        }
        #[cfg(target_os = "linux")]
        {
            if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
                paths.push(PathBuf::from(xdg).join("Cursor/User/globalStorage/state.vscdb"));
            }
            paths.push(home.join(".config/Cursor/User/globalStorage/state.vscdb"));
        }
        for path in paths {
            if !path.is_file() {
                continue;
            }
            if let Ok(store) = saint_sqlite::SqliteStore::open_read_only(&path) {
                let token: Option<String> = store
                    .connection()
                    .query_row(
                        "SELECT value FROM ItemTable WHERE key = 'cursorAuth/accessToken' LIMIT 1",
                        [],
                        |r| r.get(0),
                    )
                    .ok();
                let plan: Option<String> = store
                    .connection()
                    .query_row(
                        "SELECT value FROM ItemTable WHERE key = 'cursorAuth/stripeMembershipType' LIMIT 1",
                        [],
                        |r| r.get(0),
                    )
                    .ok();
                if let Some(tok) = token.filter(|s| !s.trim().is_empty()) {
                    return Some((tok.trim().to_string(), plan));
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten();

    let (access_token, plan_hint) = match vscdb_result {
        Some(pair) => pair,
        None => {
            if let Some(tok) = env_or_override(target, "CURSOR_API_KEY") {
                (tok, None)
            } else {
                return build_snapshot(
                    "cursor",
                    Some(&target.instance_id),
                    "needs-auth",
                    source,
                    Vec::new(),
                    Vec::new(),
                    None,
                    Some("Sign in to Cursor to enable usage tracking.".to_string()),
                    None,
                    false,
                );
            }
        }
    };

    let client = usage_client();
    let resp = client
        .post("https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage")
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Content-Type", "application/json")
        .json(&json!({}))
        .send()
        .await;
    match resp {
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => build_snapshot(
            "cursor",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            plan_hint.map(|p| title_case(&p)),
            Some("Cursor session expired. Sign in again to enable usage.".to_string()),
            None,
            false,
        ),
        Ok(r) if r.status().is_success() => {
            let body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
            let mut limits = Vec::new();
            let mut usage_lines = Vec::new();
            let resets_at = body
                .get("billingCycleEnd")
                .and_then(Value::as_f64)
                .and_then(|ms| Utc.timestamp_millis_opt(ms as i64).single())
                .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            if let Some(pct) = clamp_percent(
                body.pointer("/planUsage/totalPercentUsed")
                    .or_else(|| body.pointer("/planUsage/autoPercentUsed"))
                    .and_then(Value::as_f64),
            ) {
                let mut row = json!({
                    "window": "Monthly",
                    "windowDurationMins": 43_200,
                    "usedPercent": pct,
                });
                if let Some(ref ra) = resets_at {
                    row["resetsAt"] = Value::String(ra.clone());
                }
                limits.push(row);
            }
            if let Some(spend) = body
                .pointer("/spendLimitUsage/individualUsed")
                .and_then(Value::as_f64)
            {
                if spend > 0.0 {
                    usage_lines.push(json!({
                        "label": "On-demand spend",
                        "value": format_usd(spend / 100.0),
                    }));
                }
            }
            build_snapshot(
                "cursor",
                Some(&target.instance_id),
                "ok",
                source,
                limits,
                usage_lines,
                plan_hint.map(|p| title_case(&p)),
                None,
                None,
                false,
            )
        }
        Ok(r) => build_snapshot(
            "cursor",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            plan_hint.map(|p| title_case(&p)),
            Some(format!(
                "Cursor usage request failed ({}).",
                r.status().as_u16()
            )),
            None,
            false,
        ),
        Err(_) => build_snapshot(
            "cursor",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            plan_hint.map(|p| title_case(&p)),
            Some("Could not reach Cursor usage endpoint.".to_string()),
            None,
            false,
        ),
    }
}

async fn fetch_grok_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "grok-xai";
    let auth_path = target
        .home_path
        .as_deref()
        .map(|h| expand_tilde(h, &state.config.home_dir).join("auth.json"))
        .unwrap_or_else(|| state.config.home_dir.join(".grok/auth.json"));
    let client = usage_client();

    if let Ok(raw) = tokio::fs::read_to_string(&auth_path).await {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(token) = val
                .get("access_token")
                .or_else(|| val.pointer("/tokens/access_token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match client
                    .get("https://cli-chat-proxy.grok.com/v1/billing?format=credits")
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Accept", "application/json")
                    .send()
                    .await
                {
                    Ok(r) if r.status().is_success() => {
                        let body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
                        let mut lines = Vec::new();
                        if let Some(rem) = body
                            .get("remainingCredits")
                            .or_else(|| body.get("balance"))
                            .and_then(Value::as_f64)
                        {
                            lines.push(json!({ "label": "Credits", "value": format!("{rem:.2} remaining") }));
                        }
                        return build_snapshot(
                            "grok",
                            Some(&target.instance_id),
                            "ok",
                            source,
                            Vec::new(),
                            lines,
                            body.get("plan").and_then(Value::as_str).map(title_case),
                            None,
                            None,
                            false,
                        );
                    }
                    Ok(r) if matches!(r.status().as_u16(), 401 | 403) => {
                        return build_snapshot(
                            "grok",
                            Some(&target.instance_id),
                            "needs-auth",
                            source,
                            Vec::new(),
                            Vec::new(),
                            None,
                            Some("Sign in with `grok auth login` to see usage.".to_string()),
                            None,
                            false,
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(api_key) = env_or_override(target, "XAI_API_KEY") {
        let resp = client
            .get("https://api.x.ai/v1/api-key")
            .header("Authorization", format!("Bearer {api_key}"))
            .send()
            .await;
        return match resp {
            Ok(r) if r.status().is_success() => build_snapshot(
                "grok",
                Some(&target.instance_id),
                "ok",
                source,
                Vec::new(),
                vec![json!({ "label": "Auth", "value": "xAI API key connected" })],
                Some("API key".to_string()),
                None,
                None,
                false,
            ),
            Ok(r) if matches!(r.status().as_u16(), 401 | 403) => build_snapshot(
                "grok",
                Some(&target.instance_id),
                "needs-auth",
                source,
                Vec::new(),
                Vec::new(),
                None,
                Some("Invalid XAI_API_KEY.".to_string()),
                None,
                false,
            ),
            _ => build_snapshot(
                "grok",
                Some(&target.instance_id),
                "error",
                source,
                Vec::new(),
                Vec::new(),
                None,
                Some("Could not reach xAI API.".to_string()),
                None,
                false,
            ),
        };
    }

    build_snapshot(
        "grok",
        Some(&target.instance_id),
        "needs-auth",
        source,
        Vec::new(),
        Vec::new(),
        None,
        Some("Sign in with `grok` or set XAI_API_KEY to enable usage.".to_string()),
        None,
        false,
    )
}

async fn fetch_droid_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "factory-billing-limits";
    let token = env_or_override(target, "FACTORY_API_KEY").or_else(|| {
        let path = target
            .home_path
            .as_deref()
            .map(|h| expand_tilde(h, &state.config.home_dir).join("auth.json"))
            .unwrap_or_else(|| state.config.home_dir.join(".factory/auth.json"));
        let raw = std::fs::read_to_string(path).ok()?;
        let val: Value = serde_json::from_str(&raw).ok()?;
        val.get("access_token")
            .or_else(|| val.get("accessToken"))
            .or_else(|| val.get("apiKey"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
    });
    let Some(tok) = token else {
        return build_snapshot(
            "droid",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Sign in with `droid` or set FACTORY_API_KEY to enable usage.".to_string()),
            None,
            false,
        );
    };

    let client = usage_client();
    let resp = client
        .get("https://api.factory.ai/api/organization/usage")
        .header("Authorization", format!("Bearer {tok}"))
        .header("Accept", "application/json")
        .send()
        .await;
    match resp {
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => build_snapshot(
            "droid",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Factory credentials expired or invalid.".to_string()),
            None,
            false,
        ),
        Ok(r) if r.status().is_success() => {
            let body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
            let mut limits = Vec::new();
            if let Some(pct) = clamp_percent(
                body.pointer("/standard/usedPercent")
                    .or_else(|| body.get("usedPercent"))
                    .and_then(Value::as_f64),
            ) {
                limits.push(json!({ "window": "Monthly", "windowDurationMins": 43_200, "usedPercent": pct }));
            }
            build_snapshot(
                "droid",
                Some(&target.instance_id),
                "ok",
                source,
                limits,
                Vec::new(),
                body.get("plan").and_then(Value::as_str).map(title_case),
                None,
                None,
                false,
            )
        }
        Ok(r) => build_snapshot(
            "droid",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some(format!(
                "Factory usage request failed ({}).",
                r.status().as_u16()
            )),
            None,
            false,
        ),
        Err(_) => build_snapshot(
            "droid",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Could not reach Factory usage endpoint.".to_string()),
            None,
            false,
        ),
    }
}

async fn fetch_opencode_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "opencode-go-usage";
    let mut paths = Vec::new();
    if let Some(ref hp) = target.home_path {
        paths.push(expand_tilde(hp, &state.config.home_dir).join("auth.json"));
    }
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

async fn fetch_devin_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "devin-get-user-status";
    let api_key = env_or_override(target, "DEVIN_API_KEY")
        .or_else(|| env_or_override(target, "WINDSURF_API_KEY"))
        .or_else(|| {
            for rel in [".devin/auth.json", ".codeium/windsurf/auth.json"] {
                let p = state.config.home_dir.join(rel);
                if let Ok(raw) = std::fs::read_to_string(&p) {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        if let Some(k) = v
                            .get("apiKey")
                            .or_else(|| v.get("api_key"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            return Some(k.to_string());
                        }
                    }
                }
            }
            None
        });
    let Some(key) = api_key else {
        return build_snapshot(
            "devin",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some(
                "Sign in with `devin auth login` or set DEVIN_API_KEY to enable usage.".to_string(),
            ),
            None,
            false,
        );
    };
    let origin = env_or_override(target, "DEVIN_API_SERVER_URL")
        .unwrap_or_else(|| "https://server.codeium.com".to_string());
    let url = format!(
        "{}/exa.seat_management_pb.SeatManagementService/GetUserStatus",
        origin.trim_end_matches('/')
    );
    let client = usage_client();
    let resp = client
        .post(url)
        .header("Content-Type", "application/json")
        .json(&json!({ "metadata": { "api_key": key } }))
        .send()
        .await;
    match resp {
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => build_snapshot(
            "devin",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Devin credentials expired or invalid.".to_string()),
            None,
            false,
        ),
        Ok(r) if r.status().is_success() => {
            let body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
            let plan = body
                .pointer("/userStatus/planStatus/planInfo/planName")
                .and_then(Value::as_str)
                .map(title_case);
            let mut limits = Vec::new();
            let used_c = body
                .pointer("/userStatus/planStatus/usedPromptCredits")
                .and_then(Value::as_f64);
            let avail_c = body
                .pointer("/userStatus/planStatus/planInfo/monthlyPromptCredits")
                .and_then(Value::as_f64);
            if let (Some(u), Some(a)) = (used_c, avail_c) {
                if a > 0.0 {
                    if let Some(pct) = clamp_percent(Some((u / a) * 100.0)) {
                        limits.push(json!({ "window": "Monthly", "windowDurationMins": 43_200, "usedPercent": pct }));
                    }
                }
            }
            build_snapshot(
                "devin",
                Some(&target.instance_id),
                "ok",
                source,
                limits,
                Vec::new(),
                plan,
                None,
                None,
                false,
            )
        }
        Ok(r) => build_snapshot(
            "devin",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some(format!(
                "Devin usage request failed ({}).",
                r.status().as_u16()
            )),
            None,
            false,
        ),
        Err(_) => build_snapshot(
            "devin",
            Some(&target.instance_id),
            "error",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Could not reach Devin usage endpoint.".to_string()),
            None,
            false,
        ),
    }
}

async fn fetch_pi_usage(state: &AppState, target: &UsageTarget) -> Value {
    let source = "pi-local";
    let auth_path = target
        .home_path
        .as_deref()
        .map(|h| expand_tilde(h, &state.config.home_dir).join("auth.json"))
        .unwrap_or_else(|| state.config.home_dir.join(".pi/agent/auth.json"));
    let has_file = tokio::fs::read_to_string(&auth_path)
        .await
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .is_some_and(|v| v.as_object().is_some_and(|m| !m.is_empty()));
    let has_env = ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"]
        .iter()
        .any(|k| env_or_override(target, k).is_some());
    if has_file || has_env {
        build_snapshot(
            "pi",
            Some(&target.instance_id),
            "ok",
            source,
            Vec::new(),
            vec![json!({ "label": "Auth", "value": "Local provider credentials configured" })],
            Some("BYOK".to_string()),
            None,
            None,
            false,
        )
    } else {
        build_snapshot(
            "pi",
            Some(&target.instance_id),
            "needs-auth",
            source,
            Vec::new(),
            Vec::new(),
            None,
            Some("Configure provider API keys for Pi to enable usage.".to_string()),
            None,
            false,
        )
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
        std::fs::remove_dir_all(tmp).unwrap();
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
        std::fs::remove_dir_all(tmp).unwrap();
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
        std::fs::remove_dir_all(tmp).unwrap();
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
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn usage_targets_include_every_enabled_provider_without_path_checks() {
        if std::env::var("SAINT_PROVIDERS").is_ok_and(|v| !v.trim().is_empty()) {
            return;
        }
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        assert!(state.config.settings_path.starts_with(&tmp));
        let mut settings = crate::rpc::server_and_provider::load_settings(&state);
        settings["providers"]["pi"] = json!({ "enabled": false });
        crate::rpc::server_and_provider::save_settings(&state, &settings).unwrap();
        let providers: Vec<String> = resolve_usage_targets(&state, None)
            .into_iter()
            .filter(|t| t.provider == t.instance_id)
            .map(|t| t.provider)
            .collect();
        for p in ["codex", "claudeAgent", "antigravity", "cursor", "grok", "droid", "opencode", "devin"] {
            assert!(providers.iter().any(|x| x == p), "{p} missing from {providers:?}");
        }
        assert!(!providers.iter().any(|x| x == "pi"));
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

    #[test]
    fn parses_antigravity_quota_summary_pools() {
        let body = json!({
            "groups": [
                {
                    "buckets": [
                        { "bucketId": "gemini-5h", "remainingFraction": 0.72, "resetTime": "2026-12-18T14:00:00Z" },
                        { "bucketId": "gemini-weekly", "remainingFraction": 0.90, "resetTime": "2026-12-25T00:00:00Z" },
                        { "bucketId": "3p-5h", "remainingFraction": 0.1 }
                    ]
                }
            ]
        });
        let limits = parse_agy_quota_summary(&body).expect("summary");
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0]["window"], "5h");
        assert_eq!(limits[0]["usedPercent"], 28.0);
        assert_eq!(limits[1]["window"], "Weekly");
        assert_eq!(limits[1]["usedPercent"], 10.0);
    }
}
