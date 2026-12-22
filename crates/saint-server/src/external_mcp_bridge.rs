//! External MCP stdio bridge: `saint-server mcp pair` and `saint-server mcp serve`.
//!
//! An external MCP client (Claude Desktop, Claude Code, Codex, Cursor, ...) launches the
//! command Saint Settings shows for an integration. `mcp pair` exchanges the short-lived
//! pairing code for a long-lived credential and stores it privately under the Saint home;
//! `mcp serve` then speaks newline-delimited MCP JSON-RPC over stdio and forwards every
//! message with that credential to `/mcp/external` of the running server.
//!
//! Storage layout, secret prefixes, hashing, pairing semantics, and the stdio framing match
//! the TypeScript server (`apps/server/src/externalMcp/bridge.ts` and the repository's
//! `consumePairingCode` / `getActiveIntegrationByCredentialHash`), so integrations paired by
//! either server keep working. Pairing writes the instance's `state.sqlite` directly, so it
//! also works while Saint is closed; it never runs migrations.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::Utc;
use rand::RngCore as _;
use saint_sqlite::SqliteStore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify, Semaphore};
use tokio::task::JoinSet;

use crate::external_mcp_runtime;

pub const EXTERNAL_MCP_AUDIENCE: &str = "saint.external-mcp";
pub const PAIRING_PREFIX: &str = "syn_pair_v1_";
pub const CREDENTIAL_PREFIX: &str = "syn_mcp_v1_";
/// TS `MAX_IN_FLIGHT`: stdio lines handled concurrently.
pub const MAX_IN_FLIGHT: usize = 8;
const CHALLENGE_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_DELAY: Duration = Duration::from_millis(250);
/// `EXTERNAL_MCP_CREATE_TIMEOUT_MS`.
const CREATE_TIMEOUT: Duration = Duration::from_secs(600);
const CLIENT_STORE_VERSION: u64 = 1;
const CREDENTIAL_REJECTED_MESSAGE: &str = "Saint rejected the stored external MCP credential because it was revoked, expired, or replaced. Pair the integration again from Settings.";
const PAIRING_INVALID_MESSAGE: &str = "The external MCP pairing code is invalid or expired.";

pub type BridgeResult<T> = Result<T, String>;

fn db_err(error: impl std::fmt::Display) -> String {
    format!("Saint database error: {error}")
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn random_opaque(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!(
        "{prefix}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// TS `hashExternalMcpSecret`: SHA-256 over the audience, a NUL separator, and the secret.
pub fn hash_external_mcp_secret(secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(EXTERNAL_MCP_AUDIENCE.as_bytes());
    hasher.update([0u8]);
    hasher.update(secret.as_bytes());
    hex::encode(hasher.finalize())
}

/// A new short-lived pairing code (TS `randomOpaque(PAIRING_PREFIX)`).
pub fn new_pairing_code() -> String {
    random_opaque(PAIRING_PREFIX)
}

// ---------------------------------------------------------------------------
// Launcher: the command external clients run
// ---------------------------------------------------------------------------

/// Absolute path of the running server executable, which hosts the bridge subcommands.
pub fn current_executable() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    Ok(saint_providers::skills_catalog::display_path(exe))
}

fn instance_args(base_dir: &Path, db_path: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "--home-dir".to_string(),
        base_dir.to_string_lossy().into_owned(),
    ];
    if let Some(db) = db_path {
        args.push("--db-path".to_string());
        args.push(db.to_string_lossy().into_owned());
    }
    args
}

/// TS `externalMcpLauncher(["mcp", "serve", ...])` arguments.
pub fn serve_args(integration_id: &str, base_dir: &Path, db_path: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "mcp".to_string(),
        "serve".to_string(),
        "--integration".to_string(),
        integration_id.to_string(),
    ];
    args.extend(instance_args(base_dir, db_path));
    args
}

/// TS `externalMcpLauncher(["mcp", "pair", ...])` arguments.
pub fn pair_args(pairing_code: &str, base_dir: &Path, db_path: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "mcp".to_string(),
        "pair".to_string(),
        "--code".to_string(),
        pairing_code.to_string(),
    ];
    args.extend(instance_args(base_dir, db_path));
    args
}

/// The `--db-path` the bridge needs: only when the instance keeps its database somewhere
/// other than `<home>/userdata/state.sqlite` (for example via `SAINT_RUST_DB_PATH`).
pub fn db_path_override<'a>(base_dir: &Path, db_path: &'a Path) -> Option<&'a Path> {
    (default_db_path(base_dir) != db_path).then_some(db_path)
}

fn quote_posix(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn quote_powershell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// TS `externalMcpShellCommand`: PowerShell call syntax on Windows, POSIX quoting elsewhere.
pub fn shell_command(command: &str, args: &[String], windows: bool) -> String {
    let parts = std::iter::once(command).chain(args.iter().map(String::as_str));
    if windows {
        let quoted: Vec<String> = parts.map(quote_powershell).collect();
        format!("& {}", quoted.join(" "))
    } else {
        parts.map(quote_posix).collect::<Vec<_>>().join(" ")
    }
}

// ---------------------------------------------------------------------------
// Instance paths and the private credential store
// ---------------------------------------------------------------------------

/// TS `resolveExternalMcpBaseDir`: `--home-dir`, then `SAINT_HOME`, then `~/.saint`.
pub fn resolve_base_dir(home_dir: Option<&str>) -> PathBuf {
    let user_home = saint_providers::generic_cli::resolve_user_home();
    let configured = home_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            std::env::var("SAINT_HOME")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    let Some(configured) = configured else {
        return user_home.join(".saint");
    };
    if configured == "~" {
        return user_home;
    }
    if let Some(rest) = configured
        .strip_prefix("~/")
        .or_else(|| configured.strip_prefix("~\\"))
    {
        return user_home.join(rest);
    }
    let path = PathBuf::from(&configured);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    }
}

pub fn default_db_path(base_dir: &Path) -> PathBuf {
    base_dir.join("userdata").join("state.sqlite")
}

fn safe_integration_id(integration_id: &str) -> BridgeResult<&str> {
    let valid = !integration_id.is_empty()
        && integration_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if valid {
        Ok(integration_id)
    } else {
        Err("Invalid external MCP integration id.".to_string())
    }
}

fn credentials_dir(base_dir: &Path) -> PathBuf {
    base_dir.join("mcp").join("credentials")
}

/// TS `externalMcpClientStorePath`.
pub fn client_store_path(base_dir: &Path, integration_id: &str) -> BridgeResult<PathBuf> {
    Ok(credentials_dir(base_dir).join(format!("{}.json", safe_integration_id(integration_id)?)))
}

fn pending_pairing_path(base_dir: &Path, pairing_code: &str) -> PathBuf {
    let digest = hex::encode(Sha256::digest(pairing_code.as_bytes()));
    base_dir
        .join("mcp")
        .join("pending-pairing")
        .join(format!("{digest}.json"))
}

fn ensure_private_dir(dir: &Path) -> BridgeResult<()> {
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "Refusing unsafe credential directory: {}",
                dir.display()
            ));
        }
    } else {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Could not secure {}: {e}", dir.display()))?;
    }
    Ok(())
}

fn assert_private_file(path: &Path) -> BridgeResult<()> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(format!(
            "Refusing unsafe credential path: {}",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "Credential file {} is accessible by other users. Run: chmod 600 {:?}",
                path.display(),
                path.display().to_string()
            ));
        }
    }
    Ok(())
}

/// TS `writePrivateJson`: owner-only directories, exclusive temp file, atomic rename.
fn write_private_json(path: &Path, value: &Value) -> BridgeResult<()> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("Invalid credential path: {}", path.display()))?;
    if let Some(mcp_dir) = dir.parent() {
        ensure_private_dir(mcp_dir)?;
    }
    ensure_private_dir(dir)?;
    let mut suffix = [0u8; 6];
    rand::thread_rng().fill_bytes(&mut suffix);
    let temp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        hex::encode(suffix)
    ));
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(value).map_err(|e| e.to_string())?
    );
    let write = || -> std::io::Result<()> {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("Could not write {}: {e}", path.display())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCredential {
    pub integration_id: String,
    pub name: String,
    pub credential: String,
    pub expires_at: String,
    pub paired_at: String,
}

/// TS `readExternalMcpClientCredential`: the named integration, or the only one stored.
pub fn read_client_credential(
    base_dir: &Path,
    integration_id: Option<&str>,
) -> BridgeResult<ClientCredential> {
    let dir = credentials_dir(base_dir);
    let candidates: Vec<PathBuf> = match integration_id {
        Some(id) => vec![client_store_path(base_dir, id)?],
        None => {
            let mut found: Vec<PathBuf> = std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                        .map(|e| e.path())
                        .filter(|p| p.extension().is_some_and(|x| x == "json"))
                        .collect()
                })
                .unwrap_or_default();
            found.sort();
            found
        }
    };
    if candidates.is_empty() || !candidates[0].exists() {
        return Err(match integration_id {
            Some(id) => format!("No paired external MCP credential was found for integration {id}. Run its pairing command from Saint Settings."),
            None => format!("No paired external MCP credential was found under {}. Create an integration in Saint Settings, then run its pairing command.", dir.display()),
        });
    }
    if candidates.len() > 1 {
        let ids: Vec<String> = candidates
            .iter()
            .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .collect();
        return Err(format!(
            "Multiple paired external MCP integrations were found ({}). Pass --integration with the intended id.",
            ids.join(", ")
        ));
    }
    let path = &candidates[0];
    assert_private_file(path)?;
    let invalid = || format!("Invalid external MCP credential store: {}", path.display());
    let raw = std::fs::read_to_string(path).map_err(|_| invalid())?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
    let field = |key: &str| {
        parsed
            .get(key)
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(invalid)
    };
    if parsed.get("version").and_then(Value::as_u64) != Some(CLIENT_STORE_VERSION) {
        return Err(invalid());
    }
    Ok(ClientCredential {
        integration_id: field("integrationId")?,
        name: field("name")?,
        credential: field("credential")?,
        expires_at: field("expiresAt")?,
        paired_at: field("pairedAt")?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairResult {
    pub integration_id: String,
    pub name: String,
    pub credential: String,
    pub expires_at: String,
}

/// TS `writeExternalMcpClientCredential`: never silently replaces a different secret.
fn write_client_credential(base_dir: &Path, paired: &PairResult) -> BridgeResult<PathBuf> {
    let path = client_store_path(base_dir, &paired.integration_id)?;
    if path.exists() {
        let existing = read_client_credential(base_dir, Some(&paired.integration_id))?;
        if existing.credential != paired.credential {
            return Err(format!(
                "Integration {} already has a different stored credential. Revoke it in Saint before replacing the local secret.",
                paired.integration_id
            ));
        }
        return Ok(path);
    }
    write_private_json(
        &path,
        &json!({
            "version": CLIENT_STORE_VERSION,
            "integrationId": paired.integration_id,
            "name": paired.name,
            "credential": paired.credential,
            "expiresAt": paired.expires_at,
            "pairedAt": now_iso(),
        }),
    )?;
    Ok(path)
}

/// TS `loadOrCreatePendingPairing`: the credential offered for a code survives a failed
/// attempt, so retrying the same code is idempotent.
fn load_or_create_pending_credential(
    base_dir: &Path,
    pairing_code: &str,
) -> BridgeResult<(PathBuf, String)> {
    let path = pending_pairing_path(base_dir, pairing_code);
    if path.exists() {
        assert_private_file(&path)?;
        let invalid = || {
            format!(
                "Invalid pending external MCP pairing store: {}",
                path.display()
            )
        };
        let raw = std::fs::read_to_string(&path).map_err(|_| invalid())?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
        let credential = parsed
            .get("credential")
            .and_then(Value::as_str)
            .filter(|_| parsed.get("version").and_then(Value::as_u64) == Some(1))
            .filter(|_| parsed.get("createdAt").is_some_and(Value::is_string))
            .ok_or_else(invalid)?
            .to_string();
        return Ok((path, credential));
    }
    let credential = random_opaque(CREDENTIAL_PREFIX);
    write_private_json(
        &path,
        &json!({ "version": 1, "credential": credential, "createdAt": now_iso() }),
    )?;
    Ok((path, credential))
}

// ---------------------------------------------------------------------------
// Database access (same SQL contract as the TS repository)
// ---------------------------------------------------------------------------

/// Opens an existing instance database without migrating it.
pub fn open_instance_db(db_path: &Path) -> BridgeResult<SqliteStore> {
    if !db_path.is_file() {
        return Err(format!(
            "No Saint database was found at {}. Start Saint first or pass --home-dir for the intended instance.",
            db_path.display()
        ));
    }
    SqliteStore::open(db_path).map_err(db_err)
}

/// TS `consumePairingCode`: binds the credential hash to the integration once; a repeat
/// with the same credential returns the integration again, anything else is rejected.
pub fn consume_pairing_code(
    store: &SqliteStore,
    pairing_code: &str,
    credential: &str,
) -> BridgeResult<Option<PairResult>> {
    if !pairing_code.starts_with(PAIRING_PREFIX) || !credential.starts_with(CREDENTIAL_PREFIX) {
        return Ok(None);
    }
    let pairing_hash = hash_external_mcp_secret(pairing_code);
    let credential_hash = hash_external_mcp_secret(credential);
    let now = now_iso();
    let conn = store.connection();
    let tx = conn.unchecked_transaction().map_err(db_err)?;
    let found = tx
        .prepare(
            "SELECT pairing.integration_id, pairing.consumed_at, pairing.expires_at,
                    integrations.credential_hash
             FROM external_mcp_pairing_codes AS pairing
             JOIN external_mcp_integrations AS integrations
               ON integrations.integration_id = pairing.integration_id
             WHERE pairing.pairing_hash = ?1
               AND integrations.revoked_at IS NULL
               AND integrations.expires_at > ?2
             LIMIT 1",
        )
        .and_then(|mut stmt| {
            stmt.query_map([pairing_hash.as_str(), now.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .next()
            .transpose()
        })
        .map_err(db_err)?;
    let Some((integration_id, consumed_at, pairing_expires_at, stored_hash)) = found else {
        return Ok(None);
    };
    if consumed_at.is_some() {
        if stored_hash.as_deref() != Some(credential_hash.as_str()) {
            return Ok(None);
        }
    } else {
        if pairing_expires_at <= now {
            return Ok(None);
        }
        let consumed = tx
            .execute(
                "UPDATE external_mcp_pairing_codes SET consumed_at = ?1
                 WHERE pairing_hash = ?2 AND consumed_at IS NULL",
                [now.as_str(), pairing_hash.as_str()],
            )
            .map_err(db_err)?;
        if consumed == 0 {
            return Ok(None);
        }
        let assigned = tx
            .execute(
                "UPDATE external_mcp_integrations
                 SET credential_hash = ?1, paired_at = ?2
                 WHERE integration_id = ?3 AND credential_hash IS NULL
                   AND revoked_at IS NULL AND expires_at > ?2",
                [
                    credential_hash.as_str(),
                    now.as_str(),
                    integration_id.as_str(),
                ],
            )
            .map_err(db_err)?;
        if assigned == 0 {
            return Ok(None);
        }
    }
    let row = tx
        .prepare(
            "SELECT name, expires_at, credential_hash FROM external_mcp_integrations
             WHERE integration_id = ?1",
        )
        .and_then(|mut stmt| {
            stmt.query_map([integration_id.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .next()
            .transpose()
        })
        .map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    Ok(row
        .filter(|(_, _, hash)| hash.as_deref() == Some(credential_hash.as_str()))
        .map(|(name, expires_at, _)| PairResult {
            integration_id,
            name,
            credential: credential.to_string(),
            expires_at,
        }))
}

#[derive(Debug, Clone)]
pub struct VerifiedClient {
    pub integration_id: String,
    pub name: String,
    pub project_scope: String,
    pub capabilities: Vec<String>,
    /// The projects it may use now: scope "all" includes projects added after pairing.
    pub projects: Vec<AllowedProject>,
    pub rate_limit_per_minute: i64,
    pub concurrency_limit: i64,
}

/// TS `verifyCredential`: an active, unexpired integration bound to this credential.
/// Records the use like TS `touchLastUsed`.
pub fn verify_credential(
    store: &SqliteStore,
    credential: &str,
) -> BridgeResult<Option<VerifiedClient>> {
    if !credential.starts_with(CREDENTIAL_PREFIX) {
        return Ok(None);
    }
    let now = now_iso();
    let hash = hash_external_mcp_secret(credential);
    let conn = store.connection();
    let row = conn
        .prepare(
            "SELECT integration_id, name, project_scope, capabilities_json,
                    rate_limit_per_minute, concurrency_limit
             FROM external_mcp_integrations
             WHERE credential_hash = ?1 AND revoked_at IS NULL AND expires_at > ?2
               AND audience = 'saint.external-mcp'
             LIMIT 1",
        )
        .and_then(|mut stmt| {
            stmt.query_map([hash.as_str(), now.as_str()], |r| {
                let caps: String = r.get(3)?;
                Ok(VerifiedClient {
                    integration_id: r.get(0)?,
                    name: r.get(1)?,
                    project_scope: r.get(2)?,
                    capabilities: serde_json::from_str::<Vec<String>>(&caps).unwrap_or_default(),
                    projects: Vec::new(),
                    rate_limit_per_minute: r.get(4)?,
                    concurrency_limit: r.get(5)?,
                })
            })?
            .next()
            .transpose()
        })
        .map_err(db_err)?;
    let mut row = row;
    if let Some(client) = &mut row {
        client.projects = allowed_projects(store, client)?;
        conn.execute(
            "UPDATE external_mcp_integrations SET last_used_at = ?1
             WHERE integration_id = ?2 AND revoked_at IS NULL",
            [now.as_str(), client.integration_id.as_str()],
        )
        .map_err(db_err)?;
    }
    Ok(row)
}

#[derive(Debug, Clone)]
pub struct AllowedProject {
    pub project_id: String,
    pub title: String,
    pub workspace_root: String,
}

/// The integration's effective projects, recomputed per request (TS: "all" includes
/// projects added after pairing).
fn allowed_projects(
    store: &SqliteStore,
    client: &VerifiedClient,
) -> BridgeResult<Vec<AllowedProject>> {
    let sql = if client.project_scope == "all" {
        "SELECT p.project_id, p.title, p.workspace_root FROM projection_projects p
         WHERE p.deleted_at IS NULL AND ?1 IS NOT NULL
         ORDER BY p.created_at ASC, p.project_id ASC"
    } else {
        "SELECT p.project_id, p.title, p.workspace_root FROM projection_projects p
         JOIN external_mcp_integration_projects g
           ON g.project_id = p.project_id AND g.integration_id = ?1
         WHERE p.deleted_at IS NULL
         ORDER BY p.created_at ASC, p.project_id ASC"
    };
    store
        .connection()
        .prepare(sql)
        .and_then(|mut stmt| {
            stmt.query_map([client.integration_id.as_str()], |r| {
                Ok(AllowedProject {
                    project_id: r.get(0)?,
                    title: r.get(1)?,
                    workspace_root: r.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(db_err)
}

// ---------------------------------------------------------------------------
// Forwarding to the running server
// ---------------------------------------------------------------------------

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// TS `localErrorResponse`: an error for one message; a notification gets none.
fn local_error(message: &Value, code: i64, text: &str) -> Option<Value> {
    let id = match &message["id"] {
        id @ (Value::String(_) | Value::Number(_)) => id.clone(),
        _ => Value::Null,
    };
    let is_message = message["jsonrpc"] == "2.0" && message["method"].is_string();
    if is_message && message.get("id").is_none() {
        return None;
    }
    Some(rpc_error(id, code, text))
}

/// TS `requestTimeoutForBody`: the server's own limit for the call, and some.
fn request_timeout(message: &Value) -> Duration {
    let params = &message["params"];
    let work = match params["name"].as_str() {
        Some("saint_create_task" | "saint_api_execute") if message["method"] == "tools/call" => {
            CREATE_TIMEOUT
        }
        Some("saint_wait_for_task") if message["method"] == "tools/call" => {
            let wait = params["arguments"]["timeoutMs"]
                .as_f64()
                .unwrap_or(30_000.0);
            Duration::from_millis(wait.clamp(0.0, 60_000.0) as u64)
        }
        _ => Duration::ZERO,
    };
    REQUEST_TIMEOUT.max(work + Duration::from_secs(5))
}

/// Whether running a message twice does the work twice, so that it must not be sent again
/// once the server may have received it.
fn is_repeatable(message: &Value) -> bool {
    let params = &message["params"];
    match params["name"].as_str() {
        Some("saint_send_message") => params["arguments"]["requestId"].is_string(),
        Some("saint_api_execute") => false,
        _ => true,
    }
}

/// How one attempt to reach the server failed.
enum Attempt {
    /// Nothing was sent, or sending it again is harmless.
    Retry(String),
    Final(String),
}

/// Sends stdio messages to the server of one instance.
pub struct Forwarder {
    db_path: PathBuf,
    credential: String,
    http: reqwest::Client,
    /// How long a restarting server is waited for.
    pub(crate) reconnect: Duration,
}

impl Forwarder {
    pub fn new(db_path: PathBuf, credential: String) -> BridgeResult<Self> {
        // The credential goes to this machine only: no proxy and no redirect.
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            db_path,
            credential,
            http,
            reconnect: RECONNECT_TIMEOUT,
        })
    }

    /// TS `verifyPersistedServerRuntime`: finds the server and has it prove who it is.
    async fn verified_origin(&self) -> BridgeResult<String> {
        let runtime = external_mcp_runtime::discover(&self.db_path)?;
        let nonce = random_opaque("");
        let url = format!("{}{}", runtime.origin, external_mcp_runtime::CHALLENGE_PATH);
        let response = self
            .http
            .post(url)
            .header(external_mcp_runtime::CHALLENGE_HEADER, &nonce)
            .timeout(CHALLENGE_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let answer: Value = response.json().await.unwrap_or_default();
        let expected = external_mcp_runtime::runtime_proof(&runtime.secret, &nonce);
        if answer["proof"] != expected.as_str() {
            return Err("The server endpoint did not prove it is the Saint process named by the private runtime-state file.".to_string());
        }
        Ok(runtime.origin)
    }

    async fn attempt(&self, message: &Value) -> Result<(reqwest::StatusCode, String), Attempt> {
        let origin = self.verified_origin().await.map_err(Attempt::Retry)?;
        let timeout = request_timeout(message);
        let sent = self
            .http
            .post(format!("{origin}/mcp/external"))
            .bearer_auth(&self.credential)
            .header("accept", "application/json")
            .json(message)
            .timeout(timeout)
            .send()
            .await;
        let failed = |error: reqwest::Error| {
            if error.is_timeout() {
                Attempt::Final(format!(
                    "Saint did not answer within {} ms.",
                    timeout.as_millis()
                ))
            } else if error.is_connect() || is_repeatable(message) {
                Attempt::Retry(error.to_string())
            } else {
                Attempt::Final("The connection to Saint was lost while it was handling this call. Check whether it took effect before sending it again.".to_string())
            }
        };
        let response = sent.map_err(failed)?;
        let status = response.status();
        Ok((status, response.text().await.map_err(failed)?))
    }

    /// TS `fetchWithRestartRecovery` and `handleMessage`: the server's answer to one message.
    async fn forward(&self, message: &Value) -> Option<Value> {
        let deadline = Instant::now() + self.reconnect;
        let (status, body) = loop {
            match self.attempt(message).await {
                Ok(answer) => break answer,
                Err(Attempt::Retry(_)) if Instant::now() < deadline => {
                    tokio::time::sleep(RETRY_DELAY).await;
                }
                Err(Attempt::Retry(cause)) => {
                    eprintln!("[saint mcp] {cause}");
                    let text = format!("Could not authenticate and reconnect to Saint. Ensure exactly one intended instance is running. {cause}");
                    return local_error(message, -32603, &text);
                }
                Err(Attempt::Final(text)) => {
                    eprintln!("[saint mcp] {text}");
                    return local_error(message, -32603, &text);
                }
            }
        };
        if status == reqwest::StatusCode::UNAUTHORIZED {
            eprintln!("[saint mcp] {CREDENTIAL_REJECTED_MESSAGE}");
            return local_error(message, -32001, CREDENTIAL_REJECTED_MESSAGE);
        }
        if body.trim().is_empty() && status.is_success() {
            return None;
        }
        // A transport error names no request, so the client could not match it to its call.
        match serde_json::from_str::<Value>(&body) {
            Ok(answer) if status.is_success() => Some(answer),
            Ok(answer) if answer["error"]["message"].is_string() => local_error(
                message,
                answer["error"]["code"].as_i64().unwrap_or(-32603),
                answer["error"]["message"].as_str().unwrap_or_default(),
            ),
            _ => {
                let text = format!(
                    "Saint external MCP request failed with HTTP {}.",
                    status.as_u16()
                );
                eprintln!("[saint mcp] {text}");
                local_error(message, -32603, &text)
            }
        }
    }
}

/// Running requests by id, so `notifications/cancelled` reaches each, batched or not.
#[derive(Default)]
struct ActiveRequests(Mutex<HashMap<String, Arc<Notify>>>);

impl ActiveRequests {
    /// Registers a message before anything after it on stdin is read.
    fn start(&self, message: Value) -> (Value, Arc<Notify>) {
        let cancel = Arc::new(Notify::new());
        if let (Some(key), Ok(mut map)) = (request_key(&message["id"]), self.0.lock()) {
            map.insert(key, cancel.clone());
        }
        (message, cancel)
    }

    fn finish(&self, message: &Value, cancel: &Arc<Notify>) {
        if let (Some(key), Ok(mut map)) = (request_key(&message["id"]), self.0.lock()) {
            if map.get(&key).is_some_and(|c| Arc::ptr_eq(c, cancel)) {
                map.remove(&key);
            }
        }
    }

    fn cancel(&self, key: &str) {
        if let Some(cancel) = self.0.lock().ok().and_then(|map| map.get(key).cloned()) {
            cancel.notify_one();
        }
    }
}

fn request_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(format!("string:{s}")),
        Value::Number(n) => Some(format!("number:{n}")),
        _ => None,
    }
}

/// TS `cancelledRequestKeyForLine`: `notifications/cancelled` drops the pending response.
fn cancelled_request_key(message: &Value) -> Option<String> {
    let cancels = message["jsonrpc"] == "2.0"
        && message.get("id").is_none()
        && message["method"] == "notifications/cancelled";
    cancels
        .then(|| request_key(&message["params"]["requestId"]))
        .flatten()
}

/// TS `serveExternalMcpStdio`: newline-delimited JSON-RPC, up to [`MAX_IN_FLIGHT`] lines
/// at once, responses written whole and in completion order. A batch is sent one message at a
/// time, so each keeps its own timeout.
pub async fn serve_stdio<R, W>(
    forwarder: Arc<Forwarder>,
    input: R,
    mut output: W,
) -> BridgeResult<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            let mut framed = line;
            framed.push('\n');
            if output.write_all(framed.as_bytes()).await.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });
    let permits = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
    let active = Arc::new(ActiveRequests::default());
    let mut in_flight = JoinSet::new();
    let mut lines = BufReader::new(input).lines();
    loop {
        let raw = match lines.next_line().await {
            Ok(Some(raw)) => raw,
            Ok(None) => break,
            Err(error) => {
                eprintln!("[saint mcp] stdin read failed: {error}");
                break;
            }
        };
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let refuse = |code: i64, text: &str| {
            let _ = out_tx.send(rpc_error(Value::Null, code, text).to_string());
        };
        let (messages, is_batch) = match serde_json::from_str::<Value>(line) {
            Err(_) => {
                refuse(-32700, "Parse error");
                continue;
            }
            Ok(Value::Array(messages)) if messages.is_empty() => {
                refuse(-32600, "Invalid Request");
                continue;
            }
            Ok(Value::Array(messages)) => (messages, true),
            Ok(message) => (vec![message], false),
        };
        if let (false, Some(key)) = (is_batch, cancelled_request_key(&messages[0])) {
            active.cancel(&key);
            continue;
        }
        while in_flight.try_join_next().is_some() {}
        let permit = permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| e.to_string())?;
        let messages: Vec<_> = messages.into_iter().map(|m| active.start(m)).collect();
        let (forwarder, active, out) = (forwarder.clone(), active.clone(), out_tx.clone());
        in_flight.spawn(async move {
            let _permit = permit;
            let mut answers = Vec::new();
            for (message, cancel) in &messages {
                let answer = tokio::select! {
                    biased;
                    () = cancel.notified() => None,
                    answer = forwarder.forward(message) => answer,
                };
                active.finish(message, cancel);
                answers.extend(answer);
            }
            if answers.is_empty() {
                return;
            }
            let answer = if is_batch {
                Value::Array(answers)
            } else {
                answers.remove(0)
            };
            let _ = out.send(answer.to_string());
        });
    }
    while in_flight.join_next().await.is_some() {}
    drop(out_tx);
    let _ = writer.await;
    Ok(())
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeCommand {
    Serve {
        integration: Option<String>,
        home_dir: Option<String>,
        db_path: Option<PathBuf>,
    },
    Pair {
        code: String,
        home_dir: Option<String>,
        db_path: Option<PathBuf>,
    },
}

const USAGE: &str = "Usage:\n  saint-server mcp pair --code <pairing-code> [--home-dir <dir>] [--db-path <file>]\n  saint-server mcp serve [--integration <id>] [--home-dir <dir>] [--db-path <file>]";

/// Parses `mcp ...` arguments (everything after the executable). `None` when the process
/// is not being run as the bridge.
pub fn parse_cli(args: &[String]) -> Option<Result<BridgeCommand, String>> {
    if args.first().map(String::as_str) != Some("mcp") {
        return None;
    }
    Some(parse_bridge_args(&args[1..]))
}

fn parse_bridge_args(args: &[String]) -> Result<BridgeCommand, String> {
    let sub = args.first().map(String::as_str);
    let mut flags: HashMap<&str, String> = HashMap::new();
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (flag, None),
        };
        if !matches!(
            name,
            "--integration" | "--home-dir" | "--db-path" | "--code"
        ) {
            return Err(format!("Unknown argument \"{flag}\".\n{USAGE}"));
        }
        let value = match inline {
            Some(v) => v,
            None => {
                i += 1;
                args.get(i)
                    .cloned()
                    .ok_or_else(|| format!("Missing value for {name}.\n{USAGE}"))?
            }
        };
        flags.insert(name, value);
        i += 1;
    }
    let home_dir = flags.remove("--home-dir");
    let db_path = flags.remove("--db-path").map(PathBuf::from);
    match sub {
        Some("serve") => {
            if flags.contains_key("--code") {
                return Err(format!("--code is only valid for mcp pair.\n{USAGE}"));
            }
            Ok(BridgeCommand::Serve {
                integration: flags.remove("--integration"),
                home_dir,
                db_path,
            })
        }
        Some("pair") => {
            if flags.contains_key("--integration") {
                return Err(format!(
                    "--integration is only valid for mcp serve.\n{USAGE}"
                ));
            }
            let code = flags
                .remove("--code")
                .filter(|c| !c.trim().is_empty())
                .ok_or_else(|| format!("mcp pair requires --code.\n{USAGE}"))?;
            Ok(BridgeCommand::Pair {
                code: code.trim().to_string(),
                home_dir,
                db_path,
            })
        }
        _ => Err(USAGE.to_string()),
    }
}

/// TS `pairExternalMcpClient`.
pub fn pair_client(
    base_dir: &Path,
    db_path: &Path,
    pairing_code: &str,
) -> BridgeResult<(PairResult, PathBuf)> {
    if !pairing_code.starts_with(PAIRING_PREFIX) {
        return Err(PAIRING_INVALID_MESSAGE.to_string());
    }
    let store = open_instance_db(db_path)?;
    let (pending_path, credential) = load_or_create_pending_credential(base_dir, pairing_code)?;
    let paired = consume_pairing_code(&store, pairing_code, &credential)?
        .ok_or_else(|| PAIRING_INVALID_MESSAGE.to_string())?;
    let store_path = write_client_credential(base_dir, &paired)?;
    let _ = std::fs::remove_file(&pending_path);
    Ok((paired, store_path))
}

/// Runs a parsed bridge command and returns the process exit code. Diagnostics go to
/// stderr only: in `serve` mode stdout carries the MCP protocol.
pub async fn run(command: BridgeCommand) -> i32 {
    match command {
        BridgeCommand::Pair {
            code,
            home_dir,
            db_path,
        } => {
            let base_dir = resolve_base_dir(home_dir.as_deref());
            let db = db_path.unwrap_or_else(|| default_db_path(&base_dir));
            let override_db = db_path_override(&base_dir, &db).map(Path::to_path_buf);
            match pair_client(&base_dir, &db, &code) {
                Ok((paired, store_path)) => {
                    let serve =
                        serve_args(&paired.integration_id, &base_dir, override_db.as_deref());
                    let mut message = String::new();
                    let _ = writeln!(
                        message,
                        "Paired Saint external MCP integration \"{}\".",
                        paired.name
                    );
                    let _ = writeln!(
                        message,
                        "Credential stored privately at {}.",
                        store_path.display()
                    );
                    match current_executable() {
                        Ok(exe) => {
                            let _ = writeln!(
                                message,
                                "Configure the MCP client command as: {}",
                                shell_command(&exe.to_string_lossy(), &serve, cfg!(windows))
                            );
                        }
                        Err(error) => {
                            eprintln!(
                                "[saint mcp] Could not resolve the server executable: {error}"
                            );
                        }
                    }
                    if cfg!(windows) {
                        message.push_str("Windows note: Saint stores this credential under your user profile, but Windows does not expose POSIX 0600 permission checks. Protect the profile and its Saint data directory.\n");
                    }
                    print!("{message}");
                    0
                }
                Err(error) => {
                    eprintln!("External MCP pairing failed: {error}");
                    1
                }
            }
        }
        BridgeCommand::Serve {
            integration,
            home_dir,
            db_path,
        } => {
            let base_dir = resolve_base_dir(home_dir.as_deref());
            let db = db_path.unwrap_or_else(|| default_db_path(&base_dir));
            let setup = read_client_credential(&base_dir, integration.as_deref())
                .and_then(|stored| Forwarder::new(db, stored.credential));
            let forwarder = match setup {
                Ok(forwarder) => Arc::new(forwarder),
                Err(error) => {
                    eprintln!("External MCP stdio bridge stopped: {error}");
                    return 1;
                }
            };
            match serve_stdio(forwarder, tokio::io::stdin(), tokio::io::stdout()).await {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("External MCP stdio bridge stopped: {error}");
                    1
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("saint-mcp-bridge-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seeded_store(scope: &str, caps: &[&str]) -> (SqliteStore, String, String) {
        let store = SqliteStore::open_in_memory().unwrap();
        store.run_migrations().unwrap();
        let now = now_iso();
        store
            .upsert_project(
                "p1",
                "project",
                "Demo",
                "/work/demo",
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        store
            .upsert_project(
                "p2",
                "project",
                "Other",
                "/work/other",
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        let code = new_pairing_code();
        let later = (Utc::now() + chrono::Duration::days(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let caps: Vec<String> = caps.iter().map(ToString::to_string).collect();
        store
            .create_external_mcp_integration(
                "mcp-test",
                "Test",
                "other",
                &caps,
                scope,
                &["p1".to_string()],
                &later,
                &hash_external_mcp_secret(&code),
                &later,
                60,
                2,
            )
            .unwrap();
        (store, "mcp-test".to_string(), code)
    }

    #[test]
    fn hash_matches_typescript_domain_separation() {
        // sha256("saint.external-mcp\0abc")
        let mut hasher = Sha256::new();
        hasher.update(b"saint.external-mcp\0abc");
        assert_eq!(
            hash_external_mcp_secret("abc"),
            hex::encode(hasher.finalize())
        );
        assert!(new_pairing_code().starts_with(PAIRING_PREFIX));
    }

    #[test]
    fn shell_command_quotes_for_each_platform() {
        let args = vec!["mcp".to_string(), "it's here".to_string()];
        assert_eq!(
            shell_command(r"C:\Program Files\Saint\saint-server.exe", &args, true),
            r"& 'C:\Program Files\Saint\saint-server.exe' 'mcp' 'it''s here'"
        );
        assert_eq!(
            shell_command("/opt/saint server", &args, false),
            "'/opt/saint server' 'mcp' 'it'\"'\"'s here'"
        );
    }

    #[test]
    fn parses_serve_and_pair_and_rejects_unknown_flags() {
        let a = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(parse_cli(&a("--port 1")), None);
        assert_eq!(
            parse_cli(&a("mcp serve --integration mcp-1 --home-dir /h")),
            Some(Ok(BridgeCommand::Serve {
                integration: Some("mcp-1".into()),
                home_dir: Some("/h".into()),
                db_path: None,
            }))
        );
        assert_eq!(
            parse_cli(&a("mcp pair --code=syn_pair_v1_x")),
            Some(Ok(BridgeCommand::Pair {
                code: "syn_pair_v1_x".into(),
                home_dir: None,
                db_path: None,
            }))
        );
        assert!(matches!(parse_cli(&a("mcp pair")), Some(Err(_))));
        assert!(matches!(parse_cli(&a("mcp serve --bogus 1")), Some(Err(_))));
        assert!(matches!(parse_cli(&a("mcp stdio")), Some(Err(_))));
    }

    #[test]
    fn pairing_binds_once_and_is_idempotent_for_the_same_credential() {
        let (store, id, code) = seeded_store("selected", &["projects:read"]);
        let credential = random_opaque(CREDENTIAL_PREFIX);
        let paired = consume_pairing_code(&store, &code, &credential)
            .unwrap()
            .unwrap();
        assert_eq!(paired.integration_id, id);
        // Retrying with the same pending credential succeeds; a different one is refused.
        assert!(consume_pairing_code(&store, &code, &credential)
            .unwrap()
            .is_some());
        let other = random_opaque(CREDENTIAL_PREFIX);
        assert!(consume_pairing_code(&store, &code, &other)
            .unwrap()
            .is_none());
        assert!(
            consume_pairing_code(&store, "syn_pair_v1_wrong", &credential)
                .unwrap()
                .is_none()
        );
        let client = verify_credential(&store, &credential).unwrap().unwrap();
        assert_eq!(client.integration_id, id);
        assert!(verify_credential(&store, &other).unwrap().is_none());
        store.revoke_external_mcp_integration(&id).unwrap();
        assert!(verify_credential(&store, &credential).unwrap().is_none());
    }

    #[test]
    fn credential_store_round_trip_refuses_replacement_and_ambiguity() {
        let base = temp_dir("store");
        let paired = PairResult {
            integration_id: "mcp-a".into(),
            name: "A".into(),
            credential: "syn_mcp_v1_one".into(),
            expires_at: now_iso(),
        };
        write_client_credential(&base, &paired).unwrap();
        assert_eq!(
            read_client_credential(&base, None).unwrap().credential,
            "syn_mcp_v1_one"
        );
        let replaced = PairResult {
            credential: "syn_mcp_v1_two".into(),
            ..paired.clone()
        };
        assert!(write_client_credential(&base, &replaced).is_err());
        write_client_credential(
            &base,
            &PairResult {
                integration_id: "mcp-b".into(),
                ..paired
            },
        )
        .unwrap();
        assert!(read_client_credential(&base, None).is_err());
        assert!(read_client_credential(&base, Some("mcp-b")).is_ok());
        assert!(read_client_credential(&base, Some("../x")).is_err());
        let (_, first) = load_or_create_pending_credential(&base, "syn_pair_v1_c").unwrap();
        let (_, again) = load_or_create_pending_credential(&base, "syn_pair_v1_c").unwrap();
        assert_eq!(first, again);
        let _ = std::fs::remove_dir_all(&base);
    }
}
