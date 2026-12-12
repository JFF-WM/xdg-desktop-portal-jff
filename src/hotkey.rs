//! The Wayland side of GlobalShortcuts: binds `xx-hotkey-v1` hotkeys in jff on behalf of apps and
//! reports what happens to them.
//!
//! It has a connection and a thread of its own, apart from the capture side in `wayland.rs`: the
//! two need different globals, and global shortcuts must work without the capture protocols (and
//! the other way round).
//!
//! One hotkey is one `xx_hotkey_v1` object. `set_app_id` belongs to a manager and may be sent only
//! once, so each hotkey gets a manager of its own (bound, used, destroyed at once: the protocol
//! keeps the hotkeys of a destroyed manager valid). That way every hotkey carries the id of the
//! app that asked, which is what `jff msg hotkeys` shows, not the portal's.
//!
//! Callers get a [`Handle`]: `bind` blocks until jff has said `bound` or `denied`, later events
//! (`triggered`, `released`, `revoked`) come on the channel the caller passed in.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use wayland_client::globals::{registry_queue_init, GlobalList, GlobalListContents};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle, WEnum};

use crate::trigger::Spec;

pub mod bindings {
    //! Client bindings for xx-hotkey-v1, generated from `protocols/xx-hotkey-v1.xml` (copied from
    //! jff, which serves the same file).
    #![allow(non_camel_case_types, dead_code, unused_imports, clippy::all)]

    pub mod client {
        use wayland_client;
        use wayland_client::protocol::*;

        pub mod __interfaces {
            use wayland_client::backend as wayland_backend;
            use wayland_client::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocols/xx-hotkey-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_client_code!("protocols/xx-hotkey-v1.xml");
    }
}

use bindings::client::xx_hotkey_manager_v1::XxHotkeyManagerV1;
use bindings::client::xx_hotkey_v1::{self, DenyReason, XxHotkeyV1};

/// How long jff gets to answer a commit. It answers at once, this only keeps a stuck compositor
/// from holding a D-Bus call forever.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// What happened to a bound hotkey. `time` is jff's millisecond timestamp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Triggered {
        time: u32,
    },
    Released {
        time: u32,
    },
    /// jff withdrew the binding (the config changed, `global-hotkeys` went off, ...). No more
    /// events follow.
    Revoked {
        message: String,
    },
}

/// Events of every hotkey of a session, with the id `bind` returned.
pub type Events = async_channel::Sender<(u64, Event)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denial {
    AlreadyBound,
    NotPermitted,
    /// A reason this build does not know (a newer protocol).
    Other,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BindError {
    /// jff offers no `xx_hotkey_manager_v1`: `global-hotkeys` is off.
    NoManager,
    Denied {
        reason: Denial,
        message: String,
    },
    /// The hotkey was released or the thread ended before jff answered.
    Gone(String),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoManager => write!(
                f,
                "jff does not offer xx-hotkey-v1 (turn on `global-hotkeys` in its config)"
            ),
            Self::Denied { reason, message } if message.is_empty() => {
                write!(f, "jff denied the trigger ({reason:?})")
            }
            Self::Denied { reason, message } => {
                write!(f, "jff denied the trigger ({reason:?}): {message}")
            }
            Self::Gone(why) => write!(f, "{why}"),
        }
    }
}

type BindReply = mpsc::Sender<Result<u64, BindError>>;

enum Command {
    Available(mpsc::Sender<bool>),
    Bind {
        app_id: String,
        spec: Spec,
        description: String,
        events: Events,
        reply: BindReply,
    },
    Release(u64),
}

/// How the rest of the program talks to the hotkey thread. Cheap to clone.
#[derive(Clone)]
pub struct Handle {
    commands: mpsc::Sender<Command>,
    waker: Arc<OwnedFd>,
}

impl Handle {
    fn send(&self, command: Command) -> Result<()> {
        self.commands
            .send(command)
            .map_err(|_| anyhow!("the hotkey thread is gone"))?;
        let byte = 1u8;
        // SAFETY: writes one byte from a live local to a pipe we own.
        unsafe { libc::write(self.waker.as_raw_fd(), (&byte as *const u8).cast(), 1) };
        Ok(())
    }

    /// Whether jff offers hotkeys right now. Blocks until the thread answers.
    pub fn available(&self) -> bool {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Available(tx)).is_ok() && rx.recv().unwrap_or(false)
    }

    /// Bind `spec` as a hotkey of `app_id` (empty: no id is sent). Blocks until jff accepts or
    /// denies it. The returned id names the hotkey in later events and in `release`.
    pub fn bind(
        &self,
        app_id: &str,
        spec: Spec,
        description: &str,
        events: Events,
    ) -> Result<u64, BindError> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Bind {
            app_id: app_id.to_string(),
            spec,
            description: description.to_string(),
            events,
            reply: tx,
        })
        .map_err(|e| BindError::Gone(e.to_string()))?;
        match rx.recv_timeout(ANSWER_TIMEOUT) {
            Ok(answer) => answer,
            Err(_) => Err(BindError::Gone("jff did not answer the commit".into())),
        }
    }

    /// Let go of a hotkey. Unknown ids are ignored.
    pub fn release(&self, id: u64) {
        let _ = self.send(Command::Release(id));
    }
}

/// Connect to jff and start the thread. It does not need jff to offer hotkeys yet: that is looked
/// at at every bind, so turning `global-hotkeys` on later works without restarting the portal.
pub fn spawn() -> Result<Handle> {
    let conn = Connection::connect_to_env()
        .context("could not connect to the Wayland display (is WAYLAND_DISPLAY set?)")?;
    spawn_with(conn, |err| {
        // The compositor is gone, or the connection broke: nothing here can recover, and the
        // capture thread leaves the same way. The service manager restarts the portal.
        tracing::error!("the hotkey connection ended: {err:#}");
        std::process::exit(1);
    })
}

/// `on_lost` runs on the hotkey thread when the connection ends.
pub(crate) fn spawn_with(conn: Connection, on_lost: fn(&anyhow::Error)) -> Result<Handle> {
    let (commands_tx, commands_rx) = mpsc::channel();
    let (waker_read, waker_write) = crate::wayland::pipe()?;
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    std::thread::Builder::new()
        .name("hotkeys".into())
        .spawn(move || match registry_queue_init::<State>(&conn) {
            Ok((globals, queue)) => {
                let _ = ready_tx.send(Ok(()));
                let state = State {
                    globals,
                    hotkeys: HashMap::new(),
                    next_id: 1,
                };
                if let Err(err) = run(conn, queue, state, commands_rx, waker_read) {
                    on_lost(&err);
                }
            }
            Err(err) => {
                let _ = ready_tx.send(Err(format!("{err:#}")));
            }
        })
        .context("could not start the hotkey thread")?;
    ready_rx
        .recv()
        .context("the hotkey thread died while starting")?
        .map_err(|e| anyhow!("could not read the list of Wayland globals: {e}"))?;
    Ok(Handle {
        commands: commands_tx,
        waker: Arc::new(waker_write),
    })
}

// ---------------------------------------------------------------------------------------------
// State

struct Hotkey {
    proxy: XxHotkeyV1,
    events: Events,
    /// Set until jff answers the commit.
    pending: Option<BindReply>,
}

struct State {
    globals: GlobalList,
    hotkeys: HashMap<u64, Hotkey>,
    next_id: u64,
}

impl State {
    /// The manager global as jff offers it now.
    fn manager_global(&self) -> Option<(u32, u32)> {
        let wanted = XxHotkeyManagerV1::interface().name;
        self.globals.contents().with_list(|list| {
            list.iter()
                .find(|g| g.interface == wanted)
                .map(|g| (g.name, g.version))
        })
    }

    fn bind(
        &mut self,
        qh: &QueueHandle<State>,
        app_id: String,
        spec: Spec,
        description: String,
        events: Events,
        reply: BindReply,
    ) {
        let Some((name, version)) = self.manager_global() else {
            let _ = reply.send(Err(BindError::NoManager));
            return;
        };
        let manager: XxHotkeyManagerV1 = self.globals.registry().bind(name, version.min(1), qh, ());
        if !app_id.is_empty() {
            manager.set_app_id(app_id);
        }
        let id = self.next_id;
        self.next_id += 1;
        let proxy = manager.create_hotkey(qh, id);
        // The hotkey stays valid, and nothing else is made through this manager.
        manager.destroy();

        proxy.set_description(description);
        proxy.set_key_trigger(
            spec.keysym,
            bindings::client::xx_hotkey_manager_v1::Modifiers::from_bits_truncate(spec.mods),
        );
        proxy.commit();
        self.hotkeys.insert(
            id,
            Hotkey {
                proxy,
                events,
                pending: Some(reply),
            },
        );
    }

    fn release(&mut self, id: u64) {
        if let Some(hotkey) = self.hotkeys.remove(&id) {
            hotkey.proxy.destroy();
            if let Some(reply) = hotkey.pending {
                let _ = reply.send(Err(BindError::Gone("released before jff answered".into())));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The loop

fn run(
    conn: Connection,
    mut queue: wayland_client::EventQueue<State>,
    mut state: State,
    commands: mpsc::Receiver<Command>,
    waker: OwnedFd,
) -> Result<()> {
    let qh = queue.handle();
    loop {
        queue
            .dispatch_pending(&mut state)
            .context("dispatching Wayland events")?;

        while let Ok(command) = commands.try_recv() {
            match command {
                Command::Available(reply) => {
                    let _ = reply.send(state.manager_global().is_some());
                }
                Command::Bind {
                    app_id,
                    spec,
                    description,
                    events,
                    reply,
                } => state.bind(&qh, app_id, spec, description, events, reply),
                Command::Release(id) => state.release(id),
            }
        }

        match conn.flush() {
            Ok(()) => {}
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e).context("flushing Wayland requests"),
        }

        // Events may have arrived while the commands were handled: dispatch them first.
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut fds = [
            libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: waker.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` is a valid array of two pollfd.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("poll");
        }
        if fds[0].revents != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e).context("reading Wayland events"),
            }
        } else {
            drop(guard);
        }
        if fds[1].revents != 0 {
            let mut sink = [0u8; 64];
            // SAFETY: reads into a local buffer of the given size, from a pipe we own.
            while unsafe { libc::read(waker.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len()) } > 0
            {
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Event handlers

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // `GlobalListContents` keeps the list current, `manager_global` reads it.
    }
}

delegate_noop!(State: XxHotkeyManagerV1);

impl Dispatch<XxHotkeyV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &XxHotkeyV1,
        event: xx_hotkey_v1::Event,
        id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(hotkey) = state.hotkeys.get_mut(id) else {
            return;
        };
        match event {
            xx_hotkey_v1::Event::Bound => {
                if let Some(reply) = hotkey.pending.take() {
                    let _ = reply.send(Ok(*id));
                }
            }
            xx_hotkey_v1::Event::Denied { reason, message } => {
                let reason = match reason {
                    WEnum::Value(DenyReason::AlreadyBound) => Denial::AlreadyBound,
                    WEnum::Value(DenyReason::NotPermitted) => Denial::NotPermitted,
                    _ => Denial::Other,
                };
                if let Some(reply) = hotkey.pending.take() {
                    let _ = reply.send(Err(BindError::Denied { reason, message }));
                }
                // Never bound: nothing to keep.
                if let Some(hotkey) = state.hotkeys.remove(id) {
                    hotkey.proxy.destroy();
                }
            }
            xx_hotkey_v1::Event::Revoked { message } => {
                let _ = hotkey.events.try_send((*id, Event::Revoked { message }));
                // The protocol asks the client to destroy a revoked hotkey.
                if let Some(hotkey) = state.hotkeys.remove(id) {
                    hotkey.proxy.destroy();
                }
            }
            xx_hotkey_v1::Event::Triggered { time, .. } => {
                let _ = hotkey.events.try_send((*id, Event::Triggered { time }));
            }
            xx_hotkey_v1::Event::Released { time, .. } => {
                let _ = hotkey.events.try_send((*id, Event::Released { time }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::FakeJff;
    use crate::trigger::{self, ALT, CTRL, SHIFT};

    const KEY_M: u32 = 0x6d;

    fn spec(keysym: u32, mods: u32) -> Spec {
        Spec { keysym, mods }
    }

    /// The next event, or a failure after two seconds.
    fn next(rx: &async_channel::Receiver<(u64, Event)>) -> (u64, Event) {
        for _ in 0..500 {
            if let Ok(got) = rx.try_recv() {
                return got;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        panic!("no event");
    }

    fn setup(offer: bool) -> (FakeJff, Handle) {
        let (fake, conn) = FakeJff::start(offer);
        (fake, spawn_with(conn, |_| {}).unwrap())
    }

    #[test]
    fn a_bound_hotkey_reports_its_presses() {
        let (fake, hk) = setup(true);
        let (tx, rx) = async_channel::unbounded();
        let id = hk
            .bind("org.test.App", spec(KEY_M, CTRL | ALT), "Toggle mute", tx)
            .unwrap();

        let live = fake.wait_for(1);
        assert_eq!(live[0].app_id.as_deref(), Some("org.test.App"));
        assert_eq!(live[0].description, "Toggle mute");
        assert_eq!((live[0].keysym, live[0].mods), (KEY_M, CTRL | ALT));

        fake.triggered(0);
        assert_eq!(next(&rx), (id, Event::Triggered { time: 1000 }));
        fake.released(0);
        assert_eq!(next(&rx), (id, Event::Released { time: 1050 }));
    }

    #[test]
    fn an_app_without_an_id_sends_none() {
        let (fake, hk) = setup(true);
        let (tx, _rx) = async_channel::unbounded();
        hk.bind("", spec(KEY_M, CTRL), "x", tx).unwrap();
        assert_eq!(fake.wait_for(1)[0].app_id, None);
    }

    #[test]
    fn two_hotkeys_of_two_apps_keep_their_own_ids() {
        let (fake, hk) = setup(true);
        let (tx, _rx) = async_channel::unbounded();
        hk.bind("org.one", spec(KEY_M, CTRL), "a", tx.clone())
            .unwrap();
        hk.bind("org.two", spec(KEY_M, ALT), "b", tx).unwrap();
        let ids: Vec<_> = fake.wait_for(2).into_iter().map(|s| s.app_id).collect();
        assert_eq!(ids, [Some("org.one".into()), Some("org.two".into())]);
    }

    #[test]
    fn a_denied_trigger_says_why() {
        let (fake, hk) = setup(true);
        let (tx, _rx) = async_channel::unbounded();
        let err = hk
            .bind("org.test.App", spec(0x61, 0), "plain a", tx)
            .unwrap_err();
        assert_eq!(
            err,
            BindError::Denied {
                reason: Denial::NotPermitted,
                message: "nope".into()
            }
        );
        // Nothing stays behind.
        assert!(fake.live().is_empty());
    }

    #[test]
    fn a_taken_trigger_is_already_bound() {
        let (_fake, hk) = setup(true);
        let (tx, _rx) = async_channel::unbounded();
        hk.bind("org.one", spec(KEY_M, CTRL), "first", tx.clone())
            .unwrap();
        let err = hk
            .bind("org.two", spec(KEY_M, CTRL), "second", tx)
            .unwrap_err();
        assert!(matches!(
            err,
            BindError::Denied {
                reason: Denial::AlreadyBound,
                ..
            }
        ));
    }

    #[test]
    fn release_lets_go_and_frees_the_trigger() {
        let (fake, hk) = setup(true);
        let (tx, _rx) = async_channel::unbounded();
        let id = hk
            .bind("org.one", spec(KEY_M, CTRL), "x", tx.clone())
            .unwrap();
        fake.wait_for(1);
        hk.release(id);
        fake.wait_for(0);
        // Free again.
        hk.bind("org.two", spec(KEY_M, CTRL), "y", tx).unwrap();
    }

    #[test]
    fn a_revoked_hotkey_is_reported_and_dropped() {
        let (fake, hk) = setup(true);
        let (tx, rx) = async_channel::unbounded();
        let id = hk.bind("org.one", spec(KEY_M, CTRL), "x", tx).unwrap();
        fake.wait_for(1);
        fake.revoke(0, "global hotkeys were turned off");
        assert_eq!(
            next(&rx),
            (
                id,
                Event::Revoked {
                    message: "global hotkeys were turned off".into()
                }
            )
        );
        // The portal destroyed the object, as the protocol asks.
        fake.wait_for(0);
    }

    #[test]
    fn without_the_global_nothing_binds() {
        let (_fake, hk) = setup(false);
        assert!(!hk.available());
        let (tx, _rx) = async_channel::unbounded();
        assert_eq!(
            hk.bind("org.one", spec(KEY_M, CTRL), "x", tx).unwrap_err(),
            BindError::NoManager
        );
    }

    #[test]
    fn available_when_offered() {
        let (_fake, hk) = setup(true);
        assert!(hk.available());
    }

    #[test]
    fn a_parsed_trigger_reaches_the_compositor_unshifted() {
        let (fake, hk) = setup(true);
        let (tx, _rx) = async_channel::unbounded();
        hk.bind("org.one", trigger::parse("CTRL+M").unwrap(), "x", tx)
            .unwrap();
        let live = fake.wait_for(1);
        assert_eq!((live[0].keysym, live[0].mods), (KEY_M, CTRL | SHIFT));
    }
}
