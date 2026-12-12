#!/usr/bin/env python3
"""Manual test client for the GlobalShortcuts portal. Needs PyGObject (python-gobject).

Creates a session, asks for two shortcuts and prints Activated/Deactivated until Ctrl+C.
Run it from a terminal inside the jff session, with `global-hotkeys` on in jff.

The portal frontend refuses GlobalShortcuts to a caller without an app id, and a process started
from a terminal has none. The script declares one through the host Registry (xdg-desktop-portal
1.19 or newer), which only accepts ids that have a desktop file, so it writes a hidden
~/.local/share/applications/org.jff.ShortcutsTest.desktop when it is missing. Delete it when done.
"""

import os
import sys
from gi.repository import Gio, GLib

BUS = "org.freedesktop.portal.Desktop"
PATH = "/org/freedesktop/portal/desktop"
IFACE = "org.freedesktop.portal.GlobalShortcuts"

conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
sender = conn.get_unique_name()[1:].replace(".", "_")
loop = GLib.MainLoop()
session = f"{PATH}/session/{sender}/jffshortcuts"


def request(method, params, token):
    """Call a Request-returning method and wait for its Response signal."""
    path = f"{PATH}/request/{sender}/{token}"
    done = {}

    def on_response(_c, _s, _p, _i, _n, args):
        done["code"], done["results"] = args[0], args[1]
        loop.quit()

    sub = conn.signal_subscribe(
        BUS,
        "org.freedesktop.portal.Request",
        "Response",
        path,
        None,
        Gio.DBusSignalFlags.NONE,
        on_response,
    )
    conn.call_sync(
        BUS, PATH, IFACE, method, params, None, Gio.DBusCallFlags.NONE, -1, None
    )
    loop.run()
    conn.signal_unsubscribe(sub)
    return done["code"], done["results"]


def on_signal(_c, _s, _p, _i, name, args):
    if name in ("Activated", "Deactivated"):
        print(f"{name:12} {args[1]}  t={args[2]}", flush=True)
    elif name == "ShortcutsChanged":
        print("ShortcutsChanged", args[1], flush=True)


APP_ID = "org.jff.ShortcutsTest"
desktop = os.path.join(GLib.get_user_data_dir(), "applications", APP_ID + ".desktop")
if not os.path.exists(desktop):
    os.makedirs(os.path.dirname(desktop), exist_ok=True)
    with open(desktop, "w") as f:
        f.write(
            "[Desktop Entry]\nType=Application\nName=jff shortcuts test\n"
            "Exec=true\nNoDisplay=true\n"
        )
    print("wrote", desktop)
try:
    conn.call_sync(
        BUS,
        PATH,
        "org.freedesktop.host.portal.Registry",
        "Register",
        GLib.Variant("(sa{sv})", (APP_ID, {})),
        None,
        Gio.DBusCallFlags.NONE,
        -1,
        None,
    )
    print("registered as", APP_ID)
except GLib.Error as err:
    print("Registry.Register failed (portal older than 1.19?):", err.message)

conn.signal_subscribe(BUS, IFACE, None, PATH, None, Gio.DBusSignalFlags.NONE, on_signal)

code, _ = request(
    "CreateSession",
    GLib.Variant(
        "(a{sv})",
        (
            {
                "handle_token": GLib.Variant("s", "create"),
                "session_handle_token": GLib.Variant("s", "jffshortcuts"),
            },
        ),
    ),
    "create",
)
print("CreateSession ->", code, "(0 = ok, 2 = failed: is global-hotkeys on in jff?)")
if code != 0:
    sys.exit(1)

shortcuts = [
    (
        "ptt",
        {
            "description": GLib.Variant("s", "Push to talk"),
            "preferred_trigger": GLib.Variant("s", "CTRL+ALT+space"),
        },
    ),
    (
        "mute",
        {
            "description": GLib.Variant("s", "Toggle mute"),
            "preferred_trigger": GLib.Variant("s", "LOGO+F9"),
        },
    ),
]
code, results = request(
    "BindShortcuts",
    GLib.Variant(
        "(oa(sa{sv})sa{sv})",
        (session, shortcuts, "", {"handle_token": GLib.Variant("s", "bind")}),
    ),
    "bind",
)
print("BindShortcuts ->", code, "(1 = you denied the prompt)")
for sid, props in results.get("shortcuts", []):
    print(
        f"  {sid}: trigger={props.get('trigger_description')!r} ({props.get('description')})"
    )

print("Press the triggers. Ctrl+C to quit (closes the session).", flush=True)
try:
    loop.run()
except KeyboardInterrupt:
    conn.call_sync(
        BUS,
        session,
        "org.freedesktop.portal.Session",
        "Close",
        None,
        None,
        Gio.DBusCallFlags.NONE,
        -1,
        None,
    )
