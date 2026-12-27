# SPDX-License-Identifier: MPL-2.0
"""Native input and window placement for the drag test under headless Sway."""
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import time


def place(pid, x, y, width, height):
    # A Wayland client cannot place its own window. Let Sway do it once it is mapped.
    command = (f'[pid={pid} shell="xdg_shell"] floating enable, border none, '
               f'resize set {width} {height}, move position {x} {y}')
    return subprocess.run(["swaymsg", "-q", command]).returncode == 0


def pointer():
    # As in Maktab-Kit's Wayland test, keep one virtual pointer for the whole drag.
    # Objects 1..4 are the display, registry, virtual pointer manager and pointer.
    sock = socket.socket(socket.AF_UNIX)
    sock.settimeout(5)
    sock.connect(os.path.join(os.environ["XDG_RUNTIME_DIR"], os.environ["WAYLAND_DISPLAY"]))

    def request(obj, opcode, *args):
        body = b"".join(a if isinstance(a, bytes) else struct.pack("=I", a) for a in args)
        sock.sendall(struct.pack("=IHH", obj, opcode, len(body) + 8) + body)

    request(1, 1, 2)  # get_registry
    with sock.makefile("rb") as stream:
        while True:
            obj, opcode, size = struct.unpack("=IHH", stream.read(8))
            body = stream.read(size - 8)
            if obj == 2 and opcode == 0:
                name, length = struct.unpack_from("=II", body)
                if body[8:8 + length] == b"zwlr_virtual_pointer_manager_v1\0":
                    request(2, 0, name, body[4:8 + ((length + 3) & ~3)], 1, 3)
                    break
    request(3, 0, 0, 4)  # create_virtual_pointer on the default seat

    def event(opcode, *args):
        request(4, opcode, int(time.monotonic() * 1000) & 0xffffffff, *args)
        request(4, 4)  # frame

    return event


class Wayland:
    def __init__(self, *geometry):
        self.geometry = geometry
        self.event = pointer()
        output, = json.loads(subprocess.check_output(["swaymsg", "-r", "-t", "get_outputs"]))
        self.width, self.height = output["rect"]["width"], output["rect"]["height"]
        assert output["scale"] == 2, output

    def place(self, process):
        return place(process.pid, *self.geometry)

    def source(self, files):
        return [sys.executable, str(Path(__file__).with_name("source_gtk.py"))]

    def move(self, x, y):
        self.event(1, int(x), int(y), self.width, self.height)

    def button(self, down):
        self.event(2, 0x110, int(down))  # BTN_LEFT

    def type_keys(self, *keys):
        # Each wtype call adds a keyboard. Give the window time to bind it before the first key.
        subprocess.run(["wtype", "-s", "250", *keys], check=True)

    def press(self, letter):
        # Send the Control key itself as well as the modifier state.
        self.type_keys("-P", "Control_L", "-M", "ctrl", "-k", letter, "-m", "ctrl", "-p", "Control_L")

    def write(self, text):
        self.type_keys("-d", "30", text)

    def named(self, name):
        self.type_keys("-k", name)

    def shot(self, file):
        # Compare the line and cards in the same logical coordinates as the pointer.
        subprocess.run(["grim", "-s", "1", file], check=True)
