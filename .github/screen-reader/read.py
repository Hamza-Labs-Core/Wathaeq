# SPDX-License-Identifier: MPL-2.0
"""Read the packaged Wathaeq the way a screen reader does, on a GitHub runner.

  read.py <app> <start> <out folder> [NVDA folder]

<app> is the program, which also writes the text to compare with. <start> is what
a person opens: the Start menu shortcut on Windows, the program itself on macOS.
With an NVDA folder (Windows), NVDA reads the same pages and its speech is
compared too.

On Windows the window is read through UI Automation, on macOS through the
accessibility tree. Both walk from an element to the next one. Each page must be
followed by its lines, one element for each, in reading order.
"""
import ast
import json
import os
import re
import subprocess
import sys
import time
import unicodedata
from pathlib import Path

SAMPLES = Path(__file__).resolve().parents[2] / "docs" / "samples"

# What a person reads on the samples, from top to bottom. Written by hand, so a
# mistake in the text Wathaeq itself writes cannot hide one in what is read.
SEEN = {
    "en": [
        "Tern Hollow Audio", "Studio systems / Supply contracts", "Recording equipment agreement",
        "Supplier", "Buyer", "Foxglove Sound Rooms", "Delivery", "within 14 days of receiving the deposit.",
        "Equipment", "Unit price", "Ribbon microphone", "Eight-channel preamp", "Studio monitor pair",
        "Total including installation and testing", "Payment", "The balance is due after testing.",
        "Service", "The supplier will repair faults at no charge for two years.",
        "Supplier signature", "Buyer signature",
    ],
    "ar": [
        "مؤسسة مدار العينة", "عقد توريد أجهزة مختبرية", "المورد", "المشتري", "مركز روافد المجهر للأبحاث",
        "نطاق التوريد", "يلتزم المورد بتركيب الأجهزة التالية ومعايرتها في مختبر المشتري",
        "خلال عشرة أيام عمل من توقيع العقد.", "الصنف", "سعر الوحدة", "مجهر ضوئي ثنائي العدسة",
        "جهاز طرد مركزي", "ميزان تحليلي رقمي", "إجمالي العقد شامل التركيب والمعايرة", "الدفع",
        "الضمان", "توقيع المورد", "توقيع المشتري",
    ],
}
# The text comment on each sample. It is in the list of comments, so the page does not read it.
COMMENT = {"en": "Confirm studio access", "ar": "يرجى تأكيد موعد التركيب"}
# The title of each sample, which names the document for a screen reader.
TITLE = {"en": "Recording equipment agreement", "ar": "عقد توريد أجهزة مختبرية"}
LINK = "https://example.com/terms?a=1"
PAGE = re.compile(r"(?:Page|صفحة) (\d+)(.*)")
failures = []


def check(what, ok, detail=""):
    print(("ok    " if ok else "WRONG ") + what + (f": {detail}" if detail and not ok else ""), flush=True)
    if not ok:
        failures.append(what)


def plain(text):
    """Without vowel marks, whose order in a file differs from the order they are typed in."""
    text = "".join(c for c in unicodedata.normalize("NFKC", text) if not unicodedata.combining(c))
    return " ".join(text.split())


def missing_in_order(wanted, text):
    at = 0
    for part in wanted:
        found = text.find(part, at)
        if found < 0:
            return part
        at = found + len(part)
    return None


class Windows:
    PAGE, TEXT = 50006, 50020
    LINK, BUTTON, HEADING = 50005, 50000, 30173

    def __init__(self):
        import comtypes.client
        import ctypes

        self.user = ctypes.windll.user32
        # Real places on the screen, also where the display is scaled.
        self.user.SetProcessDPIAware()
        api = comtypes.client.GetModule("UIAutomationCore.dll")
        self.api = api
        self.uia = comtypes.client.CreateObject(
            "{ff48dba4-60ef-4201-aa87-54103eef594e}", interface=api.IUIAutomation
        )
        self.walker = self.uia.ControlViewWalker

    def start(self, start, lang, file):
        os.startfile(start, arguments=f'--lang={lang} "{file}"')

    def pids(self, app):
        out = subprocess.run(
            ["tasklist", "/fo", "csv", "/nh", "/fi", f"imagename eq {app.name}"],
            capture_output=True, text=True, errors="replace",
        ).stdout
        return {int(line.split('","')[1]) for line in out.splitlines() if line.startswith('"')}

    def window(self, app):
        pids = self.pids(app)
        child = self.walker.GetFirstChildElement(self.uia.GetRootElement())
        while child:
            if child.CurrentProcessId in pids and child.CurrentName:
                return child
            child = self.walker.GetNextSiblingElement(child)

    def walk(self, element, parent=-1, out=None):
        """Every element in the order a screen reader steps through them."""
        out = [] if out is None else out
        r = element.CurrentBoundingRectangle
        kind = element.CurrentControlType
        heading = element.GetCurrentPropertyValue(self.HEADING)
        out.append({
            "parent": parent, "kind": kind, "name": element.CurrentName or "",
            "page": kind == self.PAGE, "text": kind == self.TEXT, "link": kind == self.LINK,
            "heading": isinstance(heading, int) and 80051 <= heading <= 80059,
            "place": [r.left, r.top, r.right - r.left, r.bottom - r.top],
        })
        me = len(out) - 1
        child = self.walker.GetFirstChildElement(element)
        while child:
            self.walk(child, me, out)
            child = self.walker.GetNextSiblingElement(child)
        return out

    def at(self, x, y):
        from ctypes.wintypes import POINT

        return self.uia.ElementFromPoint(POINT(int(x), int(y))).CurrentName or ""

    def press(self, app, name):
        """Do what a screen reader does to follow a link or press a button."""
        element = self.named(self.window(app), name)
        pattern = element.GetCurrentPattern(10000)
        pattern.QueryInterface(self.api.IUIAutomationInvokePattern).Invoke()

    def named(self, element, name):
        if (element.CurrentName or "") == name:
            return element
        child = self.walker.GetFirstChildElement(element)
        while child:
            found = self.named(child, name)
            if found:
                return found
            child = self.walker.GetNextSiblingElement(child)
        return None

    def has_keyboard(self):
        return self.uia.GetFocusedElement().CurrentName or ""

    def focus(self, app):
        window = self.window(app)
        self.user.SetForegroundWindow(window.CurrentNativeWindowHandle)
        window.SetFocus()
        time.sleep(0.5)

    def in_front(self, app):
        """Wait until the window has the keyboard."""
        for _ in range(20):
            if self.user.GetForegroundWindow() == self.window(app).CurrentNativeWindowHandle:
                return True
            time.sleep(0.25)
        return False

    def keys(self, *codes):
        """Press the keys together. All of those used here are on the extended part."""
        for code in codes:
            self.user.keybd_event(code, 0, 0 if code == 0x10 else 1, 0)
        for code in reversed(codes):
            self.user.keybd_event(code, 0, 2 if code == 0x10 else 3, 0)

    def page_down(self, app):
        self.focus(app)
        self.keys(0x22)

    def close(self, app):
        window = self.window(app)
        if window:
            self.user.PostMessageW(window.CurrentNativeWindowHandle, 0x10, 0, 0)
        for _ in range(20):
            if not self.pids(app):
                return
            time.sleep(0.5)
        check("the app closes", False)
        subprocess.run(["taskkill", "/f", "/im", app.name])


class Mac:
    def __init__(self):
        import ApplicationServices as api

        self.api = api
        self.process = None
        check("the runner may read other apps", api.AXIsProcessTrusted())

    def start(self, start, lang, file):
        self.process = subprocess.Popen([str(start), f"--lang={lang}", str(file)])

    def get(self, element, name):
        error, value = self.api.AXUIElementCopyAttributeValue(element, name, None)
        return None if error else value

    def window(self, app):
        windows = self.get(self.api.AXUIElementCreateApplication(self.process.pid), "AXWindows")
        return windows[0] if windows else None

    def size(self, element, name, kind, fields):
        value = self.get(element, name)
        if value is None:
            return [0, 0]
        ok, value = self.api.AXValueGetValue(value, kind, None)
        return [getattr(value, f) for f in fields] if ok else [0, 0]

    def walk(self, element, parent=-1, out=None):
        out = [] if out is None else out
        role = self.get(element, "AXRole") or ""
        said = [self.get(element, a) for a in ("AXValue", "AXDescription", "AXTitle")]
        said = [s for s in said if isinstance(s, str) and s]
        out.append({
            "parent": parent, "kind": str(role), "name": str(said[0]) if said else "",
            "page": role == "AXImage", "text": role == "AXStaticText",
            "link": role == "AXLink", "heading": role == "AXHeading",
            "place": self.size(element, "AXPosition", self.api.kAXValueCGPointType, "xy")
            + self.size(element, "AXSize", self.api.kAXValueCGSizeType, ("width", "height")),
        })
        me = len(out) - 1
        for child in self.get(element, "AXChildren") or []:
            self.walk(child, me, out)
        return out

    def at(self, x, y):
        app = self.api.AXUIElementCreateApplication(self.process.pid)
        error, found = self.api.AXUIElementCopyElementAtPosition(app, x, y, None)
        return "" if error or found is None else str(self.get(found, "AXValue") or "")

    def press(self, app, name):
        self.api.AXUIElementPerformAction(self.named(self.window(app), name), "AXPress")

    def named(self, element, name):
        if name in [self.get(element, a) for a in ("AXValue", "AXDescription", "AXTitle")]:
            return element
        for child in self.get(element, "AXChildren") or []:
            found = self.named(child, name)
            if found:
                return found
        return None

    def has_keyboard(self):
        app = self.api.AXUIElementCreateApplication(self.process.pid)
        element = self.get(app, "AXFocusedUIElement")
        said = [self.get(element, a) for a in ("AXTitle", "AXDescription", "AXValue")] if element else []
        return next((str(s) for s in said if s), "")

    def page_down(self, app):
        for down in (True, False):
            event = self.api.CGEventCreateKeyboardEvent(None, 121, down)
            self.api.CGEventPostToPid(self.process.pid, event)

    def close(self, app):
        self.process.terminate()
        self.process.wait(20)


def pages(elements):
    """The lines that follow each page: number -> (rest of its name, its place in the list, lines)."""
    out, now = {}, None
    for n, e in enumerate(elements):
        page = PAGE.fullmatch(e["name"]) if e["page"] else None
        if page:
            now = (page[2], n, [])
            out[int(page[1])] = now
        elif now and e["text"] and e["parent"] == elements[now[1]]["parent"]:
            now[2].append(e)
        else:
            now = None
    return out


def wait(view, app, page, seconds=40):
    """Read the window until the lines of `page` are there."""
    end = time.time() + seconds
    elements = []
    while time.time() < end:
        try:
            window = view.window(app)
            elements = view.walk(window) if window else []
        except Exception as err:  # The window changed while it was read.
            print("again:", err)
        if pages(elements).get(page, ("", 0, []))[2]:
            # Once more, so that everything is from one moment.
            time.sleep(1)
            return view.walk(view.window(app))
        time.sleep(1)
    return elements


def with_link(file):
    """A page with one link and one line."""
    def stream(content):
        return f"<< /Length {len(content)} >>\nstream\n{content}\nendstream"

    objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 500] /Contents 4 0 R "
        "/Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R] >>",
        stream("BT /F1 14 Tf 30 450 Td (Read the terms) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        f"<< /Type /Annot /Subtype /Link /Rect [30 440 200 470] /A << /S /URI /URI ({LINK}) >> >>",
    ]
    out, places = "%PDF-1.7\n", []
    for n, content in enumerate(objects, 1):
        places.append(len(out))
        out += f"{n} 0 obj\n{content}\nendobj\n"
    table = len(out)
    out += f"xref\n0 {len(places) + 1}\n0000000000 65535 f \n"
    out += "".join(f"{p:010} 00000 n \n" for p in places)
    out += f"trailer\n<< /Size {len(places) + 1} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n"
    file.write_text(out, "ascii", newline="\n")


def follow(view, app, file):
    """A link has a name, and following it asks first, with the exact address."""
    name = "Link: Read the terms, example.com"
    view.start(START, "en", file)
    elements = wait(view, app, 1)
    try:
        said = [e["name"] for e in elements]
        check("Link: it is offered with its words and where it leads", name in said, str([s for s in said if "ink" in s]))
        if name in said:
            view.press(app, name)
            time.sleep(1)
            said = [e["name"] for e in view.walk(view.window(app))]
            check("Link: the question shows the exact address", any(LINK in s for s in said))
            keyboard = view.has_keyboard()
            check("Link: the question has the keyboard", keyboard == "Open", keyboard)
    finally:
        view.close(app)


def starts_on_document(view, app, name, title):
    """A screen reader starts where the keyboard is: on the document, not on the window (#219)."""
    view.focus(app)
    window = view.window(app).CurrentName or ""
    for _ in range(20):
        keyboard = view.has_keyboard()
        if keyboard == title:
            break
        time.sleep(0.25)
    print(f"{name}: the window is {window!r}, the keyboard is on {keyboard!r}")
    check(f"{name}: the keyboard is on the document and not on the window",
          keyboard == title != window, keyboard)


def written(app, file, out):
    text = out / (file.stem + ".txt")
    subprocess.run([str(app), "export-text", "-o", str(text), str(file)], check=True, timeout=60)
    lines = text.read_text("utf-8-sig").replace("\f", "\n").split("\n")
    # The comment can share a row with a line of the page.
    for comment in COMMENT.values():
        lines = [line.replace(comment, "") for line in lines]
    return [line.strip() for line in lines if line.strip()]


def compare(name, lang, elements, page, wanted, view):
    found = pages(elements)
    rest, _, lines = found.get(page, ("", 0, []))
    read = [e["name"] for e in lines]
    print(f"--- {name}: page {page}, {len(read)} lines")
    for line in read:
        print("   ", line)
    check(f"{name}: the page is there, by its number alone", page in found and not rest, str(list(found)))
    check(f"{name}: each line of the text is one element, in order", read == wanted, json.dumps(wanted, ensure_ascii=False))
    lost = missing_in_order([plain(s) for s in SEEN[lang]], plain(" ".join(read)))
    check(f"{name}: reads as on the page", lost is None, f"not found in order: {lost}")
    check(f"{name}: every line has a place", all(e["place"][2] > 0 and e["place"][3] > 0 for e in lines))
    under = [view.at(e["place"][0] + e["place"][2] / 2, e["place"][1] + e["place"][3] / 2) for e in lines]
    same = sum(a == b for a, b in zip(under, read))
    print(f"note: {same} of {len(read)} lines are also found by pointing at them")
    for a, b in zip(under, read):
        if a != b:
            print(f"      {b!r} is under {a!r}")
    print(f"note: {sum(e['heading'] for e in lines)} lines are headings")
    return lines


def spoken(log):
    """What NVDA said, one string for each time it spoke."""
    out = []
    for line in log.read_text("utf-8", errors="replace").splitlines():
        if line.startswith("Speaking ["):
            words = re.findall(r"'(?:[^'\\]|\\.)*'|\"(?:[^\"\\]|\\.)*\"", line)
            out.append(" ".join(ast.literal_eval(w) for w in words))
    return out


def said_since(log, before, seconds=5):
    """What NVDA says after its first `before` sentences, once it says something."""
    end = time.time() + seconds
    while time.time() < end and len(spoken(log)) <= before:
        time.sleep(0.2)
    time.sleep(0.5)
    return spoken(log)[before:]


def on_page(said, lines):
    """Whether NVDA is on the page itself or on one of its lines."""
    text = plain(" ".join(said))
    return bool(PAGE.search(text)) or any(plain(e["name"]) in text for e in lines)


def nvda(view, app, folder, out, name, lang, lines):
    """Step through the lines with NVDA's own keys and compare what it says."""
    log = out / f"nvda-{name}.log"
    exe = folder / "nvda.exe"
    process = subprocess.Popen([str(exe), "--log-level=12", f"--log-file={log}"])
    try:
        time.sleep(12)
        insert, shift, left, right = 0x2D, 0x10, 0x25, 0x27
        # NVDA sometimes finds only the window under the pointer. From there its keys go
        # through the taskbar and never reach the page, so that says nothing about the page.
        # Only this start is tried again, once. What is read after it counts the first time.
        for again in (False, True):
            view.focus(app)
            if not view.in_front(app):
                print(f"note: {name}: the window is not in front", flush=True)
            # Where the first line is now.
            place = pages(view.walk(view.window(app)))[1][2][0]["place"]
            view.user.SetCursorPos(int(place[0] + place[2] / 2), int(place[1] + place[3] / 2))
            time.sleep(1)
            before = len(spoken(log))
            view.keys(insert, shift, ord("N"))
            found = said_since(log, before + 1)
            if on_page(found, lines):
                break
            print(f"note: {name}: NVDA did not start on the page, but on {found}", flush=True)
            if not again:
                print(f"::warning::{name}: NVDA did not start on the page. Trying once more.", flush=True)
        else:
            check(f"{name}: NVDA starts on the page", False, str(found))
        # Under the pointer NVDA can pick a line nearby, so go back to before the page first.
        back = len(lines) + 1
        for key in [left] * back + [right] * (back + len(lines)):
            view.keys(insert, shift, key)
            time.sleep(0.4)
        time.sleep(1)
        said = spoken(log)[before:]
    finally:
        subprocess.run([str(exe), "-q"], timeout=30)
        try:
            process.wait(20)
        except subprocess.TimeoutExpired:
            process.kill()
    print(f"--- {name}: NVDA said")
    for s in said:
        print("   ", s)
    # Forward from the page itself. Its last mention is where the way back turned.
    page = next((n for n in reversed(range(len(said))) if PAGE.search(said[n])), None)
    check(f"{name}: NVDA says the page", page is not None)
    said = said[page or 0:]
    lost = missing_in_order([plain(e["name"]) for e in lines], plain(" ".join(said)))
    check(f"{name}: NVDA says every line in order", lost is None, f"not said in order: {lost}")


def main():
    global START
    app, start, out = (Path(arg).resolve() for arg in sys.argv[1:4])
    START = start
    reader = Path(sys.argv[4]).resolve() if len(sys.argv) > 4 else None
    out.mkdir(parents=True, exist_ok=True)
    view = Windows() if os.name == "nt" else Mac()
    files = {lang: SAMPLES / f"agreement-{lang}.pdf" for lang in ("en", "ar")}
    wanted = {lang: written(app, file, out) for lang, file in files.items()}
    both = out / "both.pdf"
    subprocess.run([str(app), "merge", "-o", str(both), str(files["en"]), str(files["ar"])], check=True, timeout=60)

    for name, lang, file in (("English", "en", files["en"]), ("Arabic", "ar", files["ar"]), ("Two pages", "en", both)):
        view.start(start, lang, file)
        elements = wait(view, app, 1)
        first = "ar" if lang == "ar" else "en"
        try:
            lines = compare(name, first, elements, 1, wanted[first], view)
            if os.name == "nt" and file != both:
                starts_on_document(view, app, name, TITLE[lang])
            if file == both:
                for _ in range(3):
                    view.page_down(app)
                    elements = wait(view, app, 2, 8)
                    if pages(elements).get(2, ("", 0, []))[2]:
                        break
                compare(name, "ar", elements, 2, wanted["ar"], view)
            elif reader and lines:
                nvda(view, app, reader, out, name, lang, lines)
        finally:
            (out / f"{name}.json").write_text(json.dumps(elements, ensure_ascii=False, indent=1), "utf-8")
            view.close(app)
    link = out / "link.pdf"
    with_link(link)
    follow(view, app, link)

    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write("Everything read as expected.\n" if not failures else "".join(f"- {x}\n" for x in failures))
    sys.exit(bool(failures))


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    main()
