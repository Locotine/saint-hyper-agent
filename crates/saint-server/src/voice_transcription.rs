//! Voice transcription for `server.transcribeVoice` / `server.prewarmVoice`.
//!
//! Ports the TS server's `voiceTranscription.ts`, `chatGptVoiceTranscription.ts`,
//! `voiceUploadAdmission.ts`, and the Codex adapter's voice auth lookup: a normalized
//! 24 kHz WAV clip is validated, then uploaded to ChatGPT's transcription endpoint with the
//! ChatGPT session token read from `codex app-server` (`getAuthStatus` with `includeToken`).
//! Only Codex instances support voice. The token is never logged, returned, or put in a URL.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::rpc_ws::RpcError;

/// `SERVER_VOICE_TRANSCRIPTION_MAX_AUDIO_BYTES` in `packages/contracts/src/server.ts`.
pub const MAX_AUDIO_BYTES: usize = 10 * 1024 * 1024;
/// `SERVER_VOICE_TRANSCRIPTION_MAX_AUDIO_BASE64_CHARS` in `packages/contracts/src/server.ts`.
pub const MAX_AUDIO_BASE64_CHARS: usize = 14_000_000;
const MAX_DURATION_MS: u64 = 120_000;
const REQUIRED_SAMPLE_RATE_HZ: u64 = 24_000;
const MAX_MIME_TYPE_CHARS: usize = 100;

pub const CHATGPT_VOICE_TRANSCRIPTION_URL: &str = "https://chatgpt.com/backend-api/transcribe";
const CHATGPT_VOICE_ORIGIN: &str = "https://chatgpt.com/";
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(30);
const PREWARM_TIMEOUT: Duration = Duration::from_secs(10);
const USER_AGENT: &str = concat!("Saint/", env!("CARGO_PKG_VERSION"));

/// `MAX_CONCURRENT_VOICE_UPLOADS` in `apps/server/src/voiceUploadAdmission.ts`.
const MAX_CONCURRENT_VOICE_UPLOADS: usize = 2;
pub const VOICE_UPLOAD_CAPACITY_ERROR_MESSAGE: &str =
    "Too many voice uploads are already in progress. Try again shortly.";

/// `CODEX_VOICE_AUTH_CACHE_TTL_MS` in `apps/server/src/codexAppServerManager.ts`.
const VOICE_AUTH_CACHE_TTL: Duration = Duration::from_secs(60);
const APP_SERVER_TIMEOUT: Duration = Duration::from_secs(20);

const EXPIRED_LOGIN_MESSAGE: &str = "Your ChatGPT login has expired. Sign in again.";
const REFUSED_MESSAGE: &str = "ChatGPT refused the transcription request from Saint.";
const EMPTY_TEXT_MESSAGE: &str = "The transcription response did not include any text.";
const UNDECODABLE_AUDIO_MESSAGE: &str = "The recorded audio could not be decoded.";

// ---------------------------------------------------------------------------
// Upload admission
// ---------------------------------------------------------------------------

/// Bounds concurrent voice uploads (TS `VoiceUploadAdmissionGate`).
pub struct VoiceUploadAdmissionGate {
    active: AtomicUsize,
    max_concurrent: usize,
}

/// Releases one admission slot when dropped.
pub struct VoiceUploadPermit<'a> {
    gate: &'a VoiceUploadAdmissionGate,
}

impl VoiceUploadAdmissionGate {
    pub const fn new(max_concurrent: usize) -> Self {
        Self {
            active: AtomicUsize::new(0),
            max_concurrent,
        }
    }

    pub fn try_acquire(&self) -> Option<VoiceUploadPermit<'_>> {
        let mut active = self.active.load(Ordering::Acquire);
        while active < self.max_concurrent {
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(VoiceUploadPermit { gate: self }),
                Err(current) => active = current,
            }
        }
        None
    }
}

impl Drop for VoiceUploadPermit<'_> {
    fn drop(&mut self) {
        self.gate.active.fetch_sub(1, Ordering::AcqRel);
    }
}

static VOICE_UPLOAD_GATE: VoiceUploadAdmissionGate =
    VoiceUploadAdmissionGate::new(MAX_CONCURRENT_VOICE_UPLOADS);

// ---------------------------------------------------------------------------
// Provider instance resolution
// ---------------------------------------------------------------------------

/// Resolves the provider instance id a voice request targets, mirroring the TS handler:
/// the instance must exist, be enabled, and use the requested driver; only Codex has voice.
/// `instance_enabled(provider, instance_id)` applies the settings' enabled rules.
pub fn resolve_voice_instance(
    settings: &Value,
    payload: &Value,
    instance_enabled: impl Fn(&str, &str) -> bool,
) -> Result<String, RpcError> {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid_input("provider"))?;
    let requested_instance = payload
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let instance_id = requested_instance.unwrap_or(provider);
    let unavailable = || {
        RpcError::new(format!(
            "Voice transcription provider instance '{instance_id}' is unavailable."
        ))
    };

    let entry = settings
        .get("providerInstances")
        .and_then(|m| m.get(instance_id));
    let driver = match entry.and_then(|e| e.get("driver")).and_then(Value::as_str) {
        Some(driver) => driver.to_string(),
        // Built-in default instances are keyed by their provider kind.
        None if is_provider_kind(instance_id) => instance_id.to_string(),
        None => return Err(unavailable()),
    };
    if driver != provider || !instance_enabled(provider, instance_id) {
        return Err(unavailable());
    }
    if provider != "codex" {
        return Err(RpcError::exception(
            "Error",
            format!("Voice transcription is unavailable for provider '{provider}'."),
        ));
    }
    Ok(instance_id.to_string())
}

fn is_provider_kind(value: &str) -> bool {
    serde_json::from_value::<saint_contracts::ProviderKind>(json!(value)).is_ok()
}

fn invalid_input(field: &str) -> RpcError {
    RpcError::with_code(
        format!("Invalid voice transcription input: {field}."),
        "INVALID_INPUT",
    )
}

/// The Codex runtime a voice request authenticates through.
pub struct VoiceCodexTarget {
    pub instance_id: String,
    pub binary: PathBuf,
    /// Everything set for the account, its Codex home included.
    pub environment: Vec<(String, String)>,
    pub cwd: PathBuf,
}

// ---------------------------------------------------------------------------
// WAV validation
// ---------------------------------------------------------------------------

/// The fields of `ServerVoiceTranscriptionInput` that describe the clip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceClipInput {
    pub mime_type: String,
    pub sample_rate_hz: u64,
    pub duration_ms: u64,
    pub audio_base64: String,
}

/// Decodes the contract fields (schema-level checks, like the TS `Schema.Struct`).
pub fn parse_clip_input(payload: &Value) -> Result<VoiceClipInput, RpcError> {
    let trimmed = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid_input(field))
    };
    let mime_type = trimmed("mimeType")?;
    if mime_type.chars().count() > MAX_MIME_TYPE_CHARS {
        return Err(invalid_input("mimeType"));
    }
    let audio_base64 = trimmed("audioBase64")?;
    if audio_base64.len() > MAX_AUDIO_BASE64_CHARS {
        return Err(invalid_input("audioBase64"));
    }
    let non_negative_int = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_input(field))
    };
    Ok(VoiceClipInput {
        mime_type: mime_type.to_string(),
        sample_rate_hz: non_negative_int("sampleRateHz")?,
        duration_ms: non_negative_int("durationMs")?,
        audio_base64: audio_base64.to_string(),
    })
}

/// Validates the clip and returns the decoded WAV bytes (TS `decodeVoiceAudio`).
pub fn decode_voice_audio(input: &VoiceClipInput) -> Result<Vec<u8>, String> {
    if input.mime_type != "audio/wav" {
        return Err("Only WAV audio is supported for voice transcription.".into());
    }
    if input.sample_rate_hz != REQUIRED_SAMPLE_RATE_HZ {
        return Err("Voice transcription requires 24 kHz mono WAV audio.".into());
    }
    if input.duration_ms == 0 {
        return Err("Voice messages must include a positive duration.".into());
    }
    if input.duration_ms > MAX_DURATION_MS {
        return Err("Voice messages are limited to 120 seconds.".into());
    }

    let normalized: String = input
        .audio_base64
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if normalized.is_empty() || !is_likely_base64(&normalized) {
        return Err(UNDECODABLE_AUDIO_MESSAGE.into());
    }
    let audio = base64::engine::general_purpose::STANDARD
        .decode(normalized.as_bytes())
        .map_err(|_| UNDECODABLE_AUDIO_MESSAGE.to_string())?;
    if audio.is_empty() || audio.len() != expected_base64_decoded_length(&normalized) {
        return Err(UNDECODABLE_AUDIO_MESSAGE.into());
    }
    if audio.len() > MAX_AUDIO_BYTES {
        return Err("Voice messages are limited to 10 MB.".into());
    }
    if !is_likely_wav(&audio) {
        return Err("The recorded audio is not a valid WAV file.".into());
    }
    Ok(audio)
}

/// Same shape as the TS regex `^[A-Za-z0-9+/]+={0,2}$` with a length that is a multiple of 4.
fn is_likely_base64(value: &str) -> bool {
    if value.len() % 4 != 0 {
        return false;
    }
    let body = value.trim_end_matches('=');
    let padding = value.len() - body.len();
    !body.is_empty()
        && padding <= 2
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

fn expected_base64_decoded_length(value: &str) -> usize {
    let padding = if value.ends_with("==") {
        2
    } else if value.ends_with('=') {
        1
    } else {
        0
    };
    (value.len() / 4) * 3 - padding
}

fn is_likely_wav(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

// ---------------------------------------------------------------------------
// Response handling
// ---------------------------------------------------------------------------

fn read_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// TS `readTranscriptionErrorMessage`.
pub fn transcription_error_message(status: u16, body: &[u8]) -> String {
    if status == 403 && body.trim_ascii_start().starts_with(b"<") {
        // A web page instead of an answer is the site's bot protection, not the login.
        return REFUSED_MESSAGE.to_string();
    }
    if status == 401 || status == 403 {
        return EXPIRED_LOGIN_MESSAGE.to_string();
    }
    let payload = serde_json::from_slice::<Value>(body).ok();
    payload
        .as_ref()
        .and_then(|p| {
            read_string(p.get("error").and_then(|e| e.get("message")))
                .or_else(|| read_string(p.get("message")))
        })
        .unwrap_or_else(|| format!("Transcription failed with status {status}."))
}

/// Extracts `{ text }` from a successful response body (`text`, else `transcript`).
pub fn transcription_text(body: &[u8]) -> Result<String, String> {
    let payload = serde_json::from_slice::<Value>(body).ok();
    payload
        .as_ref()
        .and_then(|p| read_string(p.get("text")).or_else(|| read_string(p.get("transcript"))))
        .ok_or_else(|| EMPTY_TEXT_MESSAGE.to_string())
}

// ---------------------------------------------------------------------------
// ChatGPT HTTP transport
// ---------------------------------------------------------------------------

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(USER_AGENT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Reads at most `MAX_RESPONSE_BYTES` of the body; larger bodies are rejected.
async fn read_capped_body(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("Voice transcription request failed: {}", e.without_url()))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err("The transcription response was too large.".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn request_transcription(
    audio: &[u8],
    mime_type: &str,
    token: &str,
) -> Result<(u16, Vec<u8>), String> {
    let part = reqwest::multipart::Part::bytes(audio.to_vec())
        .file_name("voice.wav")
        .mime_str(mime_type)
        .map_err(|_| "Only WAV audio is supported for voice transcription.".to_string())?;
    let form = reqwest::multipart::Form::new().part("file", part);
    let response = http_client()
        .post(CHATGPT_VOICE_TRANSCRIPTION_URL)
        .bearer_auth(token)
        .multipart(form)
        .timeout(TRANSCRIBE_TIMEOUT)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Voice transcription timed out.".to_string()
            } else {
                format!("Voice transcription request failed: {}", e.without_url())
            }
        })?;
    let status = response.status().as_u16();
    let body = read_capped_body(response).await?;
    Ok((status, body))
}

/// Opens (and drops) a connection to the ChatGPT origin so the first upload skips TLS setup.
fn prewarm_connection() {
    tokio::spawn(async {
        let _ = http_client()
            .head(CHATGPT_VOICE_ORIGIN)
            .timeout(PREWARM_TIMEOUT)
            .send()
            .await;
    });
}

// ---------------------------------------------------------------------------
// Codex ChatGPT session auth
// ---------------------------------------------------------------------------

struct CachedAuth {
    key: String,
    loaded_at: Instant,
    token: String,
}

fn auth_cache() -> &'static Mutex<Option<CachedAuth>> {
    static CACHE: OnceLock<Mutex<Option<CachedAuth>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn auth_cache_key(target: &VoiceCodexTarget) -> String {
    json!([
        target.instance_id,
        target.binary.to_string_lossy(),
        target.environment,
    ])
    .to_string()
}

/// TS `resolveVoiceTranscriptionAuth`: reuse a token read within the last minute unless a
/// refresh is required.
async fn resolve_auth(target: &VoiceCodexTarget, refresh: bool) -> Result<String, String> {
    let key = auth_cache_key(target);
    if !refresh {
        let cache = auth_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = cache.as_ref() {
            if cached.key == key && cached.loaded_at.elapsed() < VOICE_AUTH_CACHE_TTL {
                return Ok(cached.token.clone());
            }
        }
    }
    let result = load_auth(target, refresh).await;
    let mut cache = auth_cache().lock().unwrap_or_else(|e| e.into_inner());
    match &result {
        Ok(token) => {
            *cache = Some(CachedAuth {
                key,
                loaded_at: Instant::now(),
                token: token.clone(),
            });
        }
        Err(_) => {
            if cache.as_ref().is_some_and(|c| c.key == key) {
                *cache = None;
            }
        }
    }
    result
}

/// Checks a `getAuthStatus` result: returns the token for ChatGPT logins only.
pub fn token_from_auth_status(status: &Value) -> Result<String, String> {
    let token = read_string(status.get("authToken"))
        .ok_or("No ChatGPT session token is available. Sign in to ChatGPT in Codex.")?;
    match status.get("authMethod").and_then(Value::as_str) {
        Some("chatgpt" | "chatgptAuthTokens") => Ok(token),
        _ => Err("Voice transcription requires a ChatGPT-authenticated Codex session.".into()),
    }
}

/// TS `loadVoiceTranscriptionAuth`: asks a short-lived `codex app-server` for the session
/// token, retrying once with a forced refresh when no token comes back.
async fn load_auth(target: &VoiceCodexTarget, refresh: bool) -> Result<String, String> {
    let mut cmd = crate::provider_runtime::build_spawn_command(&target.binary);
    cmd.envs(target.environment.iter().map(|(name, value)| (name, value)));
    if target.cwd.is_dir() {
        cmd.current_dir(&target.cwd);
    }
    cmd.arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let (mut child, _tree) = saint_providers::process_tree::spawn(&mut cmd)
        .map_err(|e| format!("Failed to start codex app-server: {e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or("Failed to open codex app-server stdin")?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Failed to open codex app-server stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let result = tokio::time::timeout(APP_SERVER_TIMEOUT, async {
        let mut next_id = 0u64;
        // `request: false` sends a notification and returns without waiting for a reply.
        let mut send = async |method: &str, params: Value, request: bool| -> Result<Value, String> {
            let mut req = json!({ "jsonrpc": "2.0", "method": method, "params": params });
            let id = if request {
                next_id += 1;
                req["id"] = json!(next_id);
                next_id
            } else {
                0
            };
            stdin
                .write_all(format!("{req}\n").as_bytes())
                .await
                .map_err(|e| format!("codex app-server write error: {e}"))?;
            stdin
                .flush()
                .await
                .map_err(|e| format!("codex app-server write error: {e}"))?;
            if !request {
                return Ok(Value::Null);
            }
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if msg.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                if let Some(err) = msg.get("error") {
                    return Err(read_string(err.get("message"))
                        .unwrap_or_else(|| format!("Codex app-server rejected {method}.")));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
            Err("Codex app-server closed before responding.".to_string())
        };

        send(
            "initialize",
            json!({
                "clientInfo": { "name": "saint", "title": "Saint", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "experimentalApi": true },
            }),
            true,
        )
        .await?;
        send("initialized", json!({}), false).await?;
        let status_params =
            |refresh: bool| json!({ "includeToken": true, "refreshToken": refresh });
        let mut status = send("getAuthStatus", status_params(refresh), true).await?;
        if read_string(status.get("authToken")).is_none() && !refresh {
            status = send("getAuthStatus", status_params(true), true).await?;
        }
        token_from_auth_status(&status)
    })
    .await
    .unwrap_or_else(|_| Err("Codex app-server timed out reading the ChatGPT session.".into()));

    let _ = child.kill().await;
    result
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

/// `server.prewarmVoice`: warm the HTTPS connection and the auth cache.
pub async fn prewarm_voice(target: &VoiceCodexTarget) -> Result<Value, RpcError> {
    prewarm_connection();
    resolve_auth(target, false).await.map_err(RpcError::new)?;
    Ok(json!({ "ready": true }))
}

/// Takes an upload admission slot, or fails like the TS gate when both are in use.
pub fn acquire_upload_permit() -> Result<VoiceUploadPermit<'static>, RpcError> {
    VOICE_UPLOAD_GATE
        .try_acquire()
        .ok_or_else(|| RpcError::new(VOICE_UPLOAD_CAPACITY_ERROR_MESSAGE))
}

/// `server.transcribeVoice` (TS `transcribeVoiceWithChatGptSession`). The caller holds an
/// upload permit from [`acquire_upload_permit`] for the duration.
pub async fn transcribe_voice(
    target: &VoiceCodexTarget,
    clip: &VoiceClipInput,
) -> Result<Value, RpcError> {
    let adapter_error = |message: String| {
        RpcError::exception(
            "Error",
            format!("Provider adapter request failed (codex) for voice/transcribe: {message}"),
        )
    };
    let audio = decode_voice_audio(clip).map_err(adapter_error)?;
    let token = resolve_auth(target, false).await.map_err(adapter_error)?;
    let (mut status, mut body) = request_transcription(&audio, &clip.mime_type, &token)
        .await
        .map_err(adapter_error)?;
    if status == 401 || status == 403 {
        let token = resolve_auth(target, true).await.map_err(adapter_error)?;
        (status, body) = request_transcription(&audio, &clip.mime_type, &token)
            .await
            .map_err(adapter_error)?;
    }
    if !(200..300).contains(&status) {
        return Err(adapter_error(transcription_error_message(status, &body)));
    }
    let text = transcription_text(&body).map_err(adapter_error)?;
    Ok(json!({ "text": text }))
}

/// Working directory for the auth probe: the request `cwd` when it exists, else `fallback`.
pub fn voice_cwd(payload: &Value, fallback: &Path) -> PathBuf {
    payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| fallback.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav_bytes(len: usize) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        bytes.resize(len.max(16), 0);
        bytes
    }

    fn clip(bytes: &[u8]) -> VoiceClipInput {
        VoiceClipInput {
            mime_type: "audio/wav".into(),
            sample_rate_hz: 24_000,
            duration_ms: 1_000,
            audio_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    #[test]
    fn voice_accepts_valid_wav_and_strips_whitespace() {
        let bytes = wav_bytes(64);
        let mut input = clip(&bytes);
        input.audio_base64 = format!(" {}\n", input.audio_base64.replace('A', "A "));
        assert_eq!(decode_voice_audio(&input).unwrap(), bytes);
    }

    #[test]
    fn voice_rejects_each_wav_rule() {
        let good = clip(&wav_bytes(64));
        let check = |input: VoiceClipInput, expected: &str| {
            assert_eq!(decode_voice_audio(&input).unwrap_err(), expected);
        };
        check(
            VoiceClipInput {
                mime_type: "audio/webm".into(),
                ..good.clone()
            },
            "Only WAV audio is supported for voice transcription.",
        );
        check(
            VoiceClipInput {
                sample_rate_hz: 48_000,
                ..good.clone()
            },
            "Voice transcription requires 24 kHz mono WAV audio.",
        );
        check(
            VoiceClipInput {
                duration_ms: 0,
                ..good.clone()
            },
            "Voice messages must include a positive duration.",
        );
        check(
            VoiceClipInput {
                duration_ms: 120_001,
                ..good.clone()
            },
            "Voice messages are limited to 120 seconds.",
        );
        check(
            VoiceClipInput {
                audio_base64: "not*base64".into(),
                ..good.clone()
            },
            UNDECODABLE_AUDIO_MESSAGE,
        );
        check(
            clip(b"NOPE\0\0\0\0WAVEfmt "),
            "The recorded audio is not a valid WAV file.",
        );
        check(
            clip(&wav_bytes(MAX_AUDIO_BYTES + 3)),
            "Voice messages are limited to 10 MB.",
        );
        assert!(decode_voice_audio(&clip(&wav_bytes(MAX_AUDIO_BYTES))).is_ok());
    }

    #[test]
    fn voice_base64_shape_and_length_checks() {
        assert!(is_likely_base64("QUJD"));
        assert!(is_likely_base64("QUI="));
        assert!(is_likely_base64("QQ=="));
        assert!(!is_likely_base64("QUJ")); // not a multiple of 4
        assert!(!is_likely_base64("Q==="));
        assert!(!is_likely_base64("===="));
        assert!(!is_likely_base64("QU=D"));
        assert!(!is_likely_base64("QU-_"));
        assert_eq!(expected_base64_decoded_length("QUJD"), 3);
        assert_eq!(expected_base64_decoded_length("QUI="), 2);
        assert_eq!(expected_base64_decoded_length("QQ=="), 1);
        // Non-canonical trailing bits fail strict decoding.
        let input = VoiceClipInput {
            audio_base64: "QR==".into(),
            ..clip(&wav_bytes(16))
        };
        assert_eq!(
            decode_voice_audio(&input).unwrap_err(),
            UNDECODABLE_AUDIO_MESSAGE
        );
    }

    #[test]
    fn voice_parse_clip_input_enforces_contract() {
        let payload = json!({
            "mimeType": " audio/wav ", "sampleRateHz": 24000, "durationMs": 5,
            "audioBase64": "UklGRg==",
        });
        let parsed = parse_clip_input(&payload).unwrap();
        assert_eq!(parsed.mime_type, "audio/wav");
        assert_eq!(parsed.duration_ms, 5);
        for broken in [
            json!({ "sampleRateHz": 24000, "durationMs": 5, "audioBase64": "QQ==" }),
            json!({ "mimeType": "audio/wav", "sampleRateHz": -1, "durationMs": 5, "audioBase64": "QQ==" }),
            json!({ "mimeType": "audio/wav", "sampleRateHz": 24000, "durationMs": 5, "audioBase64": "  " }),
            json!({ "mimeType": "x".repeat(101), "sampleRateHz": 24000, "durationMs": 5, "audioBase64": "QQ==" }),
        ] {
            let err = parse_clip_input(&broken).unwrap_err();
            assert_eq!(err.code.as_deref(), Some("INVALID_INPUT"));
        }
        let oversized = json!({
            "mimeType": "audio/wav", "sampleRateHz": 24000, "durationMs": 5,
            "audioBase64": "A".repeat(MAX_AUDIO_BASE64_CHARS + 4),
        });
        assert!(parse_clip_input(&oversized).is_err());
    }

    #[test]
    fn voice_error_message_mapping() {
        let body = br#"{"error":{"message":"bad audio"}}"#;
        assert_eq!(transcription_error_message(400, body), "bad audio");
        assert_eq!(
            transcription_error_message(500, br#"{"message":" busy "}"#),
            "busy"
        );
        assert_eq!(
            transcription_error_message(502, b"<html>"),
            "Transcription failed with status 502."
        );
        assert_eq!(
            transcription_error_message(429, br#"{"error":{"message":""}}"#),
            "Transcription failed with status 429."
        );
        assert_eq!(
            transcription_error_message(401, body),
            EXPIRED_LOGIN_MESSAGE
        );
        assert_eq!(transcription_error_message(403, b""), EXPIRED_LOGIN_MESSAGE);
        assert_eq!(
            transcription_error_message(403, b"\n<!DOCTYPE html>"),
            REFUSED_MESSAGE
        );
    }

    #[test]
    fn voice_response_text_extraction() {
        assert_eq!(transcription_text(br#"{"text":" hi "}"#).unwrap(), "hi");
        assert_eq!(
            transcription_text(br#"{"text":"","transcript":"there"}"#).unwrap(),
            "there"
        );
        for body in [&br#"{"text":"  "}"#[..], b"{}", b"not json", b"[]"] {
            assert_eq!(transcription_text(body).unwrap_err(), EMPTY_TEXT_MESSAGE);
        }
    }

    #[test]
    fn voice_auth_status_requires_chatgpt_token() {
        assert_eq!(
            token_from_auth_status(&json!({ "authMethod": "chatgpt", "authToken": "t" })).unwrap(),
            "t"
        );
        assert!(token_from_auth_status(
            &json!({ "authMethod": "chatgptAuthTokens", "authToken": "t" })
        )
        .is_ok());
        assert_eq!(
            token_from_auth_status(&json!({ "authMethod": "chatgpt" })).unwrap_err(),
            "No ChatGPT session token is available. Sign in to ChatGPT in Codex."
        );
        assert_eq!(
            token_from_auth_status(&json!({ "authMethod": "apikey", "authToken": "t" }))
                .unwrap_err(),
            "Voice transcription requires a ChatGPT-authenticated Codex session."
        );
    }

    #[test]
    fn voice_instance_resolution_errors() {
        let settings = json!({
            "providerInstances": {
                "codex_work": { "driver": "codex" },
                "claude_alt": { "driver": "claudeAgent" },
            }
        });
        let all_enabled = |_: &str, _: &str| true;
        let resolve = |payload: Value| {
            resolve_voice_instance(&settings, &payload, all_enabled).map_err(|e| e.message)
        };
        assert_eq!(resolve(json!({ "provider": "codex" })).unwrap(), "codex");
        assert_eq!(
            resolve(json!({ "provider": "codex", "providerInstanceId": "codex_work" })).unwrap(),
            "codex_work"
        );
        assert_eq!(
            resolve(json!({ "provider": "codex", "providerInstanceId": "missing" })).unwrap_err(),
            "Voice transcription provider instance 'missing' is unavailable."
        );
        assert_eq!(
            resolve(json!({ "provider": "codex", "providerInstanceId": "claude_alt" }))
                .unwrap_err(),
            "Voice transcription provider instance 'claude_alt' is unavailable."
        );
        assert_eq!(
            resolve(json!({ "provider": "claudeAgent" })).unwrap_err(),
            "Voice transcription is unavailable for provider 'claudeAgent'."
        );
        assert_eq!(
            resolve(json!({ "provider": "claudeAgent", "providerInstanceId": "claude_alt" }))
                .unwrap_err(),
            "Voice transcription is unavailable for provider 'claudeAgent'."
        );
        let disabled =
            resolve_voice_instance(&settings, &json!({ "provider": "codex" }), |_, _| false)
                .unwrap_err();
        assert_eq!(
            disabled.message,
            "Voice transcription provider instance 'codex' is unavailable."
        );
    }

    #[test]
    fn voice_upload_gate_limits_concurrency() {
        let gate = VoiceUploadAdmissionGate::new(2);
        let a = gate.try_acquire().unwrap();
        let _b = gate.try_acquire().unwrap();
        assert!(gate.try_acquire().is_none());
        drop(a);
        assert!(gate.try_acquire().is_some());
    }
}
