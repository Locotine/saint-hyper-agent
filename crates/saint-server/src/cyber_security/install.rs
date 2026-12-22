//! Fetches a scanner the first time it is needed (TypeScript `cyberSecurity/scanners/install.ts` and
//! `scannerRelease.ts`): downloads the pinned official release, checks its sha256, and keeps the
//! one executable in a cache folder. Nothing ships in the app; a remote host fetches only what
//! it runs. The nuclei templates are fetched the same way.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const MAX_DOWNLOAD_BYTES: usize = 600 * 1024 * 1024;
const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_REDIRECTS: usize = 5;
const TEMPLATES: &str = "nuclei-templates";

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Pin {
    pub version: String,
    pub sha256: HashMap<String, String>,
}
pub(super) type Pins = HashMap<String, Pin>;

/// The same pins the scanner-pack build uses.
pub(super) fn pinned() -> &'static Pins {
    static PINS: OnceLock<Pins> = OnceLock::new();
    PINS.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../../packages/shared/src/scannerPins.json"
        ))
        .expect("scannerPins.json is valid")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    /// The project publishes no build for this machine.
    Unsupported,
    Download,
    /// It did not match the pin and was discarded.
    Checksum,
    /// The cache folder is not writable.
    Write,
}

#[derive(Debug, Clone)]
pub(super) struct InstallError {
    pub kind: Failure,
    pub message: String,
}

impl InstallError {
    fn new(kind: Failure, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// What the person has to do, when only they can fix it.
    pub fn attention(&self, label: &str, tools: &Path) -> Option<String> {
        let message = &self.message;
        match self.kind {
            Failure::Write => Some(format!(
                "Could not save {label} under {}: {message} Free space or fix the folder's permissions, or install {label} and put it on PATH.",
                tools.display()
            )),
            Failure::Download => Some(format!(
                "Could not download {label} ({message}). This machine must be able to reach github.com; allow it, or install {label} and put it on PATH."
            )),
            Failure::Unsupported | Failure::Checksum => None,
        }
    }
}

pub(super) type Download =
    Arc<dyn Fn(String) -> BoxFuture<'static, Result<Vec<u8>, String>> + Send + Sync>;

pub(super) fn official() -> Download {
    Arc::new(|url| Box::pin(async move { download_official(&url).await }))
}

/// Only GitHub's own hosts: the release page and the storage it redirects to.
fn is_official(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && (matches!(host, "github.com" | "codeload.github.com")
            || host.ends_with(".githubusercontent.com"))
}

/// The innermost cause, which is the part a person can act on ("connection refused").
fn reason(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut cause: &dyn std::error::Error = &error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

async fn download_official(start: &str) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let too_large = || "The download is larger than expected.".to_string();
    let mut url = reqwest::Url::parse(start).map_err(|error| error.to_string())?;
    for _ in 0..=MAX_REDIRECTS {
        let host = url.host_str().unwrap_or_default().to_string();
        if !is_official(&url) {
            return Err(format!("Refusing to download from {host}."));
        }
        let mut response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|error| format!("GET {host} failed: {}", reason(error)))?;
        if response.status().is_redirection() {
            let next = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| format!("Redirect from {host} without a location."))?;
            url = url.join(next).map_err(|error| error.to_string())?;
            continue;
        }
        if !response.status().is_success() {
            return Err(format!("GET {host} failed: {}", response.status().as_u16()));
        }
        if response.content_length().unwrap_or(0) > MAX_DOWNLOAD_BYTES as u64 {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(reason)? {
            if bytes.len() + chunk.len() > MAX_DOWNLOAD_BYTES {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(bytes);
    }
    Err("Too many redirects.".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    TarGz,
    Zip,
    Raw,
}

struct Release {
    repo: &'static str,
    asset: String,
    kind: Kind,
}

/// `<os>-<arch>` in Node's names, as the pins are keyed.
pub(super) fn current_host() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        arch => arch,
    };
    format!("{os}-{arch}")
}

/// The official release asset of a scanner, or `None` when the project publishes none for `host`.
fn release(name: &str, version: &str, host: &str) -> Option<Release> {
    let (os, arch) = host.split_once('-')?;
    let x64 = match arch {
        "x64" => true,
        "arm64" => false,
        _ => return None,
    };
    let windows = os == "win32";
    let mac = os == "darwin";
    if !windows && !mac && os != "linux" {
        return None;
    }
    let go_arch = if x64 { "amd64" } else { "arm64" };
    let go_os = if windows { "windows" } else { os };
    let archive = if windows {
        ("zip", Kind::Zip)
    } else {
        ("tar.gz", Kind::TarGz)
    };
    Some(match name {
        "gitleaks" => Release {
            repo: "gitleaks/gitleaks",
            asset: format!("gitleaks_{version}_{go_os}_{arch}.{}", archive.0),
            kind: archive.1,
        },
        "osv-scanner" => Release {
            repo: "google/osv-scanner",
            asset: format!(
                "osv-scanner_{go_os}_{go_arch}{}",
                if windows { ".exe" } else { "" }
            ),
            kind: Kind::Raw,
        },
        // The next three publish no Windows arm64 build.
        "trivy" | "hadolint" | "nuclei" if windows && !x64 => return None,
        "trivy" => Release {
            repo: "aquasecurity/trivy",
            asset: format!(
                "trivy_{version}_{}{}.{}",
                match os {
                    "win32" => "windows-",
                    "darwin" => "macOS-",
                    _ => "Linux-",
                },
                if x64 { "64bit" } else { "ARM64" },
                archive.0
            ),
            kind: archive.1,
        },
        "hadolint" => Release {
            repo: "hadolint/hadolint",
            asset: match (windows, mac) {
                (true, _) => "hadolint-windows-x86_64.exe".into(),
                (_, mac) => format!(
                    "hadolint-{}-{}",
                    if mac { "macos" } else { "linux" },
                    if x64 { "x86_64" } else { "arm64" }
                ),
            },
            kind: Kind::Raw,
        },
        "nuclei" => Release {
            repo: "projectdiscovery/nuclei",
            asset: format!(
                "nuclei_{version}_{}_{go_arch}.zip",
                if mac { "macOS" } else { go_os }
            ),
            kind: Kind::Zip,
        },
        _ => return None,
    })
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// ---------------------------------------------------------------------------
// Archives
// ---------------------------------------------------------------------------

/// Calls `visit` with each regular file of a gzipped tar until it returns `false`.
fn read_tar(
    archive: &[u8],
    mut visit: impl FnMut(String, &mut dyn Read) -> std::io::Result<bool>,
) -> std::io::Result<()> {
    let mut tar = flate2::read::GzDecoder::new(archive).take(MAX_UNPACKED_BYTES);
    let mut long_path: Option<String> = None;
    loop {
        let mut header = [0u8; 512];
        match tar.read_exact(&mut header) {
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            other => other?,
        }
        if header.iter().all(|byte| *byte == 0) {
            return Ok(());
        }
        let field = |start: usize, length: usize| {
            let bytes = &header[start..start + length];
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(length);
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        };
        let size = u64::from_str_radix(field(124, 12).trim(), 8).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "Corrupt tar header.")
        })?;
        let kind = header[156];
        let mut data = (&mut tar).take(size.div_ceil(512) * 512);
        let mut keep_going = true;
        match kind {
            // PAX header of the next entry; only a long path matters here.
            b'x' => {
                let mut text = String::new();
                (&mut data).take(size).read_to_string(&mut text)?;
                long_path = text.lines().find_map(|line| {
                    let (_, pair) = line.split_once(' ')?;
                    Some(pair.strip_prefix("path=")?.to_string())
                });
            }
            b'g' => {}
            _ => {
                let prefix = field(345, 155);
                let name = long_path.take().unwrap_or_else(|| {
                    if prefix.is_empty() {
                        field(0, 100)
                    } else {
                        format!("{prefix}/{}", field(0, 100))
                    }
                });
                if matches!(kind, b'0' | 0) {
                    let name = name.strip_prefix("./").unwrap_or(&name).to_string();
                    keep_going = visit(name, &mut (&mut data).take(size))?;
                }
            }
        }
        if !keep_going {
            return Ok(());
        }
        std::io::copy(&mut data, &mut std::io::sink())?;
    }
}

fn tar_file(archive: &[u8], wanted: &str) -> std::io::Result<Option<Vec<u8>>> {
    let mut found = None;
    read_tar(archive, |name, data| {
        if name != wanted {
            return Ok(true);
        }
        let mut bytes = Vec::new();
        data.read_to_end(&mut bytes)?;
        found = Some(bytes);
        Ok(false)
    })?;
    Ok(found)
}

fn zip_file(zip: &[u8], wanted: &str) -> Result<Option<Vec<u8>>, String> {
    let corrupt = || "Corrupt zip archive.".to_string();
    let u16_at = |at: usize| {
        zip.get(at..at + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]) as usize)
            .ok_or_else(corrupt)
    };
    let u32_at = |at: usize| {
        zip.get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
            .ok_or_else(corrupt)
    };
    let end = zip
        .windows(22)
        .rposition(|window| window.starts_with(b"PK\x05\x06"))
        .ok_or("Not a zip archive.")?;
    let mut at = u32_at(end + 16)?;
    for _ in 0..u16_at(end + 10)? {
        if zip.get(at..at + 4) != Some(b"PK\x01\x02") {
            return Err(corrupt());
        }
        let name_length = u16_at(at + 28)?;
        let name = zip
            .get(at + 46..at + 46 + name_length)
            .ok_or_else(corrupt)?;
        if name == wanted.as_bytes() {
            let local = u32_at(at + 42)?;
            let start = local + 30 + u16_at(local + 26)? + u16_at(local + 28)?;
            let data = zip
                .get(start..start + u32_at(at + 20)?)
                .ok_or_else(corrupt)?;
            return match u16_at(at + 10)? {
                0 => Ok(Some(data.to_vec())),
                8 => {
                    let mut bytes = Vec::new();
                    flate2::read::DeflateDecoder::new(data)
                        .take(MAX_UNPACKED_BYTES)
                        .read_to_end(&mut bytes)
                        .map_err(|error| error.to_string())?;
                    Ok(Some(bytes))
                }
                method => Err(format!("Unsupported zip compression method {method}.")),
            };
        }
        at += 46 + name_length + u16_at(at + 30)? + u16_at(at + 32)?;
    }
    Ok(None)
}

/// The executable at the root of a release asset; nothing else in it is read.
fn executable(kind: Kind, bytes: Vec<u8>, name: &str) -> Result<Vec<u8>, String> {
    let found = match kind {
        Kind::Raw => Some(bytes),
        Kind::Zip => zip_file(&bytes, name)?,
        Kind::TarGz => tar_file(&bytes, name).map_err(|error| error.to_string())?,
    };
    found
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| format!("{name} is not in its release archive."))
}

/// The templates of a release archive by their path under the templates folder: template, payload
/// and workflow files only, nothing hidden and no documentation.
fn templates_of(archive: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut files = BTreeMap::new();
    read_tar(archive, |name, data| {
        let Some((_, relative)) = name.split_once('/') else {
            return Ok(true);
        };
        let wanted = relative.contains('/')
            && !relative.contains('\\')
            && relative
                .split('/')
                .all(|part| !part.is_empty() && !part.starts_with('.'))
            && [".yaml", ".yml", ".json", ".txt"]
                .iter()
                .any(|extension| relative.ends_with(extension));
        if wanted {
            let mut bytes = Vec::new();
            data.read_to_end(&mut bytes)?;
            files.insert(relative.to_string(), bytes);
        }
        Ok(true)
    })
    .map_err(|error| error.to_string())?;
    if files.is_empty() {
        return Err("The nuclei-templates archive is empty.".into());
    }
    Ok(files)
}

/// GitHub's tag archives are not byte-stable, so the templates are pinned by what they contain.
fn templates_digest(files: &BTreeMap<String, Vec<u8>>) -> String {
    let mut hash = Sha256::new();
    for (path, contents) in files {
        hash.update(format!("{TEMPLATES}/{path}\0{}\n", sha256(contents)));
    }
    hex::encode(hash.finalize())
}

// ---------------------------------------------------------------------------
// Installing
// ---------------------------------------------------------------------------

/// Where an installed tool, or the templates, live.
pub(super) fn installed_dir(tools: &Path, name: &str, pins: &Pins) -> PathBuf {
    let version = pins.get(name).map_or("unpinned", |pin| &pin.version);
    tools.join(format!("{name}-{version}"))
}

pub(super) fn file_name(name: &str, host: &str) -> String {
    if host.starts_with("win32-") {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// One install per folder at a time, so two scans never download the same tool twice.
async fn lock(folder: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    type Locks = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;
    static LOCKS: OnceLock<Locks> = OnceLock::new();
    let lock = LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap()
        .entry(folder.to_path_buf())
        .or_default()
        .clone();
    lock.lock_owned().await
}

/// Writes into a private folder next to `folder`, then renames it into place, so a half-written
/// install is never used.
fn publish(
    folder: &Path,
    write: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), InstallError> {
    let parent = folder.parent().unwrap_or(folder);
    let work = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
    let result = std::fs::create_dir_all(&work)
        .and_then(|()| write(&work))
        .and_then(|()| match std::fs::remove_dir_all(folder) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => std::fs::rename(&work, folder),
        });
    result.map_err(|error| {
        let _ = std::fs::remove_dir_all(&work);
        InstallError::new(
            Failure::Write,
            format!("Could not write to {}: {error}", parent.display()),
        )
    })
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, InstallError> + Send + 'static,
) -> Result<T, InstallError> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err(InstallError::new(Failure::Write, error.to_string())))
}

/// Makes sure a scanner is installed under `tools` and returns its executable.
pub(super) async fn tool(
    name: &str,
    tools: &Path,
    host: &str,
    pins: &Pins,
    download: &Download,
) -> Result<PathBuf, InstallError> {
    let folder = installed_dir(tools, name, pins);
    let file = file_name(name, host);
    let target = folder.join(&file);
    let _guard = lock(&folder).await;
    if target.is_file() {
        return Ok(target);
    }
    let unsupported = |message: String| InstallError::new(Failure::Unsupported, message);
    let no_build = || unsupported(format!("{name} publishes no build for {host}."));
    let pin = pins.get(name).ok_or_else(no_build)?;
    let release = release(name, &pin.version, host).ok_or_else(no_build)?;
    let expected = pin
        .sha256
        .get(host)
        .ok_or_else(|| unsupported(format!("{name} has no pinned checksum for {host}.")))?
        .clone();
    let url = format!(
        "https://github.com/{}/releases/download/v{}/{}",
        release.repo, pin.version, release.asset
    );
    let bytes = download(url)
        .await
        .map_err(|message| InstallError::new(Failure::Download, message))?;
    let name = name.to_string();
    blocking(move || {
        if sha256(&bytes) != expected {
            return Err(InstallError::new(
                Failure::Checksum,
                format!(
                    "The downloaded {name} does not match its pinned checksum and was discarded."
                ),
            ));
        }
        let contents = executable(release.kind, bytes, &file)
            .map_err(|message| InstallError::new(Failure::Checksum, message))?;
        publish(&folder, |work| {
            let path = work.join(&file);
            std::fs::write(&path, contents)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
            }
            Ok(())
        })?;
        Ok(target)
    })
    .await
}

/// Makes sure the pinned nuclei templates are under `tools` and returns their folder.
pub(super) async fn templates(
    tools: &Path,
    pins: &Pins,
    download: &Download,
) -> Result<PathBuf, InstallError> {
    let folder = installed_dir(tools, TEMPLATES, pins);
    let _guard = lock(&folder).await;
    if folder.is_dir() {
        return Ok(folder);
    }
    let (version, expected) = pins
        .get(TEMPLATES)
        .and_then(|pin| Some((&pin.version, pin.sha256.get("content")?.clone())))
        .ok_or_else(|| {
            InstallError::new(Failure::Unsupported, "The nuclei templates are not pinned.")
        })?;
    let url = format!(
        "https://github.com/projectdiscovery/nuclei-templates/archive/refs/tags/v{version}.tar.gz"
    );
    let archive = download(url)
        .await
        .map_err(|message| InstallError::new(Failure::Download, message))?;
    blocking(move || {
        let files = templates_of(&archive)
            .map_err(|message| InstallError::new(Failure::Download, message))?;
        if templates_digest(&files) != expected {
            return Err(InstallError::new(
                Failure::Checksum,
                "The downloaded nuclei templates do not match their pinned digest and were discarded.",
            ));
        }
        publish(&folder, |work| {
            for (relative, contents) in &files {
                let path = work.join(relative);
                std::fs::create_dir_all(path.parent().unwrap_or(work))?;
                std::fs::write(path, contents)?;
            }
            Ok(())
        })?;
        Ok(folder)
    })
    .await
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) fn scratch() -> PathBuf {
        let path = std::env::temp_dir().join(format!("saint-cs-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        for (name, contents) in files {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            let size = format!("{:011o}", contents.len());
            header[124..135].copy_from_slice(size.as_bytes());
            header[156] = b'0';
            gzip.write_all(&header).unwrap();
            gzip.write_all(contents).unwrap();
            gzip.write_all(&vec![
                0;
                contents.len().next_multiple_of(512) - contents.len()
            ])
            .unwrap();
        }
        gzip.write_all(&[0; 1024]).unwrap();
        gzip.finish().unwrap()
    }

    fn zip(name: &str, contents: &[u8]) -> Vec<u8> {
        let mut deflate =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        deflate.write_all(contents).unwrap();
        let data = deflate.finish().unwrap();
        let sizes = [data.len() as u32, contents.len() as u32];
        let mut local = b"PK\x03\x04".to_vec();
        local.resize(26, 0);
        local.extend((name.len() as u16).to_le_bytes());
        local.extend([0, 0]);
        local.extend(name.as_bytes());
        local.extend(&data);
        let mut central = b"PK\x01\x02".to_vec();
        central.resize(10, 0);
        central.extend(8u16.to_le_bytes());
        central.resize(20, 0);
        central.extend(sizes[0].to_le_bytes());
        central.extend(sizes[1].to_le_bytes());
        central.extend((name.len() as u16).to_le_bytes());
        central.resize(46, 0);
        central.extend(name.as_bytes());
        let mut end = b"PK\x05\x06".to_vec();
        end.resize(10, 0);
        end.extend(1u16.to_le_bytes());
        end.extend((central.len() as u32).to_le_bytes());
        end.extend((local.len() as u32).to_le_bytes());
        end.extend([0, 0]);
        [local, central, end].concat()
    }

    fn pins(name: &str, key: &str, sha: String) -> Pins {
        let pin = Pin {
            version: "1.2.3".into(),
            sha256: HashMap::from([(key.to_string(), sha)]),
        };
        HashMap::from([(name.to_string(), pin)])
    }

    /// Serves `bytes` for every URL and counts the calls.
    fn serve(bytes: Vec<u8>) -> (Download, Arc<AtomicUsize>, Arc<Mutex<String>>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let url = Arc::new(Mutex::new(String::new()));
        let (counted, seen) = (calls.clone(), url.clone());
        let download: Download = Arc::new(move |asked| {
            counted.fetch_add(1, Ordering::SeqCst);
            *seen.lock().unwrap() = asked;
            let bytes = bytes.clone();
            Box::pin(async move { Ok(bytes) })
        });
        (download, calls, url)
    }

    #[test]
    fn every_pinned_build_has_a_release_asset() {
        for name in ["gitleaks", "osv-scanner", "trivy", "hadolint", "nuclei"] {
            let pin = &pinned()[name];
            for host in pin.sha256.keys() {
                assert!(release(name, &pin.version, host).is_some(), "{name} {host}");
            }
            let arm = release(name, &pin.version, "win32-arm64").is_some();
            assert_eq!(arm, pin.sha256.contains_key("win32-arm64"), "{name}");
        }
        let asset = |name, host| release(name, "9", host).unwrap().asset;
        assert_eq!(asset("trivy", "darwin-arm64"), "trivy_9_macOS-ARM64.tar.gz");
        assert_eq!(asset("nuclei", "linux-x64"), "nuclei_9_linux_amd64.zip");
        assert_eq!(asset("gitleaks", "win32-x64"), "gitleaks_9_windows_x64.zip");
    }

    #[tokio::test]
    async fn installs_once_from_each_archive_kind() {
        for (host, bytes, file) in [
            (
                "linux-x64",
                tar_gz(&[("README.md", b"x"), ("gitleaks", b"tool")]),
                "gitleaks",
            ),
            ("win32-x64", zip("gitleaks.exe", b"tool"), "gitleaks.exe"),
        ] {
            let tools = scratch();
            let pins = pins("gitleaks", host, sha256(&bytes));
            let (download, calls, url) = serve(bytes);
            let install = || tool("gitleaks", &tools, host, &pins, &download);
            let (first, second) = tokio::join!(install(), install());
            assert_eq!(first.unwrap(), second.unwrap());
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let path = tools.join("gitleaks-1.2.3").join(file);
            assert_eq!(std::fs::read(path).unwrap(), b"tool");
            assert!(url
                .lock()
                .unwrap()
                .starts_with("https://github.com/gitleaks/gitleaks/releases/download/v1.2.3/"));
            std::fs::remove_dir_all(tools).unwrap();
        }
    }

    #[tokio::test]
    async fn discards_what_does_not_match_its_pin() {
        let tools = scratch();
        let (download, ..) = serve(b"tampered".to_vec());
        let pins = pins("hadolint", "linux-x64", sha256(b"original"));
        let error = tool("hadolint", &tools, "linux-x64", &pins, &download)
            .await
            .unwrap_err();
        assert_eq!(error.kind, Failure::Checksum);
        assert!(error.attention("hadolint", &tools).is_none());
        assert_eq!(std::fs::read_dir(&tools).unwrap().count(), 0);
        let error = tool("hadolint", &tools, "win32-arm64", &pins, &download)
            .await
            .unwrap_err();
        assert_eq!(error.kind, Failure::Unsupported);
        std::fs::remove_dir_all(tools).unwrap();
    }

    #[tokio::test]
    async fn installs_templates_by_the_digest_of_their_contents() {
        let archive = tar_gz(&[
            ("nuclei-templates-1/http/a.yaml", b"id: a"),
            ("nuclei-templates-1/.github/x.yml", b"no"),
            ("nuclei-templates-1/README.md", b"no"),
            ("nuclei-templates-1/http/../../evil.yaml", b"no"),
        ]);
        let digest =
            sha256(format!("nuclei-templates/http/a.yaml\0{}\n", sha256(b"id: a")).as_bytes());
        let tools = scratch();
        let (download, ..) = serve(archive);
        let bad = pins(TEMPLATES, "content", "0".repeat(64));
        let error = templates(&tools, &bad, &download).await.unwrap_err();
        assert_eq!(error.kind, Failure::Checksum);
        let folder = templates(&tools, &pins(TEMPLATES, "content", digest), &download)
            .await
            .unwrap();
        assert_eq!(std::fs::read(folder.join("http/a.yaml")).unwrap(), b"id: a");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        std::fs::remove_dir_all(tools).unwrap();
    }

    #[test]
    fn downloads_only_from_github_over_https() {
        for (url, official) in [
            ("https://github.com/a/b", true),
            ("https://objects.githubusercontent.com/x", true),
            ("https://codeload.github.com/x", true),
            ("http://github.com/a", false),
            ("https://github.com.evil.test/a", false),
            ("https://evilgithubusercontent.com/a", false),
            ("https://user@github.com/a", false),
        ] {
            assert_eq!(is_official(&url.parse().unwrap()), official, "{url}");
        }
    }

    /// Downloads every pinned scanner for this machine and the templates (about 200 MB).
    #[tokio::test]
    #[ignore = "downloads the official releases"]
    async fn official_releases_match_their_pins() {
        let tools = scratch();
        let host = current_host();
        let download = official();
        let install = |name| tool(name, &tools, &host, pinned(), &download);
        let (a, b, c, d, e, f) = tokio::join!(
            install("gitleaks"),
            install("osv-scanner"),
            install("trivy"),
            install("hadolint"),
            install("nuclei"),
            templates(&tools, pinned(), &download),
        );
        for result in [a, b, c, d, e, f] {
            result.unwrap();
        }
        std::fs::remove_dir_all(tools).unwrap();
    }
}
