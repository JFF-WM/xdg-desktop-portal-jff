//! What the GlobalShortcuts portal remembers between sessions: for each app and shortcut id, the
//! trigger that was agreed to and the description the app gave.
//!
//! An entry here is also the user's consent: apps send `BindShortcuts` again at every start, and
//! only shortcuts that are not in the file are asked about.
//!
//! jff has no settings window, so this file is how a trigger is changed: edit the trigger of a
//! line (XDG notation, `CTRL+ALT+m`, empty for none), or delete the line to be asked again. The
//! file is read afresh at every `BindShortcuts`, so a change applies the next time an app binds.
//!
//! ```text
//! # app id <TAB> shortcut id <TAB> trigger <TAB> description
//! org.obsproject.Studio<TAB>toggle-mute<TAB>CTRL+ALT+m<TAB>Toggle mute
//! ```
//!
//! `\\`, `\t` and `\n` escape a backslash, a tab and a newline inside a field.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

const HEADER: &str = "\
# jff-portal: global shortcuts apps may use (org.freedesktop.impl.portal.GlobalShortcuts).
# One line per shortcut: app id <TAB> shortcut id <TAB> trigger <TAB> description
# To change a trigger, edit the third field (XDG notation, like CTRL+ALT+m, empty for none).
# To be asked again, delete the line. A change applies the next time the app binds its shortcuts.
";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Saved {
    /// XDG notation, or empty when the shortcut has no trigger.
    pub trigger: String,
    pub description: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Store {
    /// Keyed by (app id, shortcut id). The app id is empty for an app that is not sandboxed.
    entries: BTreeMap<(String, String), Saved>,
}

fn escape(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    for c in field.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

fn unescape(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

impl Store {
    /// A file's text. A line that does not have the four fields is skipped, so a half-edited
    /// file does not lose the rest.
    pub fn parse(text: &str) -> Self {
        let mut store = Store::default();
        for line in text.lines() {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.splitn(4, '\t');
            let (Some(app), Some(id), Some(trigger)) =
                (fields.next(), fields.next(), fields.next())
            else {
                tracing::warn!("shortcut store: skipping a line without three fields: {line:?}");
                continue;
            };
            if id.is_empty() {
                continue;
            }
            store.entries.insert(
                (unescape(app), unescape(id)),
                Saved {
                    trigger: unescape(trigger).trim().to_string(),
                    description: unescape(fields.next().unwrap_or("")),
                },
            );
        }
        store
    }

    pub fn render(&self) -> String {
        let mut text = String::from(HEADER);
        for ((app, id), saved) in &self.entries {
            text.push_str(&format!(
                "{}\t{}\t{}\t{}\n",
                escape(app),
                escape(id),
                escape(&saved.trigger),
                escape(&saved.description)
            ));
        }
        text
    }

    pub fn get(&self, app: &str, id: &str) -> Option<&Saved> {
        self.entries.get(&(app.to_string(), id.to_string()))
    }

    pub fn insert(&mut self, app: &str, id: &str, saved: Saved) {
        self.entries
            .insert((app.to_string(), id.to_string()), saved);
    }

    /// The shortcuts of one app, by id.
    pub fn for_app<'a>(&'a self, app: &'a str) -> impl Iterator<Item = (&'a str, &'a Saved)> {
        self.entries
            .iter()
            .filter(move |((a, _), _)| a == app)
            .map(|((_, id), saved)| (id.as_str(), saved))
    }

    /// An absent file is an empty store.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Self::parse(&text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Write to a temporary file and rename it over `path`, so a crash never leaves half a file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(self.render().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    }
}

/// `$XDG_STATE_HOME/jff/portal-shortcuts`, else `~/.local/state/jff/portal-shortcuts`.
pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    Some(base.join("jff").join("portal-shortcuts"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(trigger: &str, description: &str) -> Saved {
        Saved {
            trigger: trigger.into(),
            description: description.into(),
        }
    }

    #[test]
    fn round_trip_with_awkward_text() {
        let mut store = Store::default();
        store.insert(
            "org.a.B",
            "mute",
            saved("CTRL+ALT+m", "Toggle\tmute\nnow \\ done"),
        );
        store.insert("", "host-app-id", saved("", "No trigger"));
        let again = Store::parse(&store.render());
        assert_eq!(again, store);
        assert_eq!(
            again.get("org.a.B", "mute").unwrap().description,
            "Toggle\tmute\nnow \\ done"
        );
    }

    #[test]
    fn for_app_does_not_mix_apps() {
        let mut store = Store::default();
        store.insert("a", "one", saved("F5", ""));
        store.insert("a", "two", saved("F6", ""));
        store.insert("b", "one", saved("F7", ""));
        let ids: Vec<_> = store.for_app("a").map(|(id, _)| id).collect();
        assert_eq!(ids, ["one", "two"]);
        assert_eq!(store.for_app("c").count(), 0);
    }

    #[test]
    fn bad_lines_are_skipped_the_rest_is_kept() {
        let text =
            "# c\n\nnot enough\tfields\na\tok\tF5\tdesc\n\tnoid\tF1\tx\na\t\tF2\tno shortcut id\n";
        let store = Store::parse(text);
        assert_eq!(store.get("a", "ok").unwrap().trigger, "F5");
        assert_eq!(store.get("", "noid").unwrap().trigger, "F1");
        assert_eq!(store.entries.len(), 2);
    }

    #[test]
    fn a_hand_edited_trigger_is_trimmed_and_a_missing_description_is_empty() {
        let store = Store::parse("a\tid\t  CTRL+m  \n");
        let got = store.get("a", "id").unwrap();
        assert_eq!(got.trigger, "CTRL+m");
        assert_eq!(got.description, "");
    }

    #[test]
    fn save_and_load_through_a_file() {
        let dir = std::env::temp_dir().join(format!("jff-portal-store-{}", std::process::id()));
        let path = dir.join("nested").join("portal-shortcuts");
        assert_eq!(Store::load(&path).unwrap(), Store::default());
        let mut store = Store::default();
        store.insert("a", "id", saved("LOGO+F5", "d"));
        store.save(&path).unwrap();
        assert_eq!(Store::load(&path).unwrap(), store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
