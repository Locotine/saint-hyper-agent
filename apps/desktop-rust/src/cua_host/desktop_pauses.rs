// FILE: cua_host/desktop_pauses.rs
// Purpose: Pauses Computer while the desktop is locked or asleep (Linux).
// Layer: Desktop Computer-Use host.

use std::sync::Arc;

use futures_util::StreamExt;
use zbus::zvariant::OwnedValue;
use zbus::{Connection, MatchRule, MessageStream};

use super::CuaDriverHost;

const SCREEN_LOCK: &str = "screen-lock";
const SYSTEM_SLEEP: &str = "system-sleep";

/// The screen savers that report the lock: the freedesktop name (KDE and most
/// others) and GNOME's own.
const SCREEN_SAVERS: [(&str, &str); 2] = [
    (
        "org.freedesktop.ScreenSaver",
        "/org/freedesktop/ScreenSaver",
    ),
    ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver"),
];

fn report<T, E: std::fmt::Display>(what: &str, result: Result<T, E>) {
    if let Err(error) = result {
        eprintln!("[saint-desktop-rust] Computer cannot watch {what}: {error}");
    }
}

/// Watches the lock and sleep signals for as long as the app runs.
pub(super) fn watch(host: Arc<CuaDriverHost>) {
    for (interface, path) in SCREEN_SAVERS {
        let host = Arc::clone(&host);
        tauri::async_runtime::spawn(async move {
            report(interface, watch_lock(host, interface, path).await);
        });
    }
    tauri::async_runtime::spawn(async move {
        report("system sleep", watch_sleep(host).await);
    });
}

async fn follow(
    connection: &Connection,
    interface: &str,
    member: &str,
    path: &str,
    mut on_change: impl FnMut(bool),
) -> zbus::Result<()> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(interface)?
        .member(member)?
        .path(path)?
        .build()
        .to_owned();
    let mut signals = MessageStream::for_match_rule(rule, connection, Some(16)).await?;
    while let Some(message) = signals.next().await {
        if let Ok(active) = message?.body().deserialize::<bool>() {
            on_change(active);
        }
    }
    Ok(())
}

async fn watch_lock(
    host: Arc<CuaDriverHost>,
    interface: &'static str,
    path: &'static str,
) -> zbus::Result<()> {
    let connection = Connection::session().await?;
    // Signals alone miss an app that starts while the screen is already locked.
    // A desktop without this screen saver answers with an error, which is not a lock.
    let owned: bool = connection
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &interface,
        )
        .await?
        .body()
        .deserialize()?;
    if owned {
        if let Ok(reply) = connection
            .call_method(Some(interface), path, Some(interface), "GetActive", &())
            .await
        {
            if reply.body().deserialize::<bool>().unwrap_or(false) {
                host.pause_desktop(SCREEN_LOCK);
            }
        }
    }
    follow(&connection, interface, "ActiveChanged", path, |locked| {
        set_paused(&host, SCREEN_LOCK, locked);
    })
    .await
}

async fn watch_sleep(host: Arc<CuaDriverHost>) -> zbus::Result<()> {
    const MANAGER: &str = "org.freedesktop.login1.Manager";
    const PATH: &str = "/org/freedesktop/login1";
    let connection = Connection::system().await?;
    let preparing: OwnedValue = connection
        .call_method(
            Some("org.freedesktop.login1"),
            PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(MANAGER, "PreparingForSleep"),
        )
        .await?
        .body()
        .deserialize()?;
    if bool::try_from(preparing).unwrap_or(false) {
        host.pause_desktop(SYSTEM_SLEEP);
    }
    follow(&connection, MANAGER, "PrepareForSleep", PATH, |sleeping| {
        set_paused(&host, SYSTEM_SLEEP, sleeping);
    })
    .await
}

fn set_paused(host: &Arc<CuaDriverHost>, reason: &str, paused: bool) {
    if paused {
        host.pause_desktop(reason);
    } else {
        host.resume_desktop(reason);
    }
}
