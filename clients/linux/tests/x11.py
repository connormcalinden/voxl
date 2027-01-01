"""Paint a known Xvfb desktop and record what the real server delivers there."""
import os
from pathlib import Path

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk

root = Path(os.environ["VOXL_TEST_ROOT"])
assert os.environ["XAUTHORITY"] == str(root / "Xauthority")


def event(name):
    with (root / "events").open("a") as out:
        print(name, file=out)


def key(window, e):
    if e.keyval == Gdk.KEY_a:
        event("typed")
    if e.keyval == Gdk.KEY_c and e.state & Gdk.ModifierType.CONTROL_MASK:
        Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).set_text("voxl copy", -1)
    if e.keyval == Gdk.KEY_v and e.state & Gdk.ModifierType.CONTROL_MASK:
        clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
        if clipboard.wait_for_text() == "voxl paste":
            event("pasted")


window = Gtk.Window()
window.set_default_size(960, 540)
window.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.SCROLL_MASK)
window.connect("button-press-event", lambda *_: event("click"))
window.connect("scroll-event", lambda *_: event("scroll"))
window.connect("key-press-event", key)
style = Gtk.CssProvider()
style.load_from_data(b"window { background: linear-gradient(to right, #fe1964, #2367ef); }")
window.get_style_context().add_provider(style, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
window.show_all()
window.get_window().focus(Gdk.CURRENT_TIME)
event("ready")
Gtk.main()
