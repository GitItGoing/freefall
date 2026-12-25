"""GTK 3 fixture app for the Linux end-to-end test (Xvfb, at-spi2-core).

    python3 gtk_fixture.py STATUS_FILE [--name NAME] [--color HEX] [--at X Y] [--drag]

One window filled with one colour, holding a "Name" entry, a password entry
prefilled with a secret, a "Press me" button and a counter label. Every
change is written to STATUS_FILE as JSON, so the test can check what the
client did without reading the screen. The password is never written out,
only its length. --drag adds an area that writes down what the mouse does.
"""

import argparse
import json
import os
import sys

import gi
from gi.repository import GLib

SECRET = "hunter2-not-for-the-model"


def main():
    p = argparse.ArgumentParser()
    p.add_argument("status")
    p.add_argument("--name", default="freefall-fixture")
    p.add_argument("--color", default="#2050c0")
    p.add_argument("--at", nargs=2, type=int, default=[100, 100])
    p.add_argument("--drag", action="store_true")
    a = p.parse_args()

    # Before GTK starts: WM_CLASS and the AT-SPI application name come from it.
    GLib.set_prgname(a.name)
    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    from gi.repository import Gdk, Gtk

    css = Gtk.CssProvider()
    css.load_from_data(f"window, box {{ background-color: {a.color}; }}".encode())
    Gtk.StyleContext.add_provider_for_screen(Gdk.Screen.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)

    state = {"pid": os.getpid(), "pressed": 0, "name": "", "focus": "", "password_chars": len(SECRET)}

    def save():
        tmp = a.status + ".tmp"
        with open(tmp, "w") as f:
            json.dump(state, f)
        os.replace(tmp, a.status)

    win = Gtk.Window(title=f"Freefall Fixture {a.name}")
    win.set_default_size(400, 300)
    win.move(*a.at)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
    box.set_border_width(16)
    win.add(box)

    name = Gtk.Entry()
    name.get_accessible().set_name("Name")
    password = Gtk.Entry()
    password.set_visibility(False)
    password.set_text(SECRET)
    password.get_accessible().set_name("Password")
    button = Gtk.Button(label="Press me")
    counter = Gtk.Label(label="Pressed 0")

    def pressed(_):
        state["pressed"] += 1
        counter.set_text(f"Pressed {state['pressed']}")
        save()

    def changed(entry):
        state["name"] = entry.get_text()
        save()

    def focused(widget, _event, label):
        state["focus"] = label
        save()
        return False

    def secret_changed(entry):
        state["password_chars"] = entry.get_text_length()
        save()

    def mouse(_widget, event):
        kind = {Gdk.EventType.BUTTON_PRESS: "down", Gdk.EventType.BUTTON_RELEASE: "up"}.get(event.type, "move")
        # Window coordinates of the screen, and whether the button is down.
        held = bool(event.state & Gdk.ModifierType.BUTTON1_MASK)
        state["mouse"].append([kind, round(event.x_root), round(event.y_root), held])
        save()
        return True

    if a.drag:
        state["mouse"] = []
        area = Gtk.DrawingArea()
        area.set_size_request(368, 120)
        mask = Gdk.EventMask
        area.add_events(mask.BUTTON_PRESS_MASK | mask.BUTTON_RELEASE_MASK | mask.POINTER_MOTION_MASK)
        for signal in ("button-press-event", "button-release-event", "motion-notify-event"):
            area.connect(signal, mouse)
        box.pack_end(area, False, False, 0)
        password.connect("focus-in-event", focused, "Password")

    button.connect("clicked", pressed)
    name.connect("changed", changed)
    password.connect("changed", secret_changed)
    name.connect("focus-in-event", focused, "Name")
    button.connect("focus-in-event", focused, "Press me")
    for w in (name, password, button, counter):
        box.pack_start(w, False, False, 0)
    win.connect("destroy", Gtk.main_quit)
    win.show_all()
    # Where each control is on the screen, for a test that clicks them.
    while Gtk.events_pending():
        Gtk.main_iteration()
    state["at"] = {}
    placed = {"name": name, "password": password, "button": button, **({"area": area} if a.drag else {})}
    for label, w in placed.items():
        _, x, y = w.get_window().get_origin()
        r = w.get_allocation()
        # A widget without its own window is placed inside its parent's.
        dx, dy = (0, 0) if w.get_has_window() else (r.x, r.y)
        state["at"][label] = [x + dx, y + dy, r.width, r.height]
    save()
    print("READY", flush=True)
    Gtk.main()
    return 0


if __name__ == "__main__":
    sys.exit(main())
