//! A stand-in for jff in tests: a tiny Wayland server that serves `xx_hotkey_manager_v1`, so the
//! bridge and the portal can be exercised without a compositor.
//!
//! It mimics two of jff's rules, enough to drive the denied paths: a plain `a` (no modifiers) is
//! `not_permitted`, and a trigger that a live hotkey already holds is `already_bound`.

pub mod server {
    #![allow(non_camel_case_types, dead_code, unused_imports, clippy::all)]
    use wayland_server;
    use wayland_server::protocol::*;

    pub mod __interfaces {
        use wayland_server::backend as wayland_backend;
        pub use wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/xx-hotkey-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("protocols/xx-hotkey-v1.xml");
}

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use wayland_client::Connection;
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};

use server::xx_hotkey_manager_v1::{self, XxHotkeyManagerV1};
use server::xx_hotkey_v1::{self, DenyReason, XxHotkeyV1};

/// A hotkey the fake holds, as a test sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub app_id: Option<String>,
    pub description: String,
    pub keysym: u32,
    pub mods: u32,
}

enum Cmd {
    Triggered(usize),
    Released(usize),
    Revoke(usize, String),
}

/// The test's side of the fake compositor.
pub struct FakeJff {
    cmds: mpsc::Sender<Cmd>,
    live: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
}

impl FakeJff {
    /// Start the server. With `offer` false it has no `xx_hotkey_manager_v1` (jff without
    /// `global-hotkeys`). The connection is the portal's end of a socket pair.
    pub fn start(offer: bool) -> (FakeJff, Connection) {
        let (client_end, server_end) = UnixStream::pair().unwrap();
        let live = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (cmds, cmd_rx) = mpsc::channel();

        let (thread_live, thread_stop) = (live.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut display: Display<Fake> = Display::new().unwrap();
            let mut dh = display.handle();
            if offer {
                dh.create_global::<Fake, XxHotkeyManagerV1, ()>(1, ());
            }
            dh.insert_client(server_end, Arc::new(Nobody)).unwrap();
            let mut fake = Fake {
                live: thread_live,
                resources: Vec::new(),
            };
            while !thread_stop.load(Ordering::SeqCst) {
                display.dispatch_clients(&mut fake).unwrap();
                while let Ok(cmd) = cmd_rx.try_recv() {
                    fake.command(cmd);
                }
                display.flush_clients().unwrap();
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let conn = Connection::from_socket(client_end).unwrap();
        (FakeJff { cmds, live, stop }, conn)
    }

    /// The hotkeys that are bound now, in the order they were committed.
    pub fn live(&self) -> Vec<Seen> {
        self.live.lock().unwrap().clone()
    }

    /// Wait until `n` hotkeys are bound.
    pub fn wait_for(&self, n: usize) -> Vec<Seen> {
        for _ in 0..500 {
            let live = self.live();
            if live.len() == n {
                return live;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        panic!("expected {n} hotkeys, have {:?}", self.live());
    }

    pub fn triggered(&self, nth: usize) {
        let _ = self.cmds.send(Cmd::Triggered(nth));
    }

    pub fn released(&self, nth: usize) {
        let _ = self.cmds.send(Cmd::Released(nth));
    }

    pub fn revoke(&self, nth: usize, message: &str) {
        let _ = self.cmds.send(Cmd::Revoke(nth, message.into()));
    }
}

impl Drop for FakeJff {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct Nobody;

impl ClientData for Nobody {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

struct Fake {
    live: Arc<Mutex<Vec<Seen>>>,
    /// The resources of `live`, same order.
    resources: Vec<XxHotkeyV1>,
}

impl Fake {
    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Triggered(n) => {
                if let Some(r) = self.resources.get(n) {
                    r.triggered(1, 1000);
                }
            }
            Cmd::Released(n) => {
                if let Some(r) = self.resources.get(n) {
                    r.released(2, 1050);
                }
            }
            Cmd::Revoke(n, message) => {
                if let Some(r) = self.resources.get(n) {
                    r.revoked(message);
                }
            }
        }
    }
}

#[derive(Default)]
struct ManagerData {
    app_id: Mutex<Option<String>>,
}

struct HotkeyData {
    app_id: Option<String>,
    staged: Mutex<(Option<(u32, u32)>, String)>,
}

impl GlobalDispatch<XxHotkeyManagerV1, ()> for Fake {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<XxHotkeyManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData::default());
    }
}

impl Dispatch<XxHotkeyManagerV1, ManagerData> for Fake {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &XxHotkeyManagerV1,
        request: xx_hotkey_manager_v1::Request,
        data: &ManagerData,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xx_hotkey_manager_v1::Request::SetAppId { app_id } => {
                *data.app_id.lock().unwrap() = Some(app_id);
            }
            xx_hotkey_manager_v1::Request::CreateHotkey { id } => {
                data_init.init(
                    id,
                    HotkeyData {
                        app_id: data.app_id.lock().unwrap().clone(),
                        staged: Mutex::new((None, String::new())),
                    },
                );
            }
            _ => {}
        }
    }
}

impl Dispatch<XxHotkeyV1, HotkeyData> for Fake {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &XxHotkeyV1,
        request: xx_hotkey_v1::Request,
        data: &HotkeyData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            xx_hotkey_v1::Request::SetDescription { description } => {
                data.staged.lock().unwrap().1 = description;
            }
            xx_hotkey_v1::Request::SetKeyTrigger { keysym, modifiers } => {
                let mods = match modifiers {
                    WEnum::Value(m) => m.bits(),
                    WEnum::Unknown(v) => v,
                };
                data.staged.lock().unwrap().0 = Some((keysym, mods));
            }
            xx_hotkey_v1::Request::Commit => {
                let (trigger, description) = data.staged.lock().unwrap().clone();
                let Some((keysym, mods)) = trigger else {
                    resource.post_error(xx_hotkey_v1::Error::NoTrigger, "no trigger");
                    return;
                };
                let mut live = state.live.lock().unwrap();
                if keysym == 0x61 && mods == 0 {
                    resource.denied(DenyReason::NotPermitted, "nope".into());
                } else if live.iter().any(|s| s.keysym == keysym && s.mods == mods) {
                    resource.denied(DenyReason::AlreadyBound, "taken".into());
                } else {
                    live.push(Seen {
                        app_id: data.app_id.clone(),
                        description,
                        keysym,
                        mods,
                    });
                    state.resources.push(resource.clone());
                    resource.bound();
                }
            }
            xx_hotkey_v1::Request::Destroy => {
                if let Some(at) = state.resources.iter().position(|r| r == resource) {
                    state.resources.remove(at);
                    state.live.lock().unwrap().remove(at);
                }
            }
            _ => {}
        }
    }
}
