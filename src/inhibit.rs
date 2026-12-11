//! `org.freedesktop.impl.portal.Inhibit`: an app asks that the screen stays on, the machine does
//! not suspend, or the session does not end, for as long as its request lives.
//!
//! What each flag turns into:
//! - idle (8): a `zwp_idle_inhibitor_v1` on a surface of our own. jff keeps the screen awake while
//!   such an inhibitor exists (see `wayland::Handle::inhibit_idle`).
//! - suspend (4): a logind `sleep` inhibitor lock.
//! - logout (1): a logind `shutdown` inhibitor lock.
//! - user switch (2): nothing in jff or logind stands for it, so it is not honoured.
//!
//! The request object lives until the app closes it (or the portal frontend does when the app
//! leaves the bus), that is when everything taken here is let go.
//!
//! The backend method has no response code, so the one way to say that nothing was inhibited is a
//! D-Bus error. xdg-desktop-portal does not pass it on to the app yet
//! (flatpak/xdg-desktop-portal-gtk#465), this side is ready for when it does.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue};
use zbus::{interface, ObjectServer};

use crate::dbus::{blocking, lock, Backend};

const FLAG_LOGOUT: u32 = 1;
const FLAG_USER_SWITCH: u32 = 2;
const FLAG_SUSPEND: u32 = 4;
const FLAG_IDLE: u32 = 8;

/// Everything one `Inhibit` call took.
#[derive(Default)]
struct Held {
    /// The idle inhibitor on the Wayland side.
    idle: Option<u64>,
    /// logind inhibitor locks: they last as long as the descriptor is open.
    locks: Vec<OwnedFd>,
}

type HeldMap = Arc<Mutex<HashMap<String, Held>>>;

/// Let go of what the request at `path` took.
fn release(backend: &Backend, held: &HeldMap, path: &str) {
    let Some(taken) = lock(held).remove(path) else {
        return;
    };
    if let Some(id) = taken.idle {
        backend.wl.release_idle(id);
    }
    // The locks go with `taken`.
    tracing::info!("Inhibit {path} released");
}

pub struct Inhibit {
    pub backend: Arc<Backend>,
    held: HeldMap,
}

impl Inhibit {
    pub fn new(backend: Arc<Backend>) -> Self {
        Self {
            backend,
            held: Arc::default(),
        }
    }
}

/// The request an `Inhibit` call hands out: closing it ends the inhibition.
struct InhibitRequest {
    backend: Arc<Backend>,
    held: HeldMap,
    path: String,
}

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl InhibitRequest {
    async fn close(&self, #[zbus(object_server)] server: &ObjectServer) {
        release(&self.backend, &self.held, &self.path);
        let _ = server.remove::<InhibitRequest, _>(self.path.as_str()).await;
    }
}

/// The session `CreateMonitor` hands out. jff has nothing to report about the session state, so
/// it only exists for the app to close.
struct MonitorSession {
    path: String,
}

#[interface(name = "org.freedesktop.impl.portal.Session")]
impl MonitorSession {
    async fn close(&self, #[zbus(object_server)] server: &ObjectServer) {
        let _ = server.remove::<MonitorSession, _>(self.path.as_str()).await;
        tracing::info!("monitor session {} closed", self.path);
    }

    #[zbus(signal)]
    async fn closed(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

#[interface(name = "org.freedesktop.impl.portal.Inhibit")]
impl Inhibit {
    /// `Inhibit(handle, app_id, window, flags, options)`. Succeeds when at least one of the
    /// asked-for kinds is in place, fails when none is.
    async fn inhibit(
        &self,
        handle: ObjectPath<'_>,
        app_id: &str,
        _window: &str,
        flags: u32,
        options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let path = handle.to_string();
        let who = if app_id.is_empty() {
            "an application"
        } else {
            app_id
        };
        let why = options
            .get("reason")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "requested through the inhibit portal".to_string());
        tracing::info!("Inhibit from {who:?}: flags {flags:#x}, {why:?} ({path})");

        let known = FLAG_LOGOUT | FLAG_USER_SWITCH | FLAG_SUSPEND | FLAG_IDLE;
        if flags & known == 0 {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "no known inhibit flag in {flags:#x}"
            )));
        }

        let mut held = Held::default();
        let mut failures: Vec<String> = Vec::new();

        if flags & FLAG_IDLE != 0 {
            let wl = self.backend.wl.clone();
            match blocking(move || wl.inhibit_idle()).await {
                Ok(id) => held.idle = Some(id),
                Err(err) => failures.push(format!("idle: {err:#}")),
            }
        }
        for (flag, what, name) in [
            (FLAG_SUSPEND, "sleep", "suspend"),
            (FLAG_LOGOUT, "shutdown", "logout"),
        ] {
            if flags & flag == 0 {
                continue;
            }
            match logind_lock(what, who, &why).await {
                Ok(fd) => held.locks.push(fd),
                Err(err) => failures.push(format!("{name}: {err}")),
            }
        }
        if flags & FLAG_USER_SWITCH != 0 {
            failures.push("user switch: not supported".into());
        }

        if held.idle.is_none() && held.locks.is_empty() {
            let why = failures.join("; ");
            tracing::warn!("Inhibit {path}: nothing could be inhibited ({why})");
            return Err(zbus::fdo::Error::NotSupported(format!(
                "nothing could be inhibited: {why}"
            )));
        }
        for failure in &failures {
            tracing::warn!("Inhibit {path}: not inhibited, {failure}");
        }

        lock(&self.held).insert(path.clone(), held);
        let request = InhibitRequest {
            backend: self.backend.clone(),
            held: self.held.clone(),
            path: path.clone(),
        };
        let request_path = OwnedObjectPath::from(handle);
        if let Err(err) = server.at(request_path, request).await {
            release(&self.backend, &self.held, &path);
            return Err(zbus::fdo::Error::Failed(format!(
                "could not export the request object: {err}"
            )));
        }
        Ok(())
    }

    /// `CreateMonitor(handle, session_handle, app_id, window) -> response`.
    async fn create_monitor(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _window: &str,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> u32 {
        let path = session_handle.to_string();
        tracing::info!("CreateMonitor from {app_id:?}: {path}");
        let session = MonitorSession { path: path.clone() };
        match server.at(session_handle.clone(), session).await {
            Ok(_) => 0,
            Err(err) => {
                tracing::error!("could not export the monitor session: {err}");
                2
            }
        }
    }

    /// An app answering a query-end-session: nothing to do, jff never sends one.
    fn query_end_response(&self, _session_handle: ObjectPath<'_>) {}

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        3
    }
}

/// Take a logind inhibitor lock of kind `what` ("sleep", "shutdown"). It lasts as long as the
/// returned descriptor stays open.
async fn logind_lock(what: &str, who: &str, why: &str) -> Result<OwnedFd, String> {
    let connection = zbus::Connection::system()
        .await
        .map_err(|e| format!("no system bus: {e}"))?;
    let reply = connection
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &(what, who, why, "block"),
        )
        .await
        .map_err(|e| format!("logind refused the {what} lock: {e}"))?;
    reply
        .body()
        .deserialize::<OwnedFd>()
        .map_err(|e| format!("logind gave no descriptor: {e}"))
}
