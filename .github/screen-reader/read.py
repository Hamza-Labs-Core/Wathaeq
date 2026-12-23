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
        "مؤسسة مدار العينة", "عقد توريد أجهزة مخبرية", "المورد", "المشتري", "مركز روافد المجهر للأبحاث",
        "نطاق التوريد", "يلتزم المورد بتركيب الأجهزة التالية ومعايرتها في مختبر المشتري",
        "خلال عشرة أيام عمل من توقيع العقد.", "الصنف", "سعر الوحدة", "مجهر ضوئي ثنائي العدسة",
        "جهاز طرد مركزي", "ميزان تحليلي رقمي", "إجمالي العقد شامل التركيب والمعايرة", "الدفع",
        "الضمان", "توقيع المورد", "توقيع المشتري",
    ],
}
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
    LINK, HEADING = 50005, 30173

    def __init__(self):
        import comtypes.client
        import ctypes

        self.user = ctypes.windll.user32
        # Real places on the screen, also where the display is scaled.
        self.user.SetProcessDPIAware()
        api = comtypes.client.GetModule("UIAutomationCore.dll")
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

    def focus(self, app):
        window = self.window(app)
        self.user.SetForegroundWindow(window.CurrentNativeWindowHandle)
        window.SetFocus()
        time.sleep(0.5)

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


def written(app, file, out):
    text = out / (file.stem + ".txt")
    subprocess.run([str(app), "export-text", "-o", str(text), str(file)], check=True, timeout=60)
    lines = text.read_text("utf-8-sig").replace("\f", "\n").split("\n")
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
    print(f"note: headings {sum(e['heading'] for e in lines)}, links {sum(e['link'] for e in elements)}")
    return lines


def spoken(log):
    """What NVDA said, one string for each time it spoke."""
    out = []
    for line in log.read_text("utf-8", errors="replace").splitlines():
        if line.startswith("Speaking ["):
            words = re.findall(r"'(?:[^'\\]|\\.)*'|\"(?:[^\"\\]|\\.)*\"", line)
            out.append(" ".join(ast.literal_eval(w) for w in words))
    return out


def nvda(view, app, folder, out, name, lang, lines):
    """Step through the lines with NVDA's own keys and compare what it says."""
    log = out / f"nvda-{name}.log"
    exe = folder / "nvda.exe"
    process = subprocess.Popen([str(exe), "--log-level=12", f"--log-file={log}"])
    try:
        time.sleep(12)
        view.focus(app)
        place = lines[0]["place"]
        view.user.SetCursorPos(int(place[0] + place[2] / 2), int(place[1] + place[3] / 2))
        time.sleep(1)
        before = len(spoken(log))
        insert, shift, right = 0x2D, 0x10, 0x27
        view.keys(insert, shift, ord("N"))
        time.sleep(1)
        for _ in lines[1:]:
            view.keys(insert, shift, right)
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
    lost = missing_in_order([plain(e["name"]) for e in lines], plain(" ".join(said)))
    check(f"{name}: NVDA says every line in order", lost is None, f"not said in order: {lost}")


def main():
    app, start, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), Path(sys.argv[3]).resolve()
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
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write("Everything read as expected.\n" if not failures else "".join(f"- {x}\n" for x in failures))
    sys.exit(bool(failures))


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    main()
