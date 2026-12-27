# SPDX-License-Identifier: MPL-2.0
"""A small window to drag files from, through X11 (XDND) or Wayland.

  source_gtk.py <x> <y> <file>...
"""
import os
import sys
from pathlib import Path

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, GLib, Gtk  # noqa: E402

files = [Path(p).as_uri() for p in sys.argv[3:]]
window = Gtk.Window(decorated=False)
window.set_default_size(100, 100)
window.set_keep_above(True)
box = Gtk.EventBox()
box.add(Gtk.Label(label="files"))
box.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, [], Gdk.DragAction.COPY)
box.drag_source_add_uri_targets()
box.connect("drag-data-get", lambda _w, _c, data, _i, _t: data.set_uris(files))
box.connect("drag-begin", lambda *_: print("started", flush=True))
box.connect("drag-end", lambda *_: print("done", flush=True))
window.add(box)
window.show_all()
x, y = map(int, sys.argv[1:3])
if os.environ.get("WAYLAND_DISPLAY"):
    from wayland import place

    def ready():
        if not place(os.getpid(), x, y, 100, 100):
            print("Sway could not place the file source", flush=True)
            Gtk.main_quit()
        else:
            print("ready", flush=True)
        return False

    GLib.timeout_add(1000, ready)
else:
    window.move(x, y)
    GLib.timeout_add(1000, lambda: print("ready", flush=True))
Gtk.main()
