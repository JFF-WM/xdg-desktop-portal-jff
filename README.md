# jff-portal

An xdg-desktop-portal **ScreenCast** backend for jff that can share a **single window** (or a
monitor) with OBS, browsers (WebRTC) and any other app that uses the ScreenCast portal. It is also
the **Inhibit** backend (apps can keep the screen on or hold off suspend and logout, see
[Inhibit](#inhibit)), the **Screenshot** backend (see [Screenshot](#screenshot)) and the
**GlobalShortcuts** backend (push-to-talk and recording hotkeys, see
[GlobalShortcuts](#globalshortcuts)).

`xdg-desktop-portal-wlr` only shares monitors and regions, so OBS offers no window source with
it. jff-portal reads pictures through `ext-image-copy-capture-v1` and
`ext-foreign-toplevel-list-v1`, which jff offers for windows as well as monitors, and publishes
them as a PipeWire stream.

## Build and install

```
tools/install-jff.sh          # builds and installs jff and jff-portal
```

or only the portal:

```
cargo build --release --manifest-path portal/Cargo.toml
sudo install -Dm755 portal/target/release/jff-portal /usr/bin/jff-portal
sudo install -Dm644 portal/data/jff.portal /usr/share/xdg-desktop-portal/portals/jff.portal
sudo install -Dm644 portal/data/org.freedesktop.impl.portal.desktop.jff.service \
    /usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.jff.service
sudo install -Dm644 portal/data/xdg-desktop-portal-jff.service \
    /usr/lib/systemd/user/xdg-desktop-portal-jff.service
```

Building needs the PipeWire development files (`libpipewire`), `libxkbcommon` and clang (for the
bindings).

## Enable

jff writes `~/.config/xdg-desktop-portal/jff-portals.conf` routing ScreenCast to `jff;wlr` (jff
first, `xdg-desktop-portal-wlr` if jff-portal is not installed). If you edited that file yourself
(it no longer starts with `# managed by jff`), jff leaves it alone: set

```
org.freedesktop.impl.portal.ScreenCast=jff;wlr
```

in it, then `systemctl --user restart xdg-desktop-portal` and restart the app.

In OBS, **Sources > + > Window Capture (PipeWire)** now exists.

## Inhibit

`org.freedesktop.impl.portal.Inhibit` is served too. What an app asks for turns into:

| Flag | What jff-portal does |
| --- | --- |
| idle | a `zwp_idle_inhibitor_v1` on a surface of its own (jff keeps the screen awake while it exists) |
| suspend | a logind `sleep` inhibitor lock |
| logout | a logind `shutdown` inhibitor lock |
| user switch | nothing: jff and logind have no such thing |

Everything is let go when the app closes its request or leaves the bus. When none of the asked-for
kinds could be set up (for example jff lacks `zwp_idle_inhibit_manager_v1` and the app only asked
for idle), the call fails with a D-Bus error instead of pretending, so a frontend that passes errors
on lets the app fall back to something else
([xdg-desktop-portal-gtk#465](https://github.com/flatpak/xdg-desktop-portal-gtk/issues/465)).
`CreateMonitor` works, but jff has no session state to report, so no `StateChanged` is sent.

To use it, route it in `~/.config/xdg-desktop-portal/jff-portals.conf` next to ScreenCast:

```
org.freedesktop.impl.portal.Inhibit=jff;gtk
```

## Screenshot

`org.freedesktop.impl.portal.Screenshot` takes one picture through the same capture the ScreenCast
side uses and saves it as a PNG in `Screenshots/` inside your pictures directory
(`XDG_PICTURES_DIR` from `user-dirs.dirs`, else `~/Pictures`), named `Screenshot from <date>
<time>.png`. The app gets the file's URI.

- An app that asks for an **interactive** screenshot gets the picker with every monitor and window.
- Any other request shoots the only monitor, or, with several, shows the picker with the monitors:
  there is no single picture of a whole multi-monitor desktop.
- A monitor is saved opaque; a window keeps its transparency.
- `PickColor` is not supported (it answers with a failure).

Route it in `jff-portals.conf`:

```
org.freedesktop.impl.portal.Screenshot=jff;wlr;gtk
```

## GlobalShortcuts

`org.freedesktop.impl.portal.GlobalShortcuts` lets apps such as OBS, Discord or any push-to-talk
tool register hotkeys that work whichever window has the focus. Each one becomes a hotkey that
jff-portal binds in jff through [`xx-hotkey-v1`](https://wayland.app/protocols/xx-hotkey-v1), the
protocol jff already has for its own clients. Sandboxed apps are covered too: jff hides
`xx-hotkey` from them, jff-portal is not sandboxed and binds on their behalf, each hotkey tagged
with the app's id (`jff msg hotkeys` shows it).

jff must have it switched on, it is off by default. In `config.kdl`:

```
global-hotkeys
```

Route it in `jff-portals.conf` next to the others, then restart the portal and the app:

```
org.freedesktop.impl.portal.GlobalShortcuts=jff
```

What an app sees:

- `Activated` when the trigger is pressed and `Deactivated` when it is released, so press-and-hold
  (push-to-talk) works. A trigger that is a lone modifier key (say `Super_L`) is a tap in jff:
  both signals arrive together on release.
- A trigger is written like `CTRL+ALT+m` or `LOGO+F5` (the
  [shortcuts specification](https://specifications.freedesktop.org/shortcuts/latest)). `NUM` and
  `CAPS` are accepted and ignored, jff never matches on lock keys. An upper-case letter means
  Shift: `CTRL+A` is `CTRL+SHIFT+a`.

### Who decides

- **You**, the first time an app asks for a shortcut: the picker (see below) shows one line per
  choice, `[0] allow org.obsproject.Studio: Ctrl+Alt+m "Toggle mute"; ...` and `[1] deny`. Denying
  or pressing Escape binds nothing and is not remembered.
- **jff**, for the trigger itself. Its policy applies as for any client: a bare letter is refused,
  a trigger that one of jff's own bindings or another app holds is refused. A shortcut jff
  refuses stays in the app's list with an empty trigger text, and the reason is in the portal's
  log.

### Changing a trigger

jff has no settings window, so the answers live in a file you can edit,
`$XDG_STATE_HOME/jff/portal-shortcuts` (`~/.local/state/jff/portal-shortcuts`):

```
# app id <TAB> shortcut id <TAB> trigger <TAB> description
org.obsproject.Studio	toggle-mute	CTRL+ALT+m	Toggle mute
```

Edit the third field (empty for none) and the new trigger is used the next time the app binds
its shortcuts, usually when it starts. Delete a line to be asked again. A shortcut an app asks for
with no usable `preferred_trigger` starts with an empty trigger: put one there.

### Limits

- Keyboard keys only: the notation has no pointer buttons, so a mouse button cannot be bound this
  way (a native `xx-hotkey` client can).
- No `ConfigureShortcuts` (interface version 2): it would need a window. The portal reports
  version 1.
- An app that opens a second session while the first is still open and asks for the same trigger
  gets `already_bound` from jff for the second one.
- `global-hotkeys` is looked up when a session is created: turning it on in jff needs no portal
  restart, turning it off revokes every hotkey and the apps are told through `ShortcutsChanged`.

## The picker

There is no GUI toolkit in jff-portal. When an app asks to share something, or to bind shortcuts
for the first time, a command is run:
it gets one line per source on stdin and has to print the chosen line (dmenu style):

```
[0] monitor: DP-1
[1] window: Terminal (foot)
```

The default is `fuzzel --dmenu`. Change it in `$XDG_CONFIG_HOME/jff/portal.conf`:

```
chooser = ["wofi", "--dmenu"]
```

or with `JFF_PORTAL_CHOOSER="rofi -dmenu"` in the portal's environment. Only the lines the portal
offered are accepted: anything else the picker prints is rejected. Printing nothing (Escape) cancels.

## Limits

- Windows and monitors only; no virtual monitors, no input injection, no RemoteDesktop. (Global
  shortcuts are the one input feature: they only observe, they never inject.)
- The cursor is never part of the picture. "Hidden" and "metadata" cursor modes are offered (no "embedded"). In metadata mode the stream carries the cursor's position, hotspot and bitmap (`SPA_META_Cursor`) and the app draws it: OBS and browsers do. It needs a jff with cursor capture sessions; with an older one the stream just has no cursor. Animated cursors only advance when jff's loop wakes for something else.
- The stream is offered as BGRx (opaque) first and BGRA second. Both are written with a fully opaque alpha byte unless the consumer picked BGRA and the source really has alpha.
- Pictures go through `wl_shm` and a CPU copy: fine for calls and recording, not for 4K at 60.
- jff only sends a picture when the window changed; the last one is repeated for the consumer.
- When a shared window closes, its stream and the session end.
- jff-portal must not run inside a sandbox: jff hides the window list from sandboxed clients.

## Debugging

`RUST_LOG=debug jff-portal`, `journalctl --user -u xdg-desktop-portal -b`,
`pw-cli ls Node | grep -i jff`.
