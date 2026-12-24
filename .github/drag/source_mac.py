# SPDX-License-Identifier: MPL-2.0
"""A small window to drag files from, through the drag and drop of macOS.

  source_mac.py <x> <y> <file>...
"""
import sys

import objc
from AppKit import (
    NSApplication, NSBackingStoreBuffered, NSColor, NSDraggingItem, NSDragOperationCopy,
    NSFloatingWindowLevel, NSScreen, NSView, NSWindow,
)
from Foundation import NSURL, NSMakeRect, NSTimer


class Source(NSView):
    dragged = False

    def acceptsFirstMouse_(self, _event):
        return True

    def mouseDown_(self, _event):
        self.dragged = False

    def mouseDragged_(self, event):
        if self.dragged:
            return
        self.dragged = True
        items = []
        for path in sys.argv[3:]:
            item = NSDraggingItem.alloc().initWithPasteboardWriter_(NSURL.fileURLWithPath_(path))
            item.setDraggingFrame_contents_(NSMakeRect(0, 0, 16, 16), None)
            items.append(item)
        self.beginDraggingSessionWithItems_event_source_(items, event, self)
        print("started", flush=True)

    @objc.typedSelector(b"Q@:@q")
    def draggingSession_sourceOperationMaskForDraggingContext_(self, _session, _context):
        return NSDragOperationCopy

    @objc.typedSelector(b"v@:@{CGPoint=dd}Q")
    def draggingSession_endedAtPoint_operation_(self, _session, _point, operation):
        print("done:", operation, flush=True)


app = NSApplication.sharedApplication()
app.setActivationPolicy_(1)
x, y = int(sys.argv[1]), int(sys.argv[2])
top = NSScreen.screens()[0].frame().size.height
frame = NSMakeRect(x, top - y - 100, 100, 100)
window = NSWindow.alloc().initWithContentRect_styleMask_backing_defer_(frame, 0, NSBackingStoreBuffered, False)
window.setLevel_(NSFloatingWindowLevel)
window.setBackgroundColor_(NSColor.greenColor())
window.setContentView_(Source.alloc().initWithFrame_(NSMakeRect(0, 0, 100, 100)))
window.orderFrontRegardless()
NSTimer.scheduledTimerWithTimeInterval_repeats_block_(1, False, lambda _t: print("ready", flush=True))
app.run()
