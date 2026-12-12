//! End to end: a private D-Bus daemon, the GlobalShortcuts object on it, a fake jff behind it
//! (`testkit`) and a client that calls it the way xdg-desktop-portal does.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use futures_lite::StreamExt;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, MessageStream};

use crate::hotkey;
use crate::shortcuts::Shortcuts;
use crate::store::Store;
use crate::testkit::FakeJff;

const IFACE: &str = "org.freedesktop.impl.portal.GlobalShortcuts";
const NAME: &str = "org.freedesktop.impl.portal.desktop.jfftest";
const PATH: &str = "/org/freedesktop/portal/desktop";

/// A `dbus-daemon` of our own, killed on drop.
struct Bus {
    child: Child,
    address: String,
}

impl Bus {
    fn start() -> Bus {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is needed for these tests");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        Bus {
            child,
            address: line.trim().to_string(),
        }
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Listing = Vec<(String, HashMap<String, OwnedValue>)>;

struct Rig {
    _bus: Bus,
    /// Keeps the portal's connection (and so the object) alive.
    _portal: Connection,
    client: Connection,
    fake: FakeJff,
    store_path: std::path::PathBuf,
    signals: async_channel::Receiver<zbus::Message>,
}

fn temp_store(tag: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    std::env::temp_dir()
        .join(format!("jff-portal-e2e-{}-{tag}-{n}", std::process::id()))
        .join("portal-shortcuts")
}

impl Rig {
    /// `chooser` is the consent picker: `head -1` allows, `tail -1` denies, `false` cancels.
    fn new(tag: &str, offer: bool, chooser: &[&str]) -> Rig {
        let bus = Bus::start();
        let (fake, conn) = FakeJff::start(offer);
        let hotkeys = hotkey::spawn_with(conn, |_| {}).unwrap();
        let store_path = temp_store(tag);
        let chooser: Vec<String> = chooser.iter().map(|s| s.to_string()).collect();
        let shortcuts = Shortcuts::new(hotkeys, chooser, Some(store_path.clone()));

        let address = bus.address.clone();
        let (portal, client, signals) = zbus::block_on(async {
            let portal = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .name(NAME)
                .unwrap()
                .serve_at(PATH, shortcuts)
                .unwrap()
                .build()
                .await
                .unwrap();
            let client = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            let rule = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface(IFACE)
                .unwrap()
                .build();
            let mut stream = MessageStream::for_match_rule(rule, &client, Some(64))
                .await
                .unwrap();
            let (tx, rx) = async_channel::unbounded();
            std::thread::spawn(move || {
                zbus::block_on(async move {
                    while let Some(Ok(message)) = stream.next().await {
                        if tx.send(message).await.is_err() {
                            break;
                        }
                    }
                })
            });
            (portal, client, rx)
        });
        Rig {
            _bus: bus,
            _portal: portal,
            client,
            fake,
            store_path,
            signals,
        }
    }

    fn call<B>(&self, method: &str, body: &B) -> zbus::Message
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        zbus::block_on(
            self.client
                .call_method(Some(NAME), PATH, Some(IFACE), method, body),
        )
        .unwrap_or_else(|e| panic!("{method} failed: {e}"))
    }

    fn create_session(&self, session: &str, app: &str) -> u32 {
        let reply = self.call(
            "CreateSession",
            &(
                ObjectPath::try_from("/req/1").unwrap(),
                ObjectPath::try_from(session).unwrap(),
                app,
                HashMap::<&str, Value>::new(),
            ),
        );
        reply
            .body()
            .deserialize::<(u32, HashMap<String, OwnedValue>)>()
            .unwrap()
            .0
    }

    /// `(response, shortcuts)`. A shortcut is `(id, description, preferred trigger)`.
    fn bind(&self, session: &str, shortcuts: &[(&str, &str, Option<&str>)]) -> (u32, Listing) {
        let list: Vec<(String, HashMap<String, Value>)> = shortcuts
            .iter()
            .map(|(id, description, preferred)| {
                let mut props = HashMap::new();
                props.insert(
                    "description".to_string(),
                    Value::from(description.to_string()),
                );
                if let Some(preferred) = preferred {
                    props.insert(
                        "preferred_trigger".to_string(),
                        Value::from(preferred.to_string()),
                    );
                }
                (id.to_string(), props)
            })
            .collect();
        let reply = self.call(
            "BindShortcuts",
            &(
                ObjectPath::try_from("/req/2").unwrap(),
                ObjectPath::try_from(session).unwrap(),
                list,
                "",
                HashMap::<&str, Value>::new(),
            ),
        );
        let (code, results) = reply
            .body()
            .deserialize::<(u32, HashMap<String, OwnedValue>)>()
            .unwrap();
        let listing = results
            .get("shortcuts")
            .map(|v| Listing::try_from(v.try_clone().unwrap()).unwrap())
            .unwrap_or_default();
        (code, listing)
    }

    fn list(&self, session: &str) -> Listing {
        let reply = self.call(
            "ListShortcuts",
            &(
                ObjectPath::try_from("/req/3").unwrap(),
                ObjectPath::try_from(session).unwrap(),
            ),
        );
        let (code, results) = reply
            .body()
            .deserialize::<(u32, HashMap<String, OwnedValue>)>()
            .unwrap();
        assert_eq!(code, 0);
        Listing::try_from(results["shortcuts"].try_clone().unwrap()).unwrap()
    }

    fn close(&self, session: &str) {
        zbus::block_on(self.client.call_method(
            Some(NAME),
            session,
            Some("org.freedesktop.impl.portal.Session"),
            "Close",
            &(),
        ))
        .unwrap();
    }

    /// The next signal named `member`: its arguments' strings and timestamp.
    fn signal(&self, member: &str) -> zbus::Message {
        for _ in 0..500 {
            while let Ok(message) = self.signals.try_recv() {
                if message.header().member().map(|m| m.as_str()) == Some(member) {
                    return message;
                }
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        panic!("no {member} signal");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(dir) = self.store_path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn shown(listing: &Listing, id: &str) -> String {
    let (_, props) = listing.iter().find(|(i, _)| i == id).unwrap();
    props["trigger_description"]
        .downcast_ref::<String>()
        .unwrap()
}

const SESSION: &str = "/org/freedesktop/portal/desktop/session/test/one";
const SESSION_TWO: &str = "/org/freedesktop/portal/desktop/session/test/two";
const APP: &str = "org.obsproject.Studio";

#[test]
fn bind_press_and_release_reach_the_app() {
    let rig = Rig::new("flow", true, &["sh", "-c", "head -1"]);
    assert_eq!(rig.create_session(SESSION, APP), 0);

    let (code, listing) = rig.bind(
        SESSION,
        &[
            ("mute", "Toggle mute", Some("CTRL+ALT+m")),
            ("ptt", "Push to talk", Some("LOGO+F5")),
            // jff does not allow a bare letter.
            ("bare", "A plain letter", Some("a")),
            ("none", "No preferred trigger", None),
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(listing.len(), 4);
    assert_eq!(shown(&listing, "mute"), "Ctrl+Alt+m");
    assert_eq!(shown(&listing, "ptt"), "Super+F5");
    assert_eq!(
        shown(&listing, "bare"),
        "",
        "refused by jff, listed without a trigger"
    );
    assert_eq!(shown(&listing, "none"), "");

    // In jff: two hotkeys, carrying the app's own id and description.
    let live = rig.fake.wait_for(2);
    assert_eq!(live[0].app_id.as_deref(), Some(APP));
    assert_eq!(live[0].description, "Toggle mute");
    assert_eq!(live[1].description, "Push to talk");

    // Push to talk: press, then release.
    rig.fake.triggered(1);
    let pressed = rig.signal("Activated");
    let body = pressed.body();
    let (session, id, time, options): (ObjectPath, String, u64, HashMap<String, OwnedValue>) =
        body.deserialize().unwrap();
    assert_eq!(
        (session.as_str(), id.as_str(), time),
        (SESSION, "ptt", 1000)
    );
    assert!(options.is_empty());

    rig.fake.released(1);
    let released = rig.signal("Deactivated");
    let (_, id, time, _): (ObjectPath, String, u64, HashMap<String, OwnedValue>) =
        released.body().deserialize().unwrap();
    assert_eq!((id.as_str(), time), ("ptt", 1050));
}

#[test]
fn what_was_agreed_is_kept_and_not_asked_again() {
    // A picker that allows and counts how often it was run.
    let counter = temp_store("counter").with_file_name("prompts");
    std::fs::create_dir_all(counter.parent().unwrap()).unwrap();
    let counter_arg = counter.to_str().unwrap().to_string();
    let rig = Rig::new(
        "again",
        true,
        &["sh", "-c", "echo asked >> \"$0\"; head -1", &counter_arg],
    );
    let prompts = || {
        std::fs::read_to_string(&counter)
            .map(|t| t.lines().count())
            .unwrap_or(0)
    };

    assert_eq!(rig.create_session(SESSION, APP), 0);
    let ask = [("mute", "Toggle mute", Some("CTRL+ALT+m"))];
    assert_eq!(rig.bind(SESSION, &ask).0, 0);
    rig.fake.wait_for(1);
    assert_eq!(prompts(), 1, "asked the first time");

    // The agreement is on disk.
    let store = Store::load(&rig.store_path).unwrap();
    let saved = store.get(APP, "mute").unwrap();
    assert_eq!(saved.trigger, "CTRL+ALT+m");
    assert_eq!(saved.description, "Toggle mute");

    // Closing the session lets go of the hotkey in jff.
    rig.close(SESSION);
    rig.fake.wait_for(0);

    // A new session of the same app: ListShortcuts knows the old ones before any bind...
    assert_eq!(rig.create_session(SESSION_TWO, APP), 0);
    assert_eq!(shown(&rig.list(SESSION_TWO), "mute"), "Ctrl+Alt+m");

    // ...and binding again binds the same trigger without asking.
    let (code, listing) = rig.bind(SESSION_TWO, &ask);
    assert_eq!(code, 0);
    assert_eq!(shown(&listing, "mute"), "Ctrl+Alt+m");
    rig.fake.wait_for(1);
    assert_eq!(prompts(), 1, "not asked again");

    // Something the app did not ask for before is asked about, and only that one.
    let more = [
        ("mute", "Toggle mute", Some("CTRL+ALT+m")),
        ("ptt", "Push to talk", Some("LOGO+F5")),
    ];
    assert_eq!(rig.bind(SESSION_TWO, &more).0, 0);
    assert_eq!(prompts(), 2, "asked about the new shortcut");
    rig.fake.wait_for(2);

    let _ = std::fs::remove_dir_all(counter.parent().unwrap());
}

#[test]
fn a_denied_prompt_binds_nothing_and_remembers_nothing() {
    let rig = Rig::new("deny", true, &["sh", "-c", "tail -1"]);
    assert_eq!(rig.create_session(SESSION, APP), 0);
    let (code, listing) = rig.bind(SESSION, &[("mute", "Toggle mute", Some("CTRL+ALT+m"))]);
    assert_eq!(code, 1, "the user said no");
    assert!(listing.is_empty());
    assert!(rig.fake.live().is_empty());
    assert!(!rig.store_path.exists());
}

#[test]
fn a_picker_that_is_cancelled_counts_as_no() {
    let rig = Rig::new("cancel", true, &["false"]);
    assert_eq!(rig.create_session(SESSION, APP), 0);
    assert_eq!(rig.bind(SESSION, &[("a", "x", Some("CTRL+m"))]).0, 1);
}

#[test]
fn a_user_edit_of_the_state_file_changes_the_trigger() {
    let rig = Rig::new("edit", true, &["sh", "-c", "head -1"]);
    assert_eq!(rig.create_session(SESSION, APP), 0);
    let ask = [("mute", "Toggle mute", Some("CTRL+ALT+m"))];
    assert_eq!(rig.bind(SESSION, &ask).0, 0);
    rig.fake.wait_for(1);

    // The user rebinds it by editing the file.
    let edited = std::fs::read_to_string(&rig.store_path)
        .unwrap()
        .replace("CTRL+ALT+m", "LOGO+SHIFT+F9");
    std::fs::write(&rig.store_path, edited).unwrap();

    // The next BindShortcuts of the same session picks it up and replaces the hotkey.
    let (code, listing) = rig.bind(SESSION, &ask);
    assert_eq!(code, 0);
    assert_eq!(shown(&listing, "mute"), "Shift+Super+F9");
    let live = rig.fake.wait_for(1);
    assert_eq!((live[0].keysym, live[0].mods), (0xffc6, 1 | 8));
}

#[test]
fn a_hotkey_jff_revokes_is_reported_as_changed() {
    let rig = Rig::new("revoke", true, &["sh", "-c", "head -1"]);
    assert_eq!(rig.create_session(SESSION, APP), 0);
    assert_eq!(
        rig.bind(SESSION, &[("mute", "Toggle mute", Some("CTRL+ALT+m"))])
            .0,
        0
    );
    rig.fake.wait_for(1);

    rig.fake.revoke(0, "global hotkeys were turned off");
    let changed = rig.signal("ShortcutsChanged");
    let body = changed.body();
    let (session, shortcuts): (ObjectPath, Listing) = body.deserialize().unwrap();
    assert_eq!(session.as_str(), SESSION);
    assert_eq!(shortcuts.len(), 1);
    assert_eq!(shown(&shortcuts, "mute"), "");
    // And a later list agrees.
    assert_eq!(shown(&rig.list(SESSION), "mute"), "");
}

#[test]
fn without_global_hotkeys_in_jff_the_session_is_refused() {
    let rig = Rig::new("off", false, &["sh", "-c", "head -1"]);
    assert_eq!(rig.create_session(SESSION, APP), 2);
}

#[test]
fn a_bind_without_a_session_fails() {
    let rig = Rig::new("nosession", true, &["sh", "-c", "head -1"]);
    assert_eq!(rig.bind(SESSION, &[("a", "x", Some("CTRL+m"))]).0, 2);
}

#[test]
fn nonsense_requests_are_refused() {
    let rig = Rig::new("nonsense", true, &["sh", "-c", "head -1"]);
    assert_eq!(rig.create_session(SESSION, APP), 0);
    // The same id twice.
    assert_eq!(
        rig.bind(SESSION, &[("a", "x", None), ("a", "y", None)]).0,
        2
    );
    // An empty id.
    assert_eq!(rig.bind(SESSION, &[("", "x", None)]).0, 2);
    // Too many.
    let ids: Vec<String> = (0..65).map(|n| format!("s{n}")).collect();
    let many: Vec<(&str, &str, Option<&str>)> =
        ids.iter().map(|id| (id.as_str(), "d", None)).collect();
    assert_eq!(rig.bind(SESSION, &many).0, 2);
}
