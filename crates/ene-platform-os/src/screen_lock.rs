//! Reads desktop lock state from standard, local D-Bus services.

use zbus::{Connection, Proxy, zvariant::OwnedObjectPath};

#[derive(Debug)]
pub struct ScreenLock {
    logind: Option<Proxy<'static>>,
    screensaver: Option<Proxy<'static>>,
}

impl ScreenLock {
    pub async fn open() -> Option<Self> {
        let state = Self {
            logind: logind().await,
            screensaver: screensaver().await,
        };
        (state.logind.is_some() || state.screensaver.is_some()).then_some(state)
    }

    pub async fn active(&self) -> Option<bool> {
        let logind = match &self.logind {
            Some(proxy) => proxy.get_property::<bool>("LockedHint").await.ok(),
            None => None,
        };
        let screensaver = match &self.screensaver {
            Some(proxy) => proxy.call::<_, _, bool>("GetActive", &()).await.ok(),
            None => None,
        };
        match (logind, screensaver) {
            (None, None) => None,
            (locked, active) => Some(locked.unwrap_or(false) || active.unwrap_or(false)),
        }
    }
}

async fn logind() -> Option<Proxy<'static>> {
    let system = Connection::system().await.ok()?;
    let manager = Proxy::new(
        &system,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .ok()?;
    let session: Option<OwnedObjectPath> = match std::env::var("XDG_SESSION_ID")
        .ok()
        .filter(|id| !id.is_empty())
    {
        Some(id) => manager.call("GetSession", &(id,)).await.ok(),
        None => None,
    };
    let path = match session {
        Some(path) => path,
        None => manager
            .call("GetSessionByPID", &(std::process::id(),))
            .await
            .ok()?,
    };
    Proxy::new_owned(
        system.clone(),
        "org.freedesktop.login1",
        path,
        "org.freedesktop.login1.Session",
    )
    .await
    .ok()
}

async fn screensaver() -> Option<Proxy<'static>> {
    let session = Connection::session().await.ok()?;
    for (name, path) in [
        (
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
        ),
        ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver"),
    ] {
        let Ok(proxy) = Proxy::new_owned(session.clone(), name, path, name).await else {
            continue;
        };
        if proxy.call::<_, _, bool>("GetActive", &()).await.is_ok() {
            return Some(proxy);
        }
    }
    None
}
