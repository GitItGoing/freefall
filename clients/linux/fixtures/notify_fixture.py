"""A desktop notification service for the drive end-to-end test.

    python3 notify_fixture.py LOG_FILE

Owns org.freedesktop.Notifications on the test's private session bus. Every
call is written to LOG_FILE as one JSON line. What it answers is the word in
LOG_FILE.answer when a notification comes: allow, deny, close or nothing.
"""

import json
import sys

from gi.repository import Gio, GLib

NAME = "org.freedesktop.Notifications"
XML = f"""<node><interface name="{NAME}">
<method name="GetCapabilities"><arg type="as" direction="out"/></method>
<method name="CloseNotification"><arg type="u" direction="in"/></method>
<method name="Notify"><arg type="s" direction="in"/><arg type="u" direction="in"/><arg type="s" direction="in"/>
<arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="as" direction="in"/>
<arg type="a{{sv}}" direction="in"/><arg type="i" direction="in"/><arg type="u" direction="out"/></method>
<signal name="ActionInvoked"><arg type="u"/><arg type="s"/></signal>
<signal name="NotificationClosed"><arg type="u"/><arg type="u"/></signal>
</interface></node>"""


def main():
    log_path, last = sys.argv[1], 0

    def log(**what):
        with open(log_path, "a") as f:
            f.write(json.dumps(what) + "\n")

    def answer(conn, path, number):
        with open(log_path + ".answer") as f:
            word = f.read().strip()

        def emit(signal, args):
            conn.emit_signal(None, path, NAME, signal, args)

        if word in ("allow", "deny"):
            emit("ActionInvoked", GLib.Variant("(us)", (number, word)))
        if word in ("allow", "deny", "close"):
            emit("NotificationClosed", GLib.Variant("(uu)", (number, 2)))
        return False

    def call(conn, _sender, path, _iface, method, args, reply):
        nonlocal last
        if method == "GetCapabilities":
            reply.return_value(GLib.Variant("(as)", (["actions", "body", "body-markup"],)))
        elif method == "CloseNotification":
            log(closed=args.unpack()[0])
            reply.return_value(None)
        elif method == "Notify":
            _app, _replaces, _icon, title, body, actions, hints, _timeout = args.unpack()
            last += 1
            log(id=last, title=title, body=body, actions=actions, urgency=hints.get("urgency"))
            reply.return_value(GLib.Variant("(u)", (last,)))
            GLib.timeout_add(700, answer, conn, path, last)

    def on_bus(conn, _name):
        conn.register_object("/org/freedesktop/Notifications", Gio.DBusNodeInfo.new_for_xml(XML).interfaces[0], call)

    def owned(*_):
        print("READY", flush=True)

    Gio.bus_own_name(Gio.BusType.SESSION, NAME, Gio.BusNameOwnerFlags.NONE, on_bus, owned, lambda *_: sys.exit(1))
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()
