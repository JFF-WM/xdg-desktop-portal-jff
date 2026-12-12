//! `org.freedesktop.impl.portal.GlobalShortcuts`: apps (OBS, Discord, push-to-talk tools, sandboxed
//! ones too) register named shortcuts, and when one is pressed they are told, whichever window has
//! the focus. Each shortcut becomes an `xx-hotkey-v1` hotkey in jff (see `hotkey.rs`).
//!
//! A call goes: `CreateSession`, `BindShortcuts` (what the app wants, by id: a description and
//! optionally a preferred trigger), then the app listens for `Activated` and `Deactivated`.
//! `Activated` is the press and `Deactivated` the release, which is what push-to-talk needs. A
//! trigger that is a lone modifier is a tap in jff: both signals come together on release.
//!
//! Who decides what:
//! - The app only proposes. The first time it asks for a shortcut, the user is asked (the same
//!   dmenu-style picker as the screen sharing one) and the answer is kept in the state file, see
//!   `store.rs`. That file is also where a trigger is changed: jff has no settings window.
//! - jff has the last word on the trigger itself (`global-hotkeys` must be on, a bare letter is
//!   `not_permitted`, a trigger jff or another app already uses is `already_bound`). A shortcut
//!   jff refuses stays in the list with an empty `trigger_description`.
//!
//! Interface version 1: `ConfigureShortcuts` (version 2) would need a window to show.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, Connection, ObjectServer};

use crate::dbus::{
    blocking, lock, run_picker, value, Cancel, RequestObject, Results, RESPONSE_CANCELLED,
    RESPONSE_OK, RESPONSE_OTHER,
};
use crate::hotkey::{self, Event, Events};
use crate::store::{self, Saved, Store};
use crate::trigger::{self, Spec};

/// More than this in one session is refused: every shortcut is a hotkey in the compositor.
const MAX_SHORTCUTS: usize = 64;
/// What of an app's text goes on a picker line.
const MAX_TEXT: usize = 60;
const MAX_LINE: usize = 400;

type ShortcutList = Vec<(String, HashMap<String, OwnedValue>)>;

// ---------------------------------------------------------------------------------------------
// Sessions

/// One shortcut of a session.
struct Entry {
    description: String,
    /// The trigger as it is bound now, `None` when it has none or jff refused it.
    bound: Option<(Spec, u64)>,
}

#[derive(Default)]
struct SessionState {
    /// `BindShortcuts` was called: `ListShortcuts` then answers from `shortcuts`.
    bound_called: bool,
    shortcuts: BTreeMap<String, Entry>,
}

impl SessionState {
    fn listing(&self) -> ShortcutList {
        self.shortcuts
            .iter()
            .map(|(id, entry)| {
                let shown = entry
                    .bound
                    .as_ref()
                    .map(|(spec, _)| trigger::describe(spec));
                (id.clone(), properties(&entry.description, shown.as_deref()))
            })
            .collect()
    }

    fn id_of_hotkey(&self, hotkey: u64) -> Option<&str> {
        self.shortcuts
            .iter()
            .find(|(_, entry)| entry.bound.as_ref().is_some_and(|(_, id)| *id == hotkey))
            .map(|(id, _)| id.as_str())
    }
}

/// What the event thread needs of a session. It must not hold the sender of the events (that is
/// `Session::events`), or the thread would keep the channel it waits on open for ever.
struct Shared {
    path: String,
    state: Mutex<SessionState>,
}

struct Session {
    app_id: String,
    shared: Arc<Shared>,
    events: Events,
}

type SessionMap = Arc<Mutex<HashMap<String, Arc<Session>>>>;

fn properties(description: &str, trigger_description: Option<&str>) -> HashMap<String, OwnedValue> {
    let mut props = HashMap::new();
    props.insert("description".to_string(), value(description.to_string()));
    props.insert(
        "trigger_description".to_string(),
        value(trigger_description.unwrap_or("").to_string()),
    );
    props
}

// ---------------------------------------------------------------------------------------------
// The session object

/// The `Session` object an app can close. Closing lets go of every hotkey of the session.
struct SessionObject {
    sessions: SessionMap,
    hotkeys: hotkey::Handle,
    path: String,
}

#[interface(name = "org.freedesktop.impl.portal.Session")]
impl SessionObject {
    async fn close(&self, #[zbus(object_server)] server: &ObjectServer) {
        end_session(&self.sessions, &self.hotkeys, &self.path);
        let _ = server.remove::<SessionObject, _>(self.path.as_str()).await;
        tracing::info!("shortcuts session {} closed", self.path);
    }

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

/// Forget the session and let go of its hotkeys.
fn end_session(sessions: &SessionMap, hotkeys: &hotkey::Handle, path: &str) {
    let Some(session) = lock(sessions).remove(path) else {
        return;
    };
    let state = lock(&session.shared.state);
    for entry in state.shortcuts.values() {
        if let Some((_, hotkey)) = entry.bound {
            hotkeys.release(hotkey);
        }
    }
    // The session's sender goes with `session`, the hotkeys' ones with the releases above, and
    // the event thread ends when the last is gone.
}

// ---------------------------------------------------------------------------------------------
// The interface

pub struct Shortcuts {
    hotkeys: hotkey::Handle,
    /// The picker program, as for screen sharing.
    chooser: Vec<String>,
    /// Where the answers are kept, `None` when there is no home to put it in.
    store_path: Option<PathBuf>,
    /// One writer at a time, so two `BindShortcuts` do not overwrite each other.
    store_lock: Arc<Mutex<()>>,
    sessions: SessionMap,
}

impl Shortcuts {
    pub fn new(hotkeys: hotkey::Handle, chooser: Vec<String>, store_path: Option<PathBuf>) -> Self {
        if store_path.is_none() {
            tracing::warn!("no state directory: allowed shortcuts will be asked about every time");
        }
        Self {
            hotkeys,
            chooser,
            store_path,
            store_lock: Arc::default(),
            sessions: Arc::default(),
        }
    }

    fn load_store(&self) -> Store {
        let Some(path) = &self.store_path else {
            return Store::default();
        };
        match Store::load(path) {
            Ok(store) => store,
            Err(err) => {
                tracing::warn!("could not read {}: {err}", path.display());
                Store::default()
            }
        }
    }

    fn save_store(&self, store: &Store) {
        let Some(path) = &self.store_path else { return };
        if let Err(err) = store.save(path) {
            tracing::warn!("could not write {}: {err}", path.display());
        }
    }
}

/// What the app asked for, one shortcut.
struct Asked {
    id: String,
    description: String,
    preferred: Option<String>,
}

fn string_of(options: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| v.downcast_ref::<String>().ok())
}

fn parse_asked(shortcuts: ShortcutList) -> Result<Vec<Asked>, String> {
    if shortcuts.len() > MAX_SHORTCUTS {
        return Err(format!(
            "{} shortcuts asked, the limit is {MAX_SHORTCUTS}",
            shortcuts.len()
        ));
    }
    let mut seen = HashSet::new();
    let mut asked = Vec::new();
    for (id, props) in shortcuts {
        if id.is_empty() {
            return Err("a shortcut has an empty id".into());
        }
        if !seen.insert(id.clone()) {
            return Err(format!("shortcut id {id:?} is given twice"));
        }
        asked.push(Asked {
            description: string_of(&props, "description").unwrap_or_default(),
            preferred: string_of(&props, "preferred_trigger").filter(|t| !t.trim().is_empty()),
            id,
        });
    }
    Ok(asked)
}

/// App-supplied text as one safe line of the picker: no control characters (a newline could fake
/// a second line), and cut short.
fn clean(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// The two lines of the consent picker for `new` shortcuts of `app_id`: the first allows, the
/// second does not. Each shortcut shows the trigger it would get and what the app says it does.
fn consent_lines(app_id: &str, new: &[(&Asked, Option<Spec>)]) -> (String, String) {
    let who = if app_id.is_empty() {
        "an application".to_string()
    } else {
        clean(app_id, MAX_TEXT)
    };
    let items: Vec<String> = new
        .iter()
        .map(|(asked, spec)| {
            let key = spec
                .as_ref()
                .map(trigger::describe)
                .unwrap_or_else(|| "(no trigger)".to_string());
            format!("{key} \"{}\"", clean(&asked.description, MAX_TEXT))
        })
        .collect();
    let mut allow = format!("[0] allow {who}: {}", items.join("; "));
    if allow.chars().count() > MAX_LINE {
        allow = allow.chars().take(MAX_LINE - 1).collect::<String>() + "…";
    }
    (allow, "[1] deny".to_string())
}

/// Whether the picker's answer is the allow line.
fn allowed(output: &str, allow_line: &str) -> bool {
    output.trim() == allow_line
}

/// The trigger of `text` in the state file, or why it is not one. Empty is "no trigger".
fn spec_of(text: &str) -> Result<Option<Spec>, trigger::TriggerError> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    trigger::parse(text).map(Some)
}

#[interface(name = "org.freedesktop.impl.portal.GlobalShortcuts")]
impl Shortcuts {
    async fn create_session(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(connection)] connection: &Connection,
    ) -> (u32, Results) {
        let path = session_handle.to_string();
        tracing::info!("GlobalShortcuts CreateSession from {app_id:?}: {path}");

        let hk = self.hotkeys.clone();
        if !blocking(move || hk.available()).await {
            tracing::warn!(
                "CreateSession {path}: jff offers no xx-hotkey-v1, turn on `global-hotkeys` in its config"
            );
            return (RESPONSE_OTHER, Results::new());
        }

        let (events, rx) = async_channel::unbounded::<(u64, Event)>();
        let session = Arc::new(Session {
            app_id: app_id.to_string(),
            shared: Arc::new(Shared {
                path: path.clone(),
                state: Mutex::default(),
            }),
            events,
        });
        let object = SessionObject {
            sessions: self.sessions.clone(),
            hotkeys: self.hotkeys.clone(),
            path: path.clone(),
        };
        if let Err(err) = server.at(session_handle.clone(), object).await {
            tracing::error!("could not export the shortcuts session object: {err}");
            return (RESPONSE_OTHER, Results::new());
        }
        lock(&self.sessions).insert(path.clone(), session.clone());

        // The thread ends when the channel closes, that is when the session and all its hotkeys
        // are gone.
        let shared = session.shared.clone();
        let connection = connection.clone();
        let spawned = std::thread::Builder::new()
            .name("shortcut-events".into())
            .spawn(move || {
                while let Ok((hotkey, event)) = rx.recv_blocking() {
                    zbus::block_on(forward(&connection, &shared, hotkey, event));
                }
            });
        if let Err(err) = spawned {
            tracing::error!("could not start the event thread: {err}");
            end_session(&self.sessions, &self.hotkeys, &path);
            let _ = server.remove::<SessionObject, _>(session_handle).await;
            return (RESPONSE_OTHER, Results::new());
        }
        (RESPONSE_OK, Results::new())
    }

    async fn bind_shortcuts(
        &self,
        handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        shortcuts: ShortcutList,
        _parent_window: &str,
        _options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, Results) {
        let path = session_handle.to_string();
        let Some(session) = lock(&self.sessions).get(&path).cloned() else {
            tracing::warn!("BindShortcuts: no session at {path}");
            return (RESPONSE_OTHER, Results::new());
        };
        let asked = match parse_asked(shortcuts) {
            Ok(asked) => asked,
            Err(why) => {
                tracing::warn!("BindShortcuts {path}: {why}");
                return (RESPONSE_OTHER, Results::new());
            }
        };
        let app = session.app_id.clone();

        // The frontend may cancel while the user is being asked.
        let cancel = Arc::new(Cancel::default());
        let request_path = OwnedObjectPath::from(handle);
        let _ = server
            .at(
                request_path.clone(),
                RequestObject {
                    cancel: cancel.clone(),
                },
            )
            .await;
        let outcome = self.bind(&session, &app, asked, &cancel).await;
        let _ = server.remove::<RequestObject, _>(request_path).await;

        match outcome {
            Ok(listing) => {
                let mut results = Results::new();
                results.insert("shortcuts".into(), value(Value::new(listing)));
                (RESPONSE_OK, results)
            }
            Err(code) => (code, Results::new()),
        }
    }

    async fn list_shortcuts(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
    ) -> (u32, Results) {
        let path = session_handle.to_string();
        let Some(session) = lock(&self.sessions).get(&path).cloned() else {
            return (RESPONSE_OTHER, Results::new());
        };
        let listing = {
            let state = lock(&session.shared.state);
            state.bound_called.then(|| state.listing())
        };
        // Before the first `BindShortcuts`: what the app was given in earlier sessions.
        let listing = listing.unwrap_or_else(|| {
            let store = self.load_store();
            store
                .for_app(&session.app_id)
                .map(|(id, saved)| {
                    let shown = spec_of(&saved.trigger)
                        .ok()
                        .flatten()
                        .map(|spec| trigger::describe(&spec));
                    (
                        id.to_string(),
                        properties(&saved.description, shown.as_deref()),
                    )
                })
                .collect()
        });
        let mut results = Results::new();
        results.insert("shortcuts".into(), value(Value::new(listing)));
        (RESPONSE_OK, results)
    }

    /// Version 2 would open a window to edit the triggers, there is none. Not advertised, so the
    /// frontend never calls it, it is here for one that does anyway.
    fn configure_shortcuts(
        &self,
        _session_handle: ObjectPath<'_>,
        _parent_window: &str,
        _options: HashMap<String, OwnedValue>,
    ) {
        tracing::info!("ConfigureShortcuts: not supported, edit the shortcuts state file instead");
    }

    #[zbus(signal)]
    async fn activated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn deactivated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn shortcuts_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcuts: ShortcutList,
    ) -> zbus::Result<()>;

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

impl Shortcuts {
    /// The work of `BindShortcuts`: ask about what is new, remember it, bind what has a trigger.
    /// The error is the response code.
    async fn bind(
        &self,
        session: &Arc<Session>,
        app: &str,
        asked: Vec<Asked>,
        cancel: &Arc<Cancel>,
    ) -> Result<ShortcutList, u32> {
        // What the app proposes that was never agreed to, with the trigger it would get.
        let known = self.load_store();
        let new: Vec<(&Asked, Option<Spec>)> = asked
            .iter()
            .filter(|a| known.get(app, &a.id).is_none())
            .map(|a| {
                let spec = a
                    .preferred
                    .as_deref()
                    .and_then(|text| match trigger::parse(text) {
                        Ok(spec) => Some(spec),
                        Err(err) => {
                            tracing::warn!(
                                "shortcut {:?} of {app:?}: preferred trigger {text:?}: {err}",
                                a.id
                            );
                            None
                        }
                    });
                (a, spec)
            })
            .collect();

        if !new.is_empty() {
            let (allow, deny) = consent_lines(app, &new);
            tracing::info!("asking about {} new shortcut(s) of {app:?}", new.len());
            let chooser = self.chooser.clone();
            let input = format!("{allow}\n{deny}");
            let picker_cancel = cancel.clone();
            let answer = blocking(move || run_picker(&chooser, &input, &picker_cancel)).await;
            if cancel.is_cancelled() {
                return Err(RESPONSE_CANCELLED);
            }
            match answer {
                Ok(output) if allowed(&output, &allow) => {}
                Ok(_) => {
                    tracing::info!("the user did not allow the shortcuts of {app:?}");
                    return Err(RESPONSE_CANCELLED);
                }
                Err(why) => {
                    tracing::error!("the picker failed: {why}");
                    return Err(RESPONSE_OTHER);
                }
            }
        }

        // Remember. New ones get the trigger they were agreed with. Known ones keep theirs (that
        // is the user's to change) and take the description the app has now. The file is read
        // again here: the user may have edited it while the picker was open.
        let store = {
            let _one_at_a_time = lock(&self.store_lock);
            let mut store = self.load_store();
            let mut changed = false;
            for (a, spec) in &new {
                let trigger = spec.as_ref().map(trigger::to_xdg).unwrap_or_default();
                let saved = Saved {
                    trigger,
                    description: a.description.clone(),
                };
                if store.get(app, &a.id).is_none() {
                    store.insert(app, &a.id, saved);
                    changed = true;
                }
            }
            for a in &asked {
                if let Some(saved) = store.get(app, &a.id).cloned() {
                    if saved.description != a.description {
                        let description = a.description.clone();
                        store.insert(
                            app,
                            &a.id,
                            Saved {
                                description,
                                ..saved
                            },
                        );
                        changed = true;
                    }
                }
            }
            if changed {
                self.save_store(&store);
            }
            store
        };

        for a in &asked {
            let text = store
                .get(app, &a.id)
                .map(|s| s.trigger.as_str())
                .unwrap_or("");
            let spec = match spec_of(text) {
                Ok(spec) => spec,
                Err(err) => {
                    tracing::warn!(
                        "shortcut {:?} of {app:?}: trigger {text:?} in the state file: {err}",
                        a.id
                    );
                    None
                }
            };

            // Keep a hotkey that is already right, replace one that is not.
            let (keep, stale) = {
                let mut state = lock(&session.shared.state);
                let current = state.shortcuts.get(&a.id).and_then(|e| e.bound);
                let keep = matches!((current, spec), (Some((now, _)), Some(want)) if now == want);
                let stale = if keep {
                    None
                } else {
                    current.map(|(_, hotkey)| hotkey)
                };
                state.shortcuts.insert(
                    a.id.clone(),
                    Entry {
                        description: a.description.clone(),
                        bound: if keep { current } else { None },
                    },
                );
                (keep, stale)
            };
            if keep {
                continue;
            }
            if let Some(hotkey) = stale {
                self.hotkeys.release(hotkey);
            }
            let Some(spec) = spec else { continue };

            let hk = self.hotkeys.clone();
            let (events, app_id, description) = (
                session.events.clone(),
                app.to_string(),
                a.description.clone(),
            );
            match blocking(move || hk.bind(&app_id, spec, &description, events)).await {
                Ok(hotkey) => {
                    if let Some(entry) = lock(&session.shared.state).shortcuts.get_mut(&a.id) {
                        entry.bound = Some((spec, hotkey));
                    }
                    tracing::info!(
                        "shortcut {:?} of {app:?} bound to {}",
                        a.id,
                        trigger::describe(&spec)
                    );
                }
                // Not fatal: the shortcut stays in the list, without a trigger.
                Err(err) => tracing::warn!(
                    "shortcut {:?} of {app:?} ({}) not bound: {err}",
                    a.id,
                    trigger::describe(&spec)
                ),
            }
        }

        let mut state = lock(&session.shared.state);
        state.bound_called = true;
        Ok(state.listing())
    }
}

/// Turn a hotkey event into the signal the frontend passes on.
async fn forward(connection: &Connection, shared: &Shared, hotkey: u64, event: Event) {
    let Ok(emitter) = SignalEmitter::new(connection, crate::OBJECT_PATH) else {
        return;
    };
    let Ok(session) = ObjectPath::try_from(shared.path.as_str()) else {
        return;
    };
    let id = lock(&shared.state).id_of_hotkey(hotkey).map(str::to_string);
    let Some(id) = id else {
        // Gone already: the session closed, or the shortcut was rebound.
        return;
    };
    let none = HashMap::new;
    let sent = match event {
        Event::Triggered { time } => {
            Shortcuts::activated(&emitter, session, &id, u64::from(time), none()).await
        }
        Event::Released { time } => {
            Shortcuts::deactivated(&emitter, session, &id, u64::from(time), none()).await
        }
        Event::Revoked { message } => {
            tracing::info!(
                "shortcut {id:?} of {}: revoked by jff: {message}",
                shared.path
            );
            let listing = {
                let mut state = lock(&shared.state);
                let Some(entry) = state.shortcuts.get_mut(&id) else {
                    return;
                };
                entry.bound = None;
                vec![(id.clone(), properties(&entry.description, None))]
            };
            Shortcuts::shortcuts_changed(&emitter, session, listing).await
        }
    };
    if let Err(err) = sent {
        tracing::warn!("could not send the signal for {id:?}: {err}");
    }
}

/// `store::default_path`, for `main`.
pub fn default_store_path() -> Option<PathBuf> {
    store::default_path()
}
