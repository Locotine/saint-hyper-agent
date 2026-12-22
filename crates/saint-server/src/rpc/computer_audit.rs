//! Owner-only, bounded view of retained Computer mutation logs.
use crate::rpc_ws::RpcError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    sync::LazyLock,
};

#[derive(Serialize, Deserialize, PartialEq)]
struct Position {
    file: String,
    offset: u64,
    fingerprint: String,
}
fn digest(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}
impl Position {
    fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("serializable position"))
    }
    fn parse(value: &Value) -> Result<Self, RpcError> {
        let invalid =
            || RpcError::new("Invalid Computer activity cursor. Refresh the history to continue.");
        let token = value
            .as_str()
            .filter(|s| s.len() <= 512)
            .ok_or_else(invalid)?;
        let bytes = URL_SAFE_NO_PAD.decode(token).map_err(|_| invalid())?;
        let pos: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        for hash in [&pos.file, &pos.fingerprint] {
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            {
                return Err(invalid());
            }
        }
        if pos.offset > 9_007_199_254_740_991 {
            return Err(invalid());
        }
        Ok(pos)
    }
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the borrowed file remains open and info is writable for this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let inode = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok(digest(format!("{}:{inode}", info.dwVolumeSerialNumber)))
}
#[cfg(unix)]
fn identity(file: &File) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok(digest(format!("{}:{}", m.dev(), m.ino())))
}
fn open(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut opts,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() || !path.symlink_metadata()?.is_file() {
        return Err(io::Error::other("Invalid audit file"));
    }
    Ok(file)
}

fn project(line: &[u8], pos: &Position) -> Option<Value> {
    static TS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]{1,3})?Z$",
        )
        .unwrap()
    });
    static TOOL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new("^computer_[a-z_]{1,80}$").unwrap());
    static ID: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new("^[A-Za-z0-9_.:-]{1,128}$").unwrap());
    static CODE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new("^[a-z][a-z0-9_]{0,95}$").unwrap());
    let raw: Value = serde_json::from_slice(line).ok()?;
    let ts = raw["ts"].as_str().filter(|s| TS.is_match(s))?;
    let stamp = chrono::DateTime::parse_from_rfc3339(ts)
        .ok()?
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let tool = raw["tool"].as_str().filter(|s| TOOL.is_match(s))?;
    let effect = raw["effect"].as_str()?;
    if !matches!(
        effect,
        "verified" | "dispatched-unknown" | "not-dispatched" | "refused" | "error"
    ) {
        return None;
    }
    let mut row = json!({"id":digest(pos.encode()),"ts":stamp,"tool":tool,"effect":effect});
    for key in ["threadId", "turnId", "gatewayRequestId", "code"] {
        let pattern = if key == "code" { &CODE } else { &ID };
        if let Some(value) = raw[key].as_str().filter(|s| pattern.is_match(s)) {
            row[key] = json!(value);
        }
    }
    Some(row)
}

fn history(dir: &Path, limit: usize, before: Option<Position>) -> io::Result<Value> {
    let mut bytes = 2 * 1024 * 1024usize;
    let mut rows = 10000;
    let mut truncated = false;
    let mut files = HashSet::new();
    let mut records = Vec::new();
    for suffix in ["", ".1", ".2"] {
        let path = dir.join(format!("computer-audit.jsonl{suffix}"));
        let mut file = match open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let id = identity(&file)?;
        if !files.insert(id.clone()) {
            continue;
        }
        let size = file.metadata()?.len();
        let count = if rows > 0 { size.min(bytes as u64) } else { 0 };
        let start = size - count;
        bytes -= count as usize;
        file.seek(SeekFrom::Start(start))?;
        let mut buf = Vec::new();
        file.take(count).read_to_end(&mut buf)?;
        truncated |=
            start > 0 || buf.len() != count as usize || (!buf.is_empty() && !buf.ends_with(b"\n"));
        let Some(mut end) = buf.iter().rposition(|&b| b == b'\n') else {
            continue;
        };
        loop {
            if rows == 0 {
                truncated = true;
                break;
            }
            let offset = buf[..end]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |i| i + 1);
            if offset == 0 && start > 0 {
                break;
            }
            rows -= 1;
            let line = &buf[offset..end];
            if line.len() > 65536 {
                truncated = true;
            } else if !line.is_empty() {
                let pos = Position {
                    file: id.clone(),
                    offset: start + offset as u64,
                    fingerprint: digest(line),
                };
                if let Some(row) = project(line, &pos) {
                    records.push((pos, row));
                } else {
                    truncated = true;
                }
            }
            if offset == 0 {
                break;
            }
            end = offset - 1;
        }
    }
    let first = before.map_or(0, |cursor| {
        records
            .iter()
            .position(|(p, _)| *p == cursor)
            .or_else(|| {
                let mut matches = records
                    .iter()
                    .enumerate()
                    .filter(|(_, (p, _))| p.fingerprint == cursor.fingerprint);
                let index = matches.next()?.0;
                matches.next().is_none().then_some(index)
            })
            .map_or_else(
                || {
                    truncated = true;
                    records.len()
                },
                |i| i + 1,
            )
    });
    let end = (first + limit).min(records.len());
    let next = (end < records.len()).then(|| records[end - 1].0.encode());
    let entries: Vec<_> = records[first..end].iter().map(|(_, row)| row).collect();
    Ok(
        json!({"entries":entries,"nextCursor":next,"truncated":truncated,"status":if files.is_empty(){"missing"}else{"available"}}),
    )
}

pub(crate) async fn read(dir: &Path, payload: &Value) -> Result<Value, RpcError> {
    let limit = match payload.get("limit") {
        None => 30,
        Some(n) => n
            .as_u64()
            .filter(|n| (1..=100).contains(n))
            .ok_or_else(|| {
                RpcError::new(
                    "Computer activity history supports between 1 and 100 entries per page.",
                )
            })?,
    };
    let before = payload.get("before").map(Position::parse).transpose()?;
    let dir = dir.to_owned();
    let failure = || RpcError::new("Could not read Computer activity history.");
    tokio::task::spawn_blocking(move || history(&dir, limit as usize, before))
        .await
        .map_err(|_| failure())?
        .map_err(|_| failure())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn bounded_redacted_history_survives_rotation() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("computer-audit.jsonl");
        assert_eq!(read(&dir, &json!({})).await.unwrap()["status"], "missing");
        let row = |thread: &str| {
            json!({"ts":"2026-12-20T00:00:00Z","threadId":thread,"effect":"verified","tool":"computer_click","args":"private","code":"not safe"}).to_string()
        };
        std::fs::write(
            &path,
            format!("{}\ninvalid\n{}\npartial", row("old"), row("new")),
        )
        .unwrap();
        let first = read(&dir, &json!({"limit":1})).await.unwrap();
        assert_eq!(first["entries"][0]["threadId"], "new");
        assert_eq!(first["truncated"], true);
        assert!(!first.to_string().contains("private"));
        assert!(first["entries"][0].get("code").is_none());
        std::fs::rename(&path, dir.join("computer-audit.jsonl.1")).unwrap();
        let second = read(&dir, &json!({"before":first["nextCursor"]}))
            .await
            .unwrap();
        assert_eq!(second["entries"][0]["threadId"], "old");
        assert!(second["nextCursor"].is_null());
        assert!(read(&dir, &json!({"before":"../file"})).await.is_err());
        assert!(read(&dir, &json!({"limit":0})).await.is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
