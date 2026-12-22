//! How the `mcp serve` bridge finds the running server and knows it is the right one
//! (TypeScript `serverRuntimeState.ts`, `externalMcp/runtimeProof.ts` and the discovery half of
//! `externalMcp/bridge.ts`).
//!
//! The server writes its address and a per-process secret to a file only its user can read.
//! Before the bridge sends a credential to that address, the server there must prove it knows
//! the secret, so a process that took over the port gets nothing.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::{is_loopback_host, is_wildcard_host, ServerConfig};

pub(crate) const CHALLENGE_HEADER: &str = "x-saint-runtime-challenge";
pub(crate) const CHALLENGE_PATH: &str = "/api/mcp/external/runtime-challenge";
const PROOF_DOMAIN: &[u8] = b"saint.external-mcp.runtime\0";

/// This process's secret.
pub(crate) static RUNTIME_SECRET: LazyLock<String> = LazyLock::new(|| {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
});

/// HMAC-SHA256 (RFC 2104).
fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new_with_prefix(block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    Sha256::new_with_prefix(block.map(|b| b ^ 0x5c))
        .chain_update(inner.finalize())
        .finalize()
        .into()
}

/// TypeScript `computeExternalMcpRuntimeProof`.
pub(crate) fn runtime_proof(secret: &str, nonce: &str) -> String {
    URL_SAFE_NO_PAD.encode(hmac_sha256(
        secret.as_bytes(),
        &[PROOF_DOMAIN, nonce.as_bytes()],
    ))
}

/// The runtime file of the instance that keeps its database at `db_path`.
pub(crate) fn runtime_state_path(db_path: &Path) -> PathBuf {
    db_path.with_file_name("server-runtime.json")
}

fn origin(config: &ServerConfig) -> String {
    let host = config.host.trim().trim_matches(['[', ']']);
    if is_wildcard_host(host) {
        format!("http://127.0.0.1:{}", config.port)
    } else if host.contains(':') {
        format!("http://[{host}]:{}", config.port)
    } else {
        format!("http://{host}:{}", config.port)
    }
}

/// TypeScript `persistServerRuntimeState`. `config.port` must be the port really bound.
pub fn persist(config: &ServerConfig) -> std::io::Result<()> {
    let path = runtime_state_path(&config.db_path);
    let state = json!({
        "version": 1,
        "pid": std::process::id(),
        "host": config.host,
        "port": config.port,
        "origin": origin(config),
        "startedAt": crate::rpc::features::now_iso(),
        "externalMcpRuntimeSecret": *RUNTIME_SECRET,
    });
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        // Where the umask lets the group write, someone else could swap the file.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir)?.permissions().mode();
        if mode & 0o022 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & !0o022))?;
        }
    }
    // A leftover file must not pass its permissions on.
    if let Err(error) = std::fs::remove_file(&path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error);
        }
    }
    crate::keybindings::write_file_atomically(&path, format!("{state}\n").as_bytes())
}

/// Removes the file at shutdown, unless another server already replaced it.
pub fn clear(config: &ServerConfig) {
    let path = runtime_state_path(&config.db_path);
    let own = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .is_some_and(|state| state["externalMcpRuntimeSecret"] == RUNTIME_SECRET.as_str());
    if own {
        let _ = std::fs::remove_file(&path);
    }
}

/// A running server the bridge may talk to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Runtime {
    pub origin: String,
    pub secret: String,
}

/// Opens the file as TypeScript `readPrivateRuntimeState` does: a regular file of this user
/// that nobody else can read, in a directory nobody else can change.
#[cfg(unix)]
fn read_private(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let shown = path.display();
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let user = unsafe { libc::geteuid() };
    let dir = path.parent().unwrap_or(path);
    let dir_meta = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !dir_meta.is_dir() || dir_meta.uid() != user || dir_meta.mode() & 0o022 != 0 {
        return Err(format!(
            "Runtime-state directory {} must belong to the current user and be writable by no one else.",
            dir.display()
        ));
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("Refusing unsafe runtime-state file {shown}: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("{shown}: {e}"))?;
    if !meta.is_file() || meta.uid() != user || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "Runtime-state file {shown} must belong to the current user and be readable by no one else."
        ));
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw)
        .map_err(|e| format!("{shown}: {e}"))?;
    Ok(raw)
}

/// Windows keeps the Saint home under the user's profile; its access rules are not checked.
#[cfg(not(unix))]
fn read_private(path: &Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Refusing unsafe runtime-state file: {}",
            path.display()
        ));
    }
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(unix)]
fn process_is_alive(pid: i64) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// The challenge settles it.
#[cfg(not(unix))]
fn process_is_alive(pid: i64) -> bool {
    pid > 0
}

/// TypeScript `discoverExternalMcpRuntime`.
pub(crate) fn discover(db_path: &Path) -> Result<Runtime, String> {
    let path = runtime_state_path(db_path);
    let not_running = || {
        format!(
            "No running Saint instance was found under {}. Start Saint first or pass --home-dir for the intended instance.",
            path.parent().unwrap_or(&path).display()
        )
    };
    if !path.exists() {
        return Err(not_running());
    }
    let state: Value = serde_json::from_str(&read_private(&path)?).unwrap_or_default();
    let runtime = || -> Option<(i64, Runtime)> {
        let origin = state["origin"].as_str()?;
        let secret = state["externalMcpRuntimeSecret"].as_str()?;
        let url = reqwest::Url::parse(origin).ok()?;
        let loopback = url.scheme() == "http" && is_loopback_host(url.host_str()?);
        (state["version"] == 1 && loopback && secret.len() >= 32).then(|| {
            let runtime = Runtime {
                origin: origin.to_string(),
                secret: secret.to_string(),
            };
            (state["pid"].as_i64().unwrap_or_default(), runtime)
        })
    };
    let (pid, runtime) =
        runtime().ok_or_else(|| format!("Invalid Saint runtime-state file: {}", path.display()))?;
    if !process_is_alive(pid) {
        return Err(not_running());
    }
    Ok(runtime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231() {
        let hex_of = |bytes: [u8; 32]| hex::encode(bytes);
        assert_eq!(
            hex_of(hmac_sha256(
                b"Jefe",
                &[b"what do ya want ", b"for nothing?"]
            )),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex_of(hmac_sha256(
                &[0xaa; 131],
                &[b"Test Using Larger Than Block-Size Key - Hash Key First"]
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn the_runtime_file_is_private_and_removed_only_by_its_server() {
        let dir = std::env::temp_dir().join(format!("saint-runtime-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = ServerConfig::from_env_and_args();
        config.host = "127.0.0.1".into();
        config.port = 4321;
        config.db_path = dir.join("state.sqlite");
        let path = runtime_state_path(&config.db_path);
        assert!(discover(&config.db_path)
            .unwrap_err()
            .starts_with("No running Saint instance"));
        persist(&config).unwrap();
        let runtime = discover(&config.db_path).unwrap();
        assert_eq!(runtime.origin, "http://127.0.0.1:4321");
        assert_eq!(runtime.secret, *RUNTIME_SECRET);

        let written = std::fs::read_to_string(&path).unwrap();
        let rewrite = |key: &str, value: Value| {
            let mut state: Value = serde_json::from_str(&written).unwrap();
            state[key] = value;
            std::fs::write(&path, state.to_string()).unwrap();
        };
        rewrite("origin", json!("http://192.0.2.1:4321"));
        assert!(discover(&config.db_path)
            .unwrap_err()
            .starts_with("Invalid Saint"));
        rewrite("externalMcpRuntimeSecret", json!("x".repeat(43)));
        clear(&config);
        assert!(path.exists(), "another server's file stays");
        std::fs::write(&path, &written).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let open = std::fs::Permissions::from_mode(0o644);
            std::fs::set_permissions(&path, open).unwrap();
            assert!(discover(&config.db_path)
                .unwrap_err()
                .contains("readable by no one else"));
        }
        clear(&config);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
