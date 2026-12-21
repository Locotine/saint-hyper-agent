//! Read-only desktop observations. Never forward a client-selected tool or socket.
use super::super::{rpc_ws::RpcError, AppState};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::time::{timeout, Duration};

fn unavailable() -> RpcError {
    RpcError::with_code(
        "Desktop observation host unavailable or invalid reply.",
        "BACKEND_UNAVAILABLE",
    )
}

async fn reply(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    limit: u64,
) -> Result<Value, RpcError> {
    let mut line = Vec::new();
    reader
        .take(limit)
        .read_until(b'\n', &mut line)
        .await
        .map_err(|_| unavailable())?;
    if !line.ends_with(b"\n") {
        return Err(unavailable());
    }
    serde_json::from_slice(&line).map_err(|_| unavailable())
}

async fn call(name: &'static str, args: Value) -> Result<Value, RpcError> {
    let path = std::env::var("SAINT_CUA_HOST_SOCKET").map_err(|_| unavailable())?;
    let capability = std::env::var("SAINT_BROWSER_HOST_CAPABILITY").map_err(|_| unavailable())?;
    if capability.len() < 32 {
        return Err(unavailable());
    }
    #[cfg(windows)]
    let mut socket = {
        if !path.starts_with(r"\\.\pipe\saint-cua-host-") {
            return Err(unavailable());
        }
        tokio::net::windows::named_pipe::ClientOptions::new()
            .open(path)
            .map_err(|_| unavailable())?
    };
    #[cfg(unix)]
    let mut socket = tokio::net::UnixStream::connect(path)
        .await
        .map_err(|_| unavailable())?;
    let request = json!({"method":"call", "capability":capability, "name":name, "args":args});
    socket
        .write_all(format!("{request}\n").as_bytes())
        .await
        .map_err(|_| unavailable())?;
    let mut response = reply(&mut BufReader::new(socket), 96 * 1024 * 1024).await?;
    let result = &response["result"];
    if response["ok"] != true
        || result["isError"] == true
        || result["structuredContent"]["effect"] == "refused"
    {
        return Err(unavailable());
    }
    Ok(response["result"].take())
}

fn rect(v: &Value) -> Option<Value> {
    let width = v["width"].as_f64().or_else(|| v["w"].as_f64())?;
    let height = v["height"].as_f64().or_else(|| v["h"].as_f64())?;
    if width <= 0. || height <= 0. {
        return None;
    }
    Some(json!({"x":v["x"].as_f64()?, "y":v["y"].as_f64()?, "width":width, "height":height}))
}

fn bounded(v: &Value, max: usize) -> Value {
    let Some(s) = v.as_str() else {
        return Value::Null;
    };
    let mut remaining = max;
    Value::String(
        s.chars()
            .take_while(|c| {
                if c.len_utf16() > remaining {
                    return false;
                }
                remaining -= c.len_utf16();
                true
            })
            .collect(),
    )
}

fn window(w: &Value) -> Option<Value> {
    let pid = w["pid"].as_u64().filter(|v| *v > 0)?;
    let id = w["window_id"].as_u64().filter(|v| *v > 0)?;
    let bounds = rect(&w["bounds"])?;
    let current = w["on_current_space"] != false;
    let mut row = json!({
        "id":format!("cua:{pid}:{id}"), "pid":pid, "bounds":bounds,
        "title":bounded(&w["title"], 1024).as_str().unwrap_or_default(),
        "appName":bounded(&w["app_name"], 1024).as_str().unwrap_or_default(),
        "focused":false, "visible":current && w["is_on_screen"] == true,
        "minimized":current && w["is_on_screen"] == false && w["space_ids"].as_array().is_some_and(|a| !a.is_empty())
    });
    if let Some(focused) = w["keyboard_focused"].as_bool() {
        row["keyboardFocused"] = json!(focused);
    }
    Some(row)
}

fn dimension(v: &Value) -> Result<u64, RpcError> {
    v.as_f64()
        .filter(|n| n.fract() == 0. && (1.0..=32768.0).contains(n))
        .map(|n| n as u64)
        .ok_or_else(unavailable)
}

fn png_dimensions(bytes: &[u8], limit: u32) -> Option<(u32, u32)> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        return None;
    }
    let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
    let height = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
    ((1..=limit).contains(&width) && (1..=limit).contains(&height)).then_some((width, height))
}

fn screenshot(result: &Value, id: Option<&str>) -> Result<Value, RpcError> {
    let data = result["content"]
        .as_array()
        .and_then(|a| a.iter().find(|v| v["type"] == "image"))
        .and_then(|v| v["data"].as_str())
        .ok_or_else(unavailable)?;
    let bytes = STANDARD.decode(data).map_err(|_| unavailable())?;
    let (width, height) = png_dimensions(&bytes, 32768)
        .filter(|_| bytes.len() <= 64 * 1024 * 1024)
        .ok_or_else(|| RpcError::new("Expected a PNG screenshot from the desktop driver."))?;
    let mut image = json!({
        "width":width, "height":height,
        "mimeType":"image/png", "sizeBytes":bytes.len(), "bytesBase64":data, "capturedAt":chrono::Utc::now()
    });
    if let Some(id) = id {
        image["windowId"] = json!(id);
    }
    Ok(image)
}

async fn computer(method: &str, payload: &Value) -> Result<Value, RpcError> {
    let permissions = call("check_permissions", json!({"prompt":false})).await?;
    let grants = &permissions["structuredContent"];
    let access = if cfg!(target_os = "linux") {
        grants["atspi"]
            .as_bool()
            .unwrap_or(grants["accessibility"] == true)
    } else {
        grants["accessibility"] == true
    };
    let capture = grants["screen_recording"].as_bool().unwrap_or(
        cfg!(target_os = "linux")
            && (grants["x11"] == true
                || (grants["wayland"] == true && grants["wayland_enabled"] == true)),
    );
    let mut missing = Vec::new();
    if !access { missing.push("accessibility"); }
    if !capture { missing.push("screenRecording"); }
    if cfg!(target_os = "macos") && grants["input_monitoring"] == false {
        missing.push("inputMonitoring");
    }
    if !missing.is_empty() {
        if matches!(method, "computer.getStatus" | "computer.getThreadState") {
            return Ok(json!({"availability":{
                "kind":"permission-required", "missing":missing, "buildSignature":"unknown",
                "message":"Desktop observation permissions missing."
            }}));
        }
        return Err(RpcError::with_code(
            "Desktop observation permissions missing.",
            "PERMISSION_DENIED",
        ));
    }
    let mut out = json!({"computerId":"desktop","availability":{"kind":"available","backend":"cua"}});
    if method != "computer.listWindows" {
        let screen = call("get_screen_size", json!({})).await?;
        let g = &screen["structuredContent"];
        out["screenSize"] =
            json!({"width":dimension(&g["width"])?, "height":dimension(&g["height"])?});
        if let Some(scale) = g["scale_factor"].as_f64().filter(|s| *s > 0.) {
            out["screenSize"]["scale"] = json!(scale);
        }
        if matches!(method, "computer.getScreenSize" | "computer.getStatus") {
            return Ok(out);
        }
    }
    let mut inventory = call("list_windows", json!({})).await?;
    let rows = inventory["structuredContent"]["windows"]
        .as_array_mut()
        .ok_or_else(unavailable)?;
    rows.sort_by_key(|w| std::cmp::Reverse(w["z_index"].as_i64().unwrap_or(0)));
    let mut windows: Vec<_> = rows.iter().filter_map(window).take(512).collect();
    if method == "computer.getState" {
        let pixels = payload["includeScreenshot"] == true;
        let text = payload["includeText"] == true;
        if let Some(id) = payload.get("windowId") {
            let id = id
                .as_str()
                .ok_or_else(|| RpcError::new("Invalid window id."))?;
            windows.retain(|w| w["id"] == id);
            let w = windows
                .first()
                .ok_or_else(|| RpcError::new("Window no longer available."))?;
            if pixels || text {
                let native = id
                    .rsplit(':')
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(unavailable)?;
                let result = call("get_window_state", json!({"pid":w["pid"], "window_id":native,
                    "include_accessibility_tree":text,"include_screenshot":pixels,"max_elements":1024,"max_depth":25})).await?;
                let data = &result["structuredContent"];
                if data["pid"] != w["pid"] || data["window_id"] != native {
                    return Err(unavailable());
                }
                if pixels {
                    out["screenshot"] = screenshot(&result, Some(id))?;
                }
                if text {
                    let filter = payload["labelContains"]
                        .as_str()
                        .unwrap_or_default()
                        .to_lowercase();
                    let mut children = Vec::new();
                    let mut digest = String::new();
                    for e in data["elements"]
                        .as_array()
                        .ok_or_else(unavailable)?
                        .iter()
                        .take(1024)
                    {
                        let Some(frame) = rect(&e["frame"]) else {
                            continue;
                        };
                        let label = bounded(&e["label"], 1024);
                        let name = label.as_str().unwrap_or_default();
                        if !name.to_lowercase().contains(&filter) {
                            continue;
                        }
                        let role = bounded(&e["role"], 128);
                        let role = role.as_str().unwrap_or("Control");
                        digest.push_str(&format!("{role} {name}\n"));
                        children.push(json!({"role":role,"label":label,"value":bounded(&e["value"],16384),
                            "description":bounded(&e["description"],16384),"frame":frame,"activationPoint":null,
                            "onScreen":w["visible"],"windowId":id,"children":[]}));
                    }
                    out["text"] = json!(digest);
                    out["root"] = json!({"role":"Window","label":w["title"],"value":null,"description":null,
                        "frame":w["bounds"],"activationPoint":null,"onScreen":w["visible"],"windowId":id,
                        "truncated":data["elements_complete"] != true,"children":children});
                }
            }
        } else {
            if pixels {
                out["screenshot"] = screenshot(&call("get_desktop_state", json!({})).await?, None)?;
            }
            out["accessibility"] = json!({"status":"partial","unavailableWindowIds":windows.iter().map(|w| &w["id"]).collect::<Vec<_>>()});
        }
        out["capturedAt"] = json!(chrono::Utc::now());
    }
    out["windows"] = Value::Array(windows);
    Ok(out)
}

#[cfg(any(target_os = "macos", test))]
fn device_node(node: &Value, depth: usize) -> Result<Value, RpcError> {
    if !node.is_object() || depth > 40 {
        return Err(RpcError::new("Invalid simulator accessibility tree."));
    }
    let mut children = Vec::new();
    if let Some(items) = node["children"].as_array() {
        for child in items.iter().take(512) {
            children.push(device_node(child, depth + 1)?);
        }
    }
    let frame = rect(&node["frame"]);
    let point = &node["activationPoint"];
    let mut out = json!({
        "role": bounded(&node["role"],128).as_str().unwrap_or("Unknown"),
        "subrole":bounded(&node["subrole"],128),"label":bounded(&node["label"],1024),
        "value":bounded(&node["value"],1024),"identifier":bounded(&node["identifier"],512),
        "placeholder":bounded(&node["placeholder"],1024),
        "unframed":frame.is_none() || node["unframed"] == true,
        "frame":frame.unwrap_or_else(|| json!({"x":0,"y":0,"width":0,"height":0})),
        "activationPoint":null,"children":children
    });
    if point["x"].is_number() && point["y"].is_number() {
        out["activationPoint"] = json!({"x":point["x"],"y":point["y"]});
    }
    for key in ["focused", "selected", "enabled"] {
        if node[key].is_boolean() {
            out[key] = node[key].clone();
        }
    }
    Ok(out)
}

#[cfg(any(target_os = "macos", test))]
async fn read_device(
    stream: impl tokio::io::AsyncRead + Unpin,
    mut input: impl tokio::io::AsyncWrite + Unpin,
    udid: &str,
) -> Result<Value, RpcError> {
    let mut stream = BufReader::new(stream);
    for (id, method, params) in [
        (1, "attach", json!({"udid":udid})),
        (2, "describe-ui", json!({"maxDepth":40})),
    ] {
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .map_err(|_| RpcError::new("Simulator helper disconnected."))?;
        loop {
            let msg = reply(&mut stream, 16 * 1024 * 1024)
                .await
                .map_err(|_| RpcError::new("Invalid simulator reply."))?;
            if msg.get("id").is_none() && msg["method"].is_string() {
                continue;
            }
            if msg["id"] != id || msg.get("error").is_some() {
                return Err(RpcError::new("Simulator request failed."));
            }
            let data = &msg["result"];
            if id == 2 {
                return Ok(
                    json!({"udid":udid,"capturedAt":chrono::Utc::now(),"root":device_node(&data["tree"],0)?}),
                );
            }
            if data["udid"] != udid || data["capabilities"]["accessibility"] != true {
                return Err(RpcError::new(
                    "Simulator accessibility unavailable for the requested device.",
                ));
            }
            break;
        }
    }
    Err(RpcError::new("Missing simulator response."))
}

#[cfg(target_os = "macos")]
async fn device(state: &AppState, udid: &str) -> Result<Value, RpcError> {
    use crate::provider_runtime::build_spawn_command;
    use std::{
        path::{Path, PathBuf},
        process::Stdio,
    };
    let failure = || {
        RpcError::new("Simulator helper unavailable. Check Xcode and the bundled device-helper.")
    };
    let home = saint_providers::generic_cli::resolve_user_home();
    let source = std::env::var_os("SAINT_DEVICE_HELPER_SOURCE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()?
                .parent()?
                .parent()
                .map(|p| p.join("Resources/device-helper"))
        })
        .filter(|p| p.is_absolute() && p.join("build.sh").is_file())
        .ok_or_else(failure)?;
    let output = state
        .config
        .state_dir
        .join("device-helper")
        .join(env!("CARGO_PKG_VERSION"));
    let binary = output.join("saint-device-helper");
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LOCK.lock().await;
    let developer = if let Some(path) = std::env::var_os("DEVELOPER_DIR") {
        PathBuf::from(path)
    } else {
        let selected = build_spawn_command(Path::new("/usr/bin/xcode-select"))
            .arg("-p")
            .output()
            .await
            .map_err(|_| failure())?;
        PathBuf::from(String::from_utf8_lossy(&selected.stdout).trim())
    };
    let xcode = developer
        .ancestors()
        .find(|p| p.extension().is_some_and(|ext| ext == "app"))
        .ok_or_else(failure)?;
    if !binary.is_file() {
        let status = build_spawn_command(Path::new("/bin/bash"))
            .arg(source.join("build.sh"))
            .arg(&output)
            .current_dir(&source)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await
            .map_err(|_| failure())?;
        if !status.success() {
            return Err(failure());
        }
    }
    let mut cmd = build_spawn_command(Path::new("/usr/bin/sandbox-exec"));
    cmd.arg("-f").arg(source.join("device-helper.sb"));
    for (key, path) in [
        ("USER_HOME", home.clone()),
        ("HELPER_BUNDLE", output),
        ("CORESIM_HOME", home.join("Library/Developer/CoreSimulator")),
        ("CORESIM_LOGS", home.join("Library/Logs/CoreSimulator")),
        ("DARWIN_TMP", std::env::temp_dir()),
        ("XCODE_APP", xcode.to_owned()),
    ] {
        let path = path.canonicalize().unwrap_or(path);
        cmd.arg("-D").arg(format!("{key}={}", path.display()));
    }
    let mut child = cmd
        .arg(binary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failure())?;
    let result = read_device(
        child.stdout.take().ok_or_else(failure)?,
        child.stdin.take().ok_or_else(failure)?,
        udid,
    )
    .await;
    let _ = child.kill().await;
    result
}

#[cfg(any(target_os = "macos", test))]
fn simulator_list(raw: &Value, include_shutdown: bool) -> Result<Value, RpcError> {
    let groups = raw["devices"]
        .as_object()
        .ok_or_else(|| RpcError::new("Could not parse simctl device list"))?;
    let mut devices = Vec::new();
    for (key, rows) in groups {
        let runtime = key.rsplit('.').next().unwrap_or(key);
        let Some(version) = runtime.strip_prefix("iOS-") else {
            continue;
        };
        for device in rows.as_array().into_iter().flatten() {
            let (Some(id), Some(name)) = (device["udid"].as_str(), device["name"].as_str()) else {
                continue;
            };
            if device["isAvailable"] == false
                || id.is_empty()
                || id.len() > 128
                || name.trim().is_empty()
                || name.chars().count() > 256
            {
                continue;
            }
            let state = match device["state"].as_str() {
                Some("Booted") => "booted",
                Some("Booting") => "booting",
                Some("Shutting Down") => "shutting-down",
                _ if include_shutdown => "shutdown",
                _ => continue,
            };
            devices.push(json!({"platform":"ios-simulator","udid":id,"name":name.trim(),"runtime":format!("iOS {}",version.replace('-', ".")),"state":state,"bootSource":"user"}));
        }
    }
    devices.truncate(256);
    Ok(json!({"devices":devices,"availability":{"kind":"available"}}))
}

#[cfg(any(target_os = "macos", all(unix, test)))]
async fn simulator_screenshot(
    xcrun: &std::path::Path,
    home: &std::path::Path,
    payload: &Value,
) -> Result<Value, RpcError> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    // Never accept simctl selectors like "booted" that can resolve to another device.
    let udid = payload["udid"]
        .as_str()
        .filter(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
        .ok_or_else(|| {
            RpcError::with_code("Expected a specific simulator UDID.", "INVALID_INPUT")
        })?;
    let save = match payload.get("save") {
        None => false,
        Some(Value::Bool(save)) => *save,
        _ => {
            return Err(RpcError::with_code(
                "Invalid screenshot save option.",
                "INVALID_INPUT",
            ))
        }
    };
    const MAX_BYTES: u64 = 32 * 1024 * 1024;
    let scratch = super::Scratch::create("device")
        .map_err(|_| RpcError::new("Could not prepare simulator capture."))?;
    let file = scratch.0.join("screenshot.png");
    let mut command = crate::provider_runtime::build_spawn_command(xcrun);
    command
        .args(["simctl", "io", udid, "screenshot"])
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let (mut child, _tree) = saint_providers::process_tree::spawn(&mut command)
        .map_err(|_| RpcError::new("Unable to launch xcrun."))?;
    let status = timeout(Duration::from_secs(30), child.wait())
        .await
        .map_err(|_| RpcError::new("Simulator screenshot timed out."))?
        .map_err(|_| RpcError::new("Could not wait for simulator screenshot."))?;
    if !status.success() {
        return Err(RpcError::new(
            "Simulator capture failed. Check the device is booted.",
        ));
    }
    let invalid = || RpcError::new("Invalid or oversized simulator PNG.");
    let meta = tokio::fs::symlink_metadata(&file)
        .await
        .map_err(|_| invalid())?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    tokio::fs::File::open(file)
        .await
        .map_err(|_| invalid())?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| invalid())?;
    if bytes.len() as u64 != meta.len() || !bytes.ends_with(b"\0\0\0\0IEND\xaeB\x60\x82") {
        return Err(invalid());
    }
    let (width, height) = png_dimensions(&bytes, 16_384).ok_or_else(invalid)?;
    let captured_at = chrono::Utc::now();
    let home = home.to_owned();
    let udid = udid.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut result = json!({
            "udid":udid,"name":format!("simulator-{udid}.png"),"mimeType":"image/png",
            "width":width,"height":height,"sizeBytes":bytes.len(),
            "bytesBase64":STANDARD.encode(&bytes),"capturedAt":captured_at
        });
        if save {
            result["path"] = json!(save_simulator_png(&home, &bytes)?);
        }
        Ok(result)
    })
    .await
    .map_err(|_| RpcError::new("Simulator screenshot processing failed."))?
}

#[cfg(any(target_os = "macos", all(unix, test)))]
fn save_simulator_png(home: &std::path::Path, bytes: &[u8]) -> Result<String, RpcError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let name = format!("simulator-{}.png", uuid::Uuid::new_v4());
    for directory in [
        home.join("Desktop"),
        home.join("Downloads"),
        std::env::temp_dir(),
    ] {
        let path = directory.join(&name);
        let Some(label) = path
            .to_str()
            .filter(|s| path.is_absolute() && s.encode_utf16().count() <= 1024)
        else {
            continue;
        };
        let Ok(mut output) = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
        else {
            continue;
        };
        if output
            .write_all(bytes)
            .and_then(|_| output.sync_all())
            .is_ok()
        {
            return Ok(label.to_owned());
        }
        drop(output);
        let _ = std::fs::remove_file(path);
        return Err(RpcError::new("Failed to write simulator screenshot."));
    }
    Err(RpcError::new("No writable screenshot directory."))
}

pub(super) async fn observe(
    _state: &AppState,
    method: &str,
    payload: &Value,
) -> Result<Value, RpcError> {
    if matches!(
        method,
        "device.describeUi" | "device.list" | "device.screenshot"
    ) {
        #[cfg(not(target_os = "macos"))]
        return Err(RpcError::with_code(
            "iOS Simulator requires macOS and Xcode.",
            "UNSUPPORTED_PLATFORM",
        ));
        #[cfg(target_os = "macos")]
        {
            if method == "device.screenshot" {
                return simulator_screenshot(
                    std::path::Path::new("/usr/bin/xcrun"),
                    &saint_providers::generic_cli::resolve_user_home(),
                    payload,
                )
                .await;
            }
            if method == "device.list" {
                let mut cmd = crate::provider_runtime::build_spawn_command(std::path::Path::new(
                    "/usr/bin/xcrun",
                ));
                cmd.kill_on_drop(true)
                    .args(["simctl", "list", "devices", "--json"]);
                let output = timeout(Duration::from_secs(15), cmd.output())
                    .await
                    .map_err(|_| RpcError::new("Simulator discovery timed out."))?
                    .map_err(|_| RpcError::new("Unable to launch xcrun."))?;
                if !output.status.success() {
                    return Err(RpcError::new(
                        "Unable to list simulators. Check Xcode and its command line tools.",
                    ));
                }
                let raw = serde_json::from_slice(&output.stdout)
                    .map_err(|_| RpcError::new("Invalid simctl response."))?;
                return simulator_list(&raw, payload["includeShutdown"] == true);
            }
            let udid = payload["udid"]
                .as_str()
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 128
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
                })
                .ok_or_else(|| RpcError::with_code("Invalid simulator UDID.", "INVALID_INPUT"))?;
            return timeout(Duration::from_secs(120), device(_state, udid))
                .await
                .map_err(|_| RpcError::new("Simulator request timed out."))?;
        }
    }
    timeout(Duration::from_secs(12), computer(method, payload))
        .await
        .map_err(|_| unavailable())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn simulator_capture_targets_one_device_and_only_saves_on_request() {
        use std::os::unix::fs::PermissionsExt;
        let home = super::super::Scratch::create("sim test").unwrap();
        let bin = home.0.join("xcrun");
        let downloads = home.0.join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        let udid = "CAFEBABE-0000-0000-0000-000000000001";
        let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=").unwrap();
        let source = home.0.join("frame.png");
        std::fs::write(&source, &png).unwrap();
        std::fs::write(
            &bin,
            r#"#!/bin/sh
set -eu
test "$#" = 5
test "$1 $2 $3 $4" = "simctl io CAFEBABE-0000-0000-0000-000000000001 screenshot"
printf '%s' "$5" > "$0.path"
cp "${0%/*}/frame.png" "$5"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        for bad in [json!({"udid":"booted"}), json!({"udid":udid,"save":"yes"})] {
            let error = simulator_screenshot(&bin, &home.0, &bad).await.unwrap_err();
            assert_eq!(error.code.as_deref(), Some("INVALID_INPUT"));
        }
        assert!(!home.0.join("xcrun.path").exists());
        let capture = simulator_screenshot(&bin, &home.0, &json!({"udid":udid}))
            .await
            .unwrap();
        assert_eq!(capture["width"], 1);
        assert_eq!(capture["height"], 1);
        assert_eq!(capture["sizeBytes"], png.len());
        assert_eq!(capture["bytesBase64"], STANDARD.encode(&png));
        assert!(capture.get("path").is_none());
        assert!(downloads.read_dir().unwrap().next().is_none());
        let transient = std::fs::read_to_string(home.0.join("xcrun.path")).unwrap();
        assert!(!std::path::Path::new(&transient).exists());
        let save = json!({"udid":udid,"save":true});
        let saved = simulator_screenshot(&bin, &home.0, &save).await.unwrap();
        let path = std::path::Path::new(saved["path"].as_str().unwrap());
        assert_eq!(path.parent(), Some(downloads.as_path()));
        assert_eq!(std::fs::read(path).unwrap(), png);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        let mut too_wide = png.clone();
        too_wide[16..20].copy_from_slice(&16385u32.to_be_bytes());
        for invalid in [too_wide, png[..24].to_vec(), vec![]] {
            std::fs::write(&source, invalid).unwrap();
            assert!(simulator_screenshot(&bin, &home.0, &save).await.is_err());
        }
        std::fs::remove_file(&source).unwrap();
        assert!(simulator_screenshot(&bin, &home.0, &save).await.is_err());
        assert_eq!(downloads.read_dir().unwrap().count(), 1);
    }

    #[test]
    fn simulator_inventory_filters_unavailable_and_shutdown_devices() {
        let raw = json!({"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-18-2":[
            {"udid":"a","name":"Phone","state":"Booted"},{"udid":"b","name":"Pad","state":"Shutdown"},{"udid":"c","name":"Unavailable","isAvailable":false}
        ]}});
        let active = simulator_list(&raw, false).unwrap();
        assert_eq!(active["devices"][0]["runtime"], "iOS 18.2");
        assert_eq!(active["devices"].as_array().unwrap().len(), 1);
        assert_eq!(
            simulator_list(&raw, true).unwrap()["devices"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn skips_zero_area_windows_and_preserves_native_identity() {
        let mut row = json!({"pid":17,"window_id":42,"bounds":{"x":-1,"y":2,"w":100,"h":0},"is_on_screen":true});
        assert!(window(&row).is_none());
        row["bounds"]["h"] = json!(20);
        let mapped = window(&row).unwrap();
        assert_eq!(mapped["id"], "cua:17:42");
        assert_eq!(mapped["bounds"]["x"], -1.0);
        assert_eq!(mapped["visible"], true);
    }

    #[tokio::test]
    async fn simulator_requires_matching_device_before_reading_tree() {
        let data = b"{\"id\":1,\"result\":{\"udid\":\"dev1\",\"capabilities\":{\"accessibility\":true}}}\n{\"id\":2,\"result\":{\"tree\":{\"role\":\"Window\",\"children\":[{\"role\":\"Button\",\"label\":\"OK\"}]}}}\n";
        assert!(read_device(&data[..], tokio::io::sink(), "dev2")
            .await
            .is_err());
        let result = read_device(&data[..], tokio::io::sink(), "dev1")
            .await
            .unwrap();
        assert_eq!(result["root"]["children"][0]["label"], "OK");
        assert_eq!(result["root"]["unframed"], true);
    }
}
