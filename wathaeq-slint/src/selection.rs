// SPDX-License-Identifier: MPL-2.0
//! Selected text, on one page or over several, and copying it.

use super::{Session, TextClipboard, ViewerWindow};
use slint::{ComponentHandle, Model};
use std::cell::{Cell, RefCell};
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use wathaeq_core::{text::PageText, Document, PageInfo};

/// Most pages whose selected text can be marked at once.
pub(crate) const MOST_PAGES: usize = 100;
/// Most pages whose text is read while the window waits.
const AT_ONCE: usize = 4;

/// Text from one place to a later one, each a page and a byte in its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) from: (usize, usize),
    pub(crate) to: (usize, usize),
}

impl Span {
    pub(crate) fn pages(&self) -> RangeInclusive<usize> {
        self.from.0..=self.to.0
    }

    /// The selected part of a page whose text has `len` bytes.
    pub(crate) fn on(&self, page: usize, len: usize) -> Option<Range<usize>> {
        if !self.pages().contains(&page) {
            return None;
        }
        let start = if page == self.from.0 { self.from.1 } else { 0 };
        let end = if page == self.to.0 { self.to.1 } else { len };
        let range = start.min(len)..end.min(len);
        (!range.is_empty()).then_some(range)
    }

    /// How a page looks: not selected, or from and up to where.
    fn look(this: Option<Self>, page: usize) -> Option<(usize, usize)> {
        let range = this?.on(page, usize::MAX)?;
        Some((range.start, range.end))
    }

    /// The text of the pages in order, each page on lines of its own. `None` when `go_on` said
    /// to stop. With it, whether some text of these pages could not be read.
    pub(crate) fn text(&self, doc: &Document, go_on: impl Fn() -> bool) -> Option<(String, bool)> {
        let (mut out, mut unread) = (String::new(), false);
        for page in self.pages() {
            if !go_on() {
                return None;
            }
            let Ok(text) = doc.page_text(page) else {
                unread = true;
                continue;
            };
            unread |= text.unknown_letters || text.truncated;
            let mut first = true;
            for range in self.shown(doc, page, text) {
                if std::mem::take(&mut first) && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(text.slice(range));
            }
        }
        Some((out, unread))
    }

    /// The selected parts of a page, without letters that lie beside the part that is shown.
    pub(crate) fn shown(&self, doc: &Document, page: usize, text: &PageText) -> Vec<Range<usize>> {
        match (self.on(page, text.text.len()), doc.page_info(page)) {
            (Some(range), Ok(info)) => on_paper(text, info, range),
            _ => Vec::new(),
        }
    }
}

/// Whether nothing of `r` is on the part of the page that is shown.
pub(crate) fn off_page(info: PageInfo, r: &wathaeq_core::Rect) -> bool {
    r.x >= info.width || r.y >= info.height || r.x + r.w <= 0.0 || r.y + r.h <= 0.0
}

/// `range` without the letters that a cropped page hides, and without the lines they were on.
pub(crate) fn on_paper(text: &PageText, info: PageInfo, range: Range<usize>) -> Vec<Range<usize>> {
    let hidden = |r: &wathaeq_core::Rect| off_page(info, r);
    let bytes = text.text.as_bytes();
    let mut out = Vec::new();
    let mut from = range.start;
    let mut glyphs = text.glyphs.iter().peekable();
    while let Some(glyph) = glyphs.next() {
        if glyph.byte_end <= range.start || !hidden(&glyph.rect) {
            continue;
        }
        if glyph.byte_start >= range.end {
            break;
        }
        let start = glyph.byte_start.max(from);
        let mut end = glyph.byte_end;
        while let Some(next) = glyphs.next_if(|g| hidden(&g.rect)) {
            end = next.byte_end;
        }
        // Only the break before a hidden line stays.
        let begins = start == 0 || bytes.get(start - 1) == Some(&b'\n');
        let mut start = start;
        if begins && bytes.get(end) == Some(&b'\n') {
            end += 1;
        } else if begins && end >= range.end && start > from {
            start -= 1;
        }
        if from < start {
            out.push(from..start);
        }
        from = end.min(range.end).max(from);
    }
    if from < range.end {
        out.push(from..range.end);
    }
    // Breaks and spaces have no place of their own.
    if out.iter().all(|r| text.slice(r.clone()).trim().is_empty()) {
        out.clear();
    }
    out
}

/// The number of a copy, its text, and whether some text of its pages could not be read.
type Read = (u64, (String, bool));

/// Copying in one window. A long text is read beside it, and arrives also when another file of
/// the window is showing by then.
#[derive(Default)]
pub(crate) struct Copying {
    clipboard: TextClipboard,
    /// What was read, and for which copy.
    read: Arc<Mutex<Option<Read>>>,
    /// The copy that was asked for last. Only that one is still wanted.
    latest: Arc<AtomicU64>,
    /// How many pages are being read now, or 0.
    pages: Cell<usize>,
}

impl Session {
    pub(crate) fn is_whole_page(&self, page: usize) -> bool {
        self.selection
            .filter(|s| s.from == (page, 0) && s.to.0 == page)
            .is_some_and(|s| {
                self.doc
                    .page_text(page)
                    .is_ok_and(|text| s.to.1 >= text.text.len())
            })
    }

    /// Whether a page shows any text.
    pub(crate) fn has_text(&self, page: usize) -> bool {
        let all = Span {
            from: (page, 0),
            to: (page, usize::MAX),
        };
        self.doc
            .page_text(page)
            .is_ok_and(|text| !all.shown(&self.doc, page, text).is_empty())
    }

    /// Select the text of every page. No page is read for it.
    pub fn select_document(&mut self) {
        let Some(last) = self.doc.page_count().checked_sub(1) else {
            return;
        };
        self.selection_anchor = Some((0, 0));
        self.selection = Some(Span {
            from: (0, 0),
            to: (last, usize::MAX),
        });
    }

    /// The selected text, if any, in reading order from the first page to the last.
    pub fn selected_text(&self) -> Option<String> {
        self.selection?
            .text(&self.doc, || true)
            .map(|(text, _)| text)
            .filter(|text| !text.is_empty())
    }

    /// The page at a point in pixels from the top left of `page`, and the same point there in
    /// points. The pages lie as the window lays them out: rows with `gap` between them, each
    /// page in the middle of its half.
    fn page_near(
        &self,
        page: usize,
        (x, y): (f32, f32),
        scale: f32,
        gap: f32,
        on_right: impl Fn(usize) -> bool,
    ) -> Option<(usize, f32, f32)> {
        let pages = self.page_metrics();
        pages.get(page)?;
        let top = |p: usize| Some(pages.get(p)?.offset * scale + self.rows.of(p) as f32 * gap);
        let y = top(page)? + y;
        // The first page of the last row that begins above the point.
        let row = (0..pages.len())
            .take_while(|p| top(*p).is_some_and(|t| t - gap / 2.0 <= y))
            .last()
            .unwrap_or(0);
        let row = self.rows.of(row);
        let first = (0..pages.len()).find(|p| self.rows.of(*p) == row)?;
        let second = Some(first + 1).filter(|p| *p < pages.len() && self.rows.of(*p) == row);
        // Where a page begins, from the middle of its row.
        let left = |p: usize| {
            let wide = pages[p].w * scale;
            match (self.rows.two, on_right(p)) {
                (false, _) => -wide / 2.0,
                (true, true) => 0.0,
                (true, false) => -wide,
            }
        };
        let x = left(page) + x;
        let target = match second {
            Some(second) if on_right(second) == (x >= 0.0) => second,
            _ => first,
        };
        Some((
            target,
            (x - left(target)) / scale,
            (y - top(target)?) / scale,
        ))
    }
}

/// Draw the pages again whose part of the selection changed.
pub(crate) fn redraw(win: &ViewerWindow, old: Option<Span>, new: Option<Span>) {
    if old == new {
        return;
    }
    let shown = win.get_marks();
    let spans = || old.iter().chain(new.iter());
    let (Some(first), Some(last)) = (
        spans().map(|s| s.from.0).min(),
        spans().map(|s| s.to.0).max(),
    ) else {
        return;
    };
    for page in first..=last.min(shown.row_count().saturating_sub(1)) {
        if Span::look(old, page) != Span::look(new, page) {
            if let Some(v) = shown.row_data(page) {
                shown.set_row_data(page, v.wrapping_add(1));
            }
        }
    }
}

/// Change the selection, and show it.
fn change(
    win: &slint::Weak<ViewerWindow>,
    state: &RefCell<Session>,
    act: impl FnOnce(&mut Session),
) {
    let (old, new) = {
        let mut s = state.borrow_mut();
        let old = s.selection;
        act(&mut s);
        (old, s.selection)
    };
    if let Some(win) = win.upgrade() {
        redraw(&win, old, new);
    }
}

fn say(win: &ViewerWindow, en: &str, ar: &str) {
    win.set_status(if win.get_rtl() { ar } else { en }.into());
}

/// Said after a copy from one page, which has no message of its own.
const UNREAD: [&str; 2] = [
    "Some text on this page could not be read.",
    "تعذّرت قراءة بعض النص في هذه الصفحة.",
];

fn copied(
    win: &ViewerWindow,
    clipboard: &TextClipboard,
    pages: usize,
    (text, unread): (String, bool),
) {
    let any = !text.is_empty();
    if any {
        clipboard.put(win, text);
    }
    if pages > 1 && any {
        let (en, ar) = if unread {
            (" Some of their text could not be read.", " وتعذّرت قراءة بعض نصها.")
        } else {
            ("", "")
        };
        say(
            win,
            &format!("Copied the text of {pages} pages.{en}"),
            &format!("نُسخ النص. عدد الصفحات: {pages}.{ar}"),
        );
    } else if unread && pages > 1 {
        say(
            win,
            "Some text on these pages could not be read.",
            "تعذّرت قراءة بعض النص في هذه الصفحات.",
        );
    } else if unread {
        say(win, UNREAD[0], UNREAD[1]);
    } else if UNREAD.contains(&win.get_status().as_str()) {
        win.set_status("".into());
    }
}

/// Wire selecting and copying text in `win` to its session.
pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>, copying: &Rc<Copying>) {
    let (weak, s) = (win.as_weak(), Rc::clone(state));
    win.on_select(move |page, x, y, extend| {
        change(&weak, &s, |s| {
            s.select(page.max(0) as usize, x, y, extend);
        });
    });
    let (weak, s) = (win.as_weak(), Rc::clone(state));
    win.on_select_far(move |page, x, y, scale, gap| {
        let Some(win) = weak.upgrade() else { return };
        let layout = win.global::<super::PageLayout>();
        let page = page.max(0) as usize;
        // One page at a time shows no other page to drag to.
        let alone = win.get_single_page_mode();
        change(&weak, &s, |s| {
            let near = s.page_near(page, (x, y), scale.max(0.01), gap, |p| {
                layout.invoke_on_right(p as i32)
            });
            match near.filter(|(p, ..)| !alone || s.rows.of(*p) == s.rows.of(page)) {
                Some((p, x, y)) => s.select(p, x, y, true),
                None => s.select(page, x / scale, y / scale, true),
            }
        });
    });
    let (weak, s) = (win.as_weak(), Rc::clone(state));
    win.on_select_all(move |page| {
        change(&weak, &s, |s| s.select_all(page.max(0) as usize));
        let (Some(win), s) = (weak.upgrade(), s.borrow()) else {
            return;
        };
        let pages = s.doc.page_count();
        if pages < 2 || s.selection.is_none() {
            return;
        }
        if s.selection.is_some_and(|s| s.from.0 != s.to.0) {
            say(
                &win,
                &format!("Selected the text of all {pages} pages."),
                &format!("حُدد نص كل الصفحات. عددها: {pages}."),
            );
        } else {
            say(
                &win,
                "Selected the text of this page. Select all again for every page.",
                "حُدد نص هذه الصفحة. كرر تحديد الكل لتحديد كل الصفحات.",
            );
        }
    });
    let (weak, s) = (win.as_weak(), Rc::clone(state));
    win.on_select_document(move || change(&weak, &s, Session::select_document));

    let (weak, window) = (win.as_weak(), Rc::clone(copying));
    win.on_text_read(move || {
        let read = window.read.lock().ok().and_then(|mut slot| slot.take());
        if let (Some(win), Some((n, text))) = (weak.upgrade(), read) {
            if n == window.latest.load(Ordering::SeqCst) {
                win.set_status("".into());
                copied(&win, &window.clipboard, window.pages.take(), text);
            }
        }
    });
    let (weak, s, copying) = (win.as_weak(), Rc::clone(state), Rc::clone(copying));
    win.on_copy(move || {
        let Some(win) = weak.upgrade() else { return };
        let (doc, span) = {
            let s = s.borrow();
            let Some(span) = s.selection else { return };
            (Arc::clone(&s.doc), span)
        };
        // A copy that is still being read is no longer wanted.
        let n = copying.latest.fetch_add(1, Ordering::SeqCst) + 1;
        if copying.pages.take() > 0 {
            win.set_status("".into());
        }
        let pages = span.pages().count();
        if pages > AT_ONCE {
            let (slot, newest) = (Arc::clone(&copying.read), Arc::clone(&copying.latest));
            let (weak, doc) = (win.as_weak(), Arc::clone(&doc));
            let spawned = std::thread::Builder::new()
                .name("wathaeq-copy".into())
                .spawn(move || {
                    let wanted = || newest.load(Ordering::SeqCst) == n;
                    let Some(text) = span.text(&doc, wanted) else {
                        return;
                    };
                    if let Ok(mut slot) = slot.lock() {
                        // A later copy can have been read already.
                        if slot.as_ref().is_none_or(|(other, _)| *other < n) {
                            *slot = Some((n, text));
                        }
                    }
                    let _ = weak.upgrade_in_event_loop(|win| win.invoke_text_read());
                });
            if spawned.is_ok() {
                copying.pages.set(pages);
                say(&win, "Copying the text…", "جارٍ نسخ النص…");
                return;
            }
        }
        if let Some(text) = span.text(&doc, || true) {
            copied(&win, &copying.clipboard, pages, text);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_span_takes_the_right_part_of_each_page() {
        let span = Span {
            from: (2, 5),
            to: (4, 3),
        };
        assert_eq!(span.on(1, 9), None);
        assert_eq!(span.on(2, 9), Some(5..9));
        assert_eq!(span.on(3, 9), Some(0..9));
        assert_eq!(span.on(4, 9), Some(0..3));
        assert_eq!(span.on(5, 9), None);
        // Nothing of a page without text, or that ends before the selection begins.
        assert_eq!(span.on(3, 0), None);
        assert_eq!(span.on(2, 5), None);
        assert_eq!(Span::look(Some(span), 3), Some((0, usize::MAX)));
        assert_eq!(Span::look(None, 3), None);
    }
}
