// FILE: page_frame.rs
// Purpose: Shows the HTML files of the file viewer in web views of their own. WebKit runs an
//          iframe on the thread of the page around it, so a heavy or busy page froze the app.
// Layer: Desktop shell

use serde::Deserialize;
#[cfg(not(test))]
use {
    crate::browser::linux_overlay,
    std::collections::HashMap,
    std::sync::Mutex,
    tauri::{AppHandle, LogicalPosition, LogicalSize, Manager},
};

use crate::browser::BrowserPanelBounds;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageFramePlaceInput {
    pub id: String,
    pub url: String,
    /// `None` hides the page, which keeps its state.
    pub bounds: Option<BrowserPanelBounds>,
    pub zoom: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageFrameInput {
    pub id: String,
}

const LABEL: &str = "page-frame-";

/// Only a preview a Saint server serves: this one, or a remote host's through its tunnel.
fn preview_url(url: &str) -> Option<url::Url> {
    let url = url::Url::parse(url).ok()?;
    let web = matches!(url.scheme(), "http" | "https");
    (web && url.path().starts_with("/api/html-preview/")).then_some(url)
}

fn label(id: &str) -> Option<String> {
    let safe = !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    safe.then(|| format!("{LABEL}{id}"))
}

/// The address each frame was given. Its lock also keeps the changes in order.
#[cfg(not(test))]
static FRAMES: Mutex<Option<HashMap<String, url::Url>>> = Mutex::new(None);

#[cfg(test)]
pub fn place(_app: &tauri::AppHandle, _input: &PageFramePlaceInput) -> Result<(), String> {
    Ok(())
}

/// Shows, moves or hides a frame. Not on the main thread: creating a web view waits for it.
#[cfg(not(test))]
pub fn place(app: &AppHandle, input: &PageFramePlaceInput) -> Result<(), String> {
    let label = label(&input.id).ok_or("The frame's id is invalid.")?;
    let url = preview_url(&input.url).ok_or("Only HTML previews can be shown.")?;
    let mut frames = FRAMES.lock().unwrap_or_else(|error| error.into_inner());
    let frames = frames.get_or_insert_with(HashMap::new);
    let current = app.get_webview(&label);
    let bounds = input.bounds.filter(|at| at.width > 1.0 && at.height > 1.0);
    let Some(bounds) = bounds else {
        if let Some(webview) = current {
            let _ = webview.hide();
        }
        return Ok(());
    };
    let position = LogicalPosition::new(bounds.x, bounds.y);
    let size = LogicalSize::new(bounds.width, bounds.height);
    let webview = match current {
        Some(webview) => {
            if frames.get(&label) != Some(&url) {
                webview.navigate(url.clone()).map_err(|error| error.to_string())?;
            }
            webview
        }
        None => {
            let window = app.get_window("main").ok_or("The window is closed.")?;
            let address = tauri::WebviewUrl::External(url.clone());
            let builder = tauri::webview::WebviewBuilder::new(&label, address)
                .focused(false)
                .on_navigation(|url| {
                    matches!(url.scheme(), "http" | "https" | "about" | "blob" | "data")
                })
                .on_new_window(|url, _| {
                    let _ = crate::desktop_open_external(url.to_string());
                    tauri::webview::NewWindowResponse::Deny
                })
                .on_download(|_, event| match event {
                    tauri::webview::DownloadEvent::Requested { destination, .. } => {
                        crate::sanitize_webview_download_destination(destination)
                    }
                    _ => true,
                });
            let created = window.add_child(builder, position, size);
            created.map_err(|error| error.to_string())?
        }
    };
    frames.insert(label.clone(), url);
    let _ = webview.set_position(position);
    let _ = webview.set_size(size);
    #[cfg(target_os = "linux")]
    linux_overlay::place(&webview, &label, (bounds.x, bounds.y, bounds.width, bounds.height));
    let _ = webview.set_zoom(input.zoom);
    let _ = webview.show();
    Ok(())
}

#[cfg(test)]
pub fn close(_app: &tauri::AppHandle, _id: Option<&str>) {}

/// Closes a frame, or all of them.
#[cfg(not(test))]
pub fn close(app: &AppHandle, id: Option<&str>) {
    let wanted = id.map(label);
    let mut frames = FRAMES.lock().unwrap_or_else(|error| error.into_inner());
    for (label, webview) in app.webviews() {
        let mine = match &wanted {
            Some(wanted) => wanted.as_deref() == Some(label.as_str()),
            None => label.starts_with(LABEL),
        };
        if mine {
            let _ = webview.hide();
            // WebKitGTK keeps the process of a closed page, and a heavy page holds gigabytes.
            #[cfg(target_os = "linux")]
            let _ = webview.with_webview(|platform| {
                webkit2gtk::WebViewExt::terminate_web_process(&platform.inner());
            });
            let _ = webview.close();
            linux_overlay::remove(&label);
            if let Some(frames) = frames.as_mut() {
                frames.remove(&label);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{label, preview_url};

    #[test]
    fn a_frame_shows_only_previews_of_a_saint_server() {
        assert!(preview_url("http://127.0.0.1:3773/api/html-preview/g/index.html").is_some());
        for url in [
            "http://127.0.0.1:3773/",
            "https://example.com/page",
            "file:///api/html-preview/x",
            "tauri://localhost/api/html-preview/x",
            "nonsense",
        ] {
            assert!(preview_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn a_frame_never_takes_the_name_of_another_web_view() {
        assert_eq!(label("a1-b2").as_deref(), Some("page-frame-a1-b2"));
        for id in ["", "../main", "a b", &"x".repeat(65)] {
            assert!(label(id).is_none(), "{id}");
        }
    }
}
