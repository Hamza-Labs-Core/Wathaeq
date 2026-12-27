# SPDX-License-Identifier: MPL-2.0
"""Drag real files from another program onto the window of Wathaeq, on a GitHub runner.

  drag.py <app> <out folder>

A small window of another program offers the files through the drag and drop of the system: OLE on
Windows, AppKit on macOS, XDND or Wayland on Linux. The pointer of the system presses there, moves
over Wathaeq and lets go. Two files dropped in the reader must open; two files dropped between the
first and the second page card must go in there, as one change that one Undo takes back. What came
of it is read from the file that Ctrl+S writes, and the pictures of the screen show whether the line
was where the pointer was.

Before that, what is typed in a field must go on in it after the help window was open: the filter
for the events of the window serves both.
"""
import os
import subprocess
import sys
import threading
import time
import traceback
from pathlib import Path

from PIL import Image, ImageChops

HERE = Path(__file__).resolve().parent
# Wathaeq on the screen, and the window with the files beside it.
LEFT, TOP, WIDE, HIGH = 0, 40, 800, 700
SOURCE = (830, 100)
# One page card and the gap after it.
STEP = 196
failures = []


def check(what, ok, detail=""):
    print(("ok    " if ok else "WRONG ") + what + (f": {detail}" if detail and not ok else ""), flush=True)
    if not ok:
        failures.append(what)
        tell(what + (f": {detail}" if detail else ""))


def tell(problem):
    """Show the reason on the page of the run at once: the log comes when the whole job is over."""
    lines = " ".join(problem.split())
    print(f"::error title=Drag files on {sys.platform}::{lines}", flush=True)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
            summary.write(f"- Drag files on {sys.platform}: {lines}\n")


class Windows:
    COMMAND = 0x11

    def __init__(self):
        import ctypes

        self.ctypes, self.user = ctypes, ctypes.windll.user32
        self.user.SetProcessDPIAware()

    def place(self, process):
        from ctypes import wintypes

        found = []

        @self.ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
        def look(window, _):
            pid = wintypes.DWORD()
            self.user.GetWindowThreadProcessId(window, self.ctypes.byref(pid))
            if pid.value == process.pid and self.user.IsWindowVisible(window):
                found.append(window)
            return True

        self.user.EnumWindows(look, 0)
        for window in found:
            self.user.MoveWindow(wintypes.HWND(window), LEFT, TOP, WIDE, HIGH, True)
        return bool(found)

    def source(self, files):
        script = str(HERE / "source.ps1")
        return ["powershell", "-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File", script]

    def move(self, x, y):
        self.user.SetCursorPos(int(x), int(y))

    def button(self, down):
        self.user.mouse_event(2 if down else 4, 0, 0, 0, 0)

    def key(self, code, command=False):
        codes = [self.COMMAND, code] if command else [code]
        for c in codes:
            self.user.keybd_event(c, 0, 0, 0)
        for c in reversed(codes):
            self.user.keybd_event(c, 0, 2, 0)

    def press(self, letter):
        self.key(ord(letter.upper()), command=True)

    def write(self, text):
        for c in text:
            self.key(ord(c.upper()))
            time.sleep(0.03)

    KEYS = {"Return": 0x0D, "F1": 0x70, "Escape": 0x1B, "Down": 0x28}

    def named(self, name):
        self.key(self.KEYS[name])

    def shot(self, file):
        from PIL import ImageGrab

        ImageGrab.grab().save(file)


class Mac:
    CODES = dict(zip("asdfhgzxcvbqweryt", [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 14, 15, 16, 17]))
    CODES |= {"o": 31, "u": 32, "i": 34, "p": 35, "l": 37, "j": 38, "k": 40, "n": 45, "m": 46, " ": 49}

    def __init__(self):
        import ApplicationServices as ax
        import Quartz

        self.ax, self.q, self.down, self.pid = ax, Quartz, False, None
        # Keys go to the program itself, or like those of a keyboard to the program in front.
        self.keyboard = False
        check("the runner may move the pointer", ax.AXIsProcessTrusted())

    def place(self, process):
        self.pid = process.pid
        app = self.ax.AXUIElementCreateApplication(process.pid)
        error, windows = self.ax.AXUIElementCopyAttributeValue(app, "AXWindows", None)
        if error or not windows:
            return False
        for name, kind, value in (
            ("AXPosition", self.ax.kAXValueCGPointType, self.q.CGPointMake(LEFT, TOP)),
            ("AXSize", self.ax.kAXValueCGSizeType, self.q.CGSizeMake(WIDE, HIGH)),
        ):
            self.ax.AXUIElementSetAttributeValue(windows[0], name, self.ax.AXValueCreate(kind, value))
        return True

    def source(self, files):
        return [sys.executable, str(HERE / "source_mac.py")]

    def mouse(self, kind):
        event = self.q.CGEventCreateMouseEvent(None, kind, self.at, 0)
        self.q.CGEventSetIntegerValueField(event, self.q.kCGMouseEventClickState, 1)
        self.q.CGEventPost(self.q.kCGHIDEventTap, event)

    def move(self, x, y):
        self.at = (x, y)
        self.mouse(self.q.kCGEventLeftMouseDragged if self.down else self.q.kCGEventMouseMoved)

    def button(self, down):
        self.down = down
        self.mouse(self.q.kCGEventLeftMouseDown if down else self.q.kCGEventLeftMouseUp)

    COMMAND = 55

    def key(self, code, command=False):
        # The program hears of Command only when that key itself goes down, as on a keyboard: the
        # flag on the letter alone does nothing.
        steps = [(code, True, command), (code, False, command)]
        if command:
            steps = [(self.COMMAND, True, True), *steps, (self.COMMAND, False, False)]
        for number, down, held in steps:
            event = self.q.CGEventCreateKeyboardEvent(None, number, down)
            self.q.CGEventSetFlags(event, self.q.kCGEventFlagMaskCommand if held else 0)
            if self.keyboard:
                self.q.CGEventPost(self.q.kCGHIDEventTap, event)
            else:
                self.q.CGEventPostToPid(self.pid, event)
            time.sleep(0.02)

    def press(self, letter):
        self.key(self.CODES[letter], command=True)

    def write(self, text):
        for c in text:
            self.key(self.CODES[c])
            time.sleep(0.03)

    KEYS = {"Return": 36, "F1": 122, "Escape": 53, "Down": 125}

    def named(self, name):
        self.key(self.KEYS[name])

    def shot(self, file):
        subprocess.run(["screencapture", "-x", str(file)], check=True)


class X11:
    def run(self, *what):
        return subprocess.run(["xdotool", *map(str, what)], capture_output=True, text=True)

    def place(self, process):
        found = self.run("search", "--onlyvisible", "--pid", process.pid).stdout.split()
        for window in found:
            self.run("windowsize", window, WIDE, HIGH)
            self.run("windowmove", window, LEFT, TOP)
        return bool(found)

    def source(self, files):
        return [sys.executable, str(HERE / "source_gtk.py")]

    def move(self, x, y):
        self.run("mousemove", int(x), int(y))

    def button(self, down):
        self.run("mousedown" if down else "mouseup", 1)

    def press(self, letter):
        self.run("key", f"ctrl+{letter}")

    def write(self, text):
        self.run("type", "--delay", 30, text)

    def named(self, name):
        # By its name, xdotool sends F1 together with Alt.
        self.run("key", 67 if name == "F1" else name)

    def shot(self, file):
        subprocess.run(["import", "-window", "root", str(file)], check=True)


def pdf(file, words):
    """A PDF with one of these words on each page."""
    kids = " ".join(f"{4 + 2 * i} 0 R" for i in range(len(words)))
    objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        f"<< /Type /Pages /Kids [{kids}] /Count {len(words)} >>",
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    ]
    for i, word in enumerate(words):
        text = f"BT /F1 24 Tf 40 300 Td ({word}) Tj ET"
        objects.append(
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Contents {5 + 2 * i} 0 R "
            "/Resources << /Font << /F1 3 0 R >> >> >>"
        )
        objects.append(f"<< /Length {len(text)} >>\nstream\n{text}\nendstream")
    out, places = "%PDF-1.7\n", []
    for n, content in enumerate(objects, 1):
        places.append(len(out))
        out += f"{n} 0 obj\n{content}\nendobj\n"
    table = len(out)
    out += f"xref\n0 {len(places) + 1}\n0000000000 65535 f \n"
    out += "".join(f"{p:010} 00000 n \n" for p in places)
    out += f"trailer\n<< /Size {len(places) + 1} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n"
    file.write_text(out, "ascii", newline="\n")
    return file


def words(app, file, out):
    """The word on each page of a file, read by the program itself."""
    text = out / (file.stem + ".txt")
    subprocess.run([str(app), "export-text", "-o", str(text), str(file)], check=True, timeout=60)
    return text.read_text("utf-8-sig").split()


class Drag:
    """The files are held over the window, until `drop`."""

    def __init__(self, view, files):
        self.view = view
        self.process = subprocess.Popen(
            [*view.source(files), *map(str, SOURCE), *map(str, files)], stdout=subprocess.PIPE, text=True
        )
        line = self.process.stdout.readline().strip()
        check("the window with the files is there", line == "ready", line)
        self.said, self.asked = [], False
        self.listener = threading.Thread(target=self.listen, daemon=True)
        self.listener.start()
        self.x, self.y = SOURCE[0] + 50, SOURCE[1] + 50
        view.move(self.x, self.y)
        time.sleep(0.5)
        view.button(True)
        time.sleep(0.3)

    def listen(self):
        for text in self.process.stdout:
            self.said.append(text.strip())

    def to(self, x, y):
        """Like a hand: in small steps."""
        steps = max(2, int(max(abs(x - self.x), abs(y - self.y)) / 12))
        for i in range(1, steps + 1):
            self.view.move(self.x + (x - self.x) * i / steps, self.y + (y - self.y) * i / steps)
            time.sleep(0.015)
        self.x, self.y = x, y
        time.sleep(0.6)
        if not self.asked:
            self.asked = True
            check("the other program starts the drag", "started" in self.said, f"it said {self.said}")

    def drop(self):
        self.view.button(False)
        time.sleep(2)
        self.process.kill()
        self.process.wait(20)
        self.listener.join(5)
        print(f"note: the other program says {self.said}")
        # macOS says 0 and Windows None when nobody took the files.
        done = [text for text in self.said if text.startswith("done")]
        check("the drag ends with the files taken", bool(done) and done[-1] not in ("done: 0", "done: None"),
              f"it said {self.said}")


def line(before, after):
    """Where the line of the page grid has come up, from the left and its top, or None."""
    scale = after.width / SCREEN
    box = [int(v * scale) for v in (LEFT, TOP, LEFT + WIDE, TOP + HIGH)]
    changed = ImageChops.difference(before.crop(box), after.crop(box)).convert("L").point(lambda v: 255 * (v > 24))
    # The share of every column that has changed.
    share = changed.resize((changed.width, 1), Image.Resampling.BOX).tobytes()
    tall = [170 < v / 255 * changed.height / scale < 260 for v in share]
    x = 0
    while x < len(tall):
        end = x
        while end < len(tall) and tall[end]:
            end += 1
        if 3 <= (end - x) / scale <= 6:
            top = changed.crop(((x + end) // 2, 0, (x + end) // 2 + 1, changed.height)).getbbox()[1]
            return LEFT + (x + end) / 2 / scale, TOP + top / scale
        x = max(end, x) + 1
    return None


def different(one, two):
    """How many dots differ."""
    return ImageChops.difference(one, two).convert("L").point(lambda v: 255 * (v > 24)).histogram()[255]


def field(view, click, shot):
    """Letters typed after the help window was open go on in the field."""
    def bar(name):
        picture = shot(name)
        scale = picture.width / SCREEN
        return picture.crop([int(v * scale) for v in (LEFT, TOP, LEFT + WIDE, TOP + 160)])

    def start():
        click()
        view.press("f")
        time.sleep(0.5)
        empty = bar("f1-empty")
        view.write("ab")
        time.sleep(0.5)
        return empty, bar("f2-short")

    empty, short = start()
    if sys.platform == "darwin" and different(empty, short) <= 20:
        print("note: keys sent to the program itself did not arrive, now like those of a keyboard")
        view.keyboard = True
        empty, short = start()
    view.write("c")
    time.sleep(0.5)
    wanted = bar("f3-wanted")
    check("the field shows what is typed", different(empty, short) > 20 and different(short, wanted) > 5)
    view.press("a")
    view.write("ab")
    time.sleep(0.5)
    before = shot("f4-before-help")
    view.named("F1")
    time.sleep(3)
    check("the help window opens", different(before, shot("f5-help")) > 20000)
    view.named("Escape")
    time.sleep(2)
    check("the help window closes", different(before, shot("f6-after-help")) < 5000)
    view.write("c")
    time.sleep(0.3)
    least = None
    for _ in range(12):  # The line in the field blinks.
        now = different(wanted, bar("f7-after"))
        least = now if least is None else min(least, now)
        if not least:
            break
        time.sleep(0.17)
    check("the next letter is in the field", least == 0, f"{least} dots differ")


def main():
    global SCREEN
    app, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    if sys.platform == "linux" and os.environ.get("WAYLAND_DISPLAY"):
        from wayland import Wayland
        view = Wayland(LEFT, TOP, WIDE, HIGH)
    else:
        view = {"win32": Windows, "darwin": Mac}.get(sys.platform, X11)()
    folder = out / "files"
    folder.mkdir(exist_ok=True)
    book = pdf(folder / "Book.pdf", ["book"])
    readers = [pdf(folder / f"{n}.pdf", [f"{n}{i}" for i in (1, 2, 3)]) for n in ("first", "second")]
    # Names with a space and in Arabic come through as well.
    added = [pdf(folder / "New pages.pdf", ["new"]), pdf(folder / "صفحة.pdf", ["arabic"])]

    def shot(name):
        file = out / f"{name}.png"
        view.shot(file)
        return Image.open(file).convert("RGB")

    process = subprocess.Popen([str(app), "--lang=en", str(book)])
    try:
        for _ in range(60):
            if view.place(process):
                break
            time.sleep(0.5)
        else:
            check("the window of Wathaeq opens", False, f"exit code {process.poll()}")
            shot("0-no-window")
            return
        time.sleep(3)
        view.place(process)
        time.sleep(1)
        first = shot("1-reader")
        # On a Mac with a fine display a picture has more dots than the screen has places.
        SCREEN = first.width
        if sys.platform == "darwin":
            SCREEN = view.q.CGDisplayBounds(view.q.CGMainDisplayID()).size.width
        print(f"note: the screen is {SCREEN} wide, the picture {first.width}")

        def window(picture):
            """Only Wathaeq, without its last lines: the Dock of macOS is over them."""
            scale = picture.width / SCREEN
            return picture.crop([int(v * scale) for v in (LEFT, TOP, LEFT + WIDE, TOP + HIGH - 40)])

        def click():
            """Give the window the keyboard, at a place where nothing happens."""
            view.move(210, 620)
            view.button(True)
            view.button(False)
            time.sleep(0.5)

        field(view, click, shot)

        # In the reader both files open, and the last one is showing. The three checks tell apart
        # that no drag started, that the window did not get it and that no file opened.
        before = window(shot("2-before"))
        drag = Drag(view, readers)
        drag.to(400, 400)
        seen = different(before, window(shot("2-over-the-reader")))
        check("the window shows that files are over it", seen > 2000, f"{seen} dots differ")
        drag.drop()
        seen = different(before, window(shot("2-dropped")))
        check("another file is showing after the drop", seen > 5000, f"{seen} dots differ")

        def organize(name):
            reader = window(shot("3-reader"))
            view.press("k")
            time.sleep(1)
            view.write("organize mode")
            time.sleep(1)
            # The first line looks for the words in the document. The command is below it.
            view.named("Down")
            time.sleep(0.3)
            shot("3-command")
            view.named("Return")
            time.sleep(2)
            grid = shot(name)
            seen = different(reader, window(grid))
            check("the page grid opens", seen > 5000, f"{seen} dots differ, see 3-command.png and {name}.png")
            return grid

        click()
        before = organize("4-page-grid")

        drag = Drag(view, added)
        x, y = 300, 390
        drag.to(x, y)
        place = line(before, shot("5-over-the-grid"))
        check("a line shows where the files go", place is not None, "see 4-page-grid.png and 5-over-the-grid.png")
        if place is None:
            drag.drop()
            return
        start, top = place
        check("the line is beside the pointer", abs(start - x) <= STEP / 2 + 6, f"{start}, not {x}")
        # To the line in front of the first page, and then to the next one.
        for _ in range(4):
            if start - STEP < 10:
                break
            drag.to(start - STEP, y)
            now = line(before, shot("6-first-line"))
            if now is None or abs(now[0] - start) < 6:
                break
            start = now[0]
        for wide in (30, -30):
            drag.to(start + STEP + wide, y)
            now = line(before, shot("7-second-line"))
            check("the next line is one page on", now is not None and abs(now[0] - start - STEP) <= 4, f"{start} -> {now}")
        drag.drop()

        def second(picture):
            """The picture on the second page card, without its border, its box and its buttons."""
            scale = picture.width / SCREEN
            left = start + STEP + 22
            return picture.crop([int(v * scale) for v in (left, top + 40, left + 130, top + 170)])

        dropped = shot("8-dropped")
        check("the first drop puts another page on the second card", different(second(before), second(dropped)) > 20)
        # One Undo takes both files out again, so that only the next ones are in the saved file.
        click()
        view.press("z")
        time.sleep(1.5)
        undone = different(second(before), second(shot("8-undone")))
        check("one Undo brings the second page back", undone == 0, f"{undone} dots differ")
        drag = Drag(view, added)
        drag.to(start + STEP, y)
        drag.drop()
        shot("8-dropped-again")
        click()
        view.press("s")
        time.sleep(4)
        shot("9-saved")

        # The other file from the reader is in the tab beside it. It gets one page more as well.
        view.press("w")
        time.sleep(1.5)
        shot("10-other-tab")
        click()
        organize("11-other-grid")
        drag = Drag(view, added[:1])
        drag.to(start + STEP, y)
        drag.drop()
        shot("12-other-dropped")
        click()
        view.press("s")
        time.sleep(4)
        shot("13-other-saved")
    finally:
        process.kill()
        process.wait(20)

    saved = {f.stem.removesuffix("-edited"): words(app, f, out) for f in folder.glob("*-edited*.pdf")}
    print("note: the pages are", saved)
    check("both files dropped in the reader were open", sorted(saved) == ["first", "second"], str(sorted(saved)))
    both = [name for name, pages in saved.items() if len(pages) == 5]
    check("two files went in between the first two pages, once",
          len(both) == 1 and saved[both[0]] in (
              [f"{both[0]}1", *new, f"{both[0]}2", f"{both[0]}3"] for new in (["new", "arabic"], ["arabic", "new"])),
          str(saved))
    check("one file went in there in the other tab",
          any(pages == [f"{name}1", "new", f"{name}2", f"{name}3"] for name, pages in saved.items()), str(saved))


try:
    main()
except Exception as err:
    traceback.print_exc()
    failures.append("the check itself")
    tell(f"{type(err).__name__}: {err}")
if failures:
    sys.exit(f"{len(failures)} of the checks failed: " + "; ".join(failures))
