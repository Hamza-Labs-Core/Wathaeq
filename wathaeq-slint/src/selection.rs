// SPDX-License-Identifier: MPL-2.0
//! Selected text, on one page or over several, and copying it.

use super::{Session, TextClipboard, ViewerWindow};
use slint::{ComponentHandle, Model};
use std::cell::{Cell, RefCell};
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use wathaeq_core::Document;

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
    /// to stop.
    fn text(&self, doc: &Document, go_on: impl Fn() -> bool) -> Option<String> {
        let mut out = String::new();
        for page in self.pages() {
            if !go_on() {
                return None;
            }
            let Ok(text) = doc.page_text(page) else {
                continue;
            };
            let Some(range) = self.on(page, text.text.len()) else {
                continue;
            };
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(text.slice(range));
        }
        Some(out)
    }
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

fn copied(win: &ViewerWindow, clipboard: &TextClipboard, pages: usize, text: String) {
    if text.is_empty() {
        return;
    }
    clipboard.put(win, text);
    if pages > 1 {
        say(
            win,
            &format!("Copied the text of {pages} pages."),
            &format!("نُسخ النص. عدد الصفحات: {pages}."),
        );
    }
}

/// Wire selecting and copying text in `win` to its session.
pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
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

    let clipboard = Rc::new(TextClipboard::default());
    // What was read for the copy that was asked for last.
    let read: Arc<Mutex<Option<(u64, String)>>> = Arc::default();
    let latest = Arc::new(AtomicU64::new(0));
    let waiting = Rc::new(Cell::new(0usize));
    let (weak, put) = (win.as_weak(), Rc::clone(&clipboard));
    let (slot, newest, pages) = (Arc::clone(&read), Arc::clone(&latest), Rc::clone(&waiting));
    win.on_text_read(move || {
        let text = slot.lock().ok().and_then(|mut slot| slot.take());
        if let (Some(win), Some((n, text))) = (weak.upgrade(), text) {
            if n == newest.load(Ordering::SeqCst) {
                win.set_status("".into());
                copied(&win, &put, pages.get(), text);
            }
        }
    });
    let (weak, s) = (win.as_weak(), Rc::clone(state));
    win.on_copy(move || {
        let Some(win) = weak.upgrade() else { return };
        let (doc, span) = {
            let s = s.borrow();
            let Some(span) = s.selection else { return };
            (Arc::clone(&s.doc), span)
        };
        // A copy that is still being read is no longer wanted.
        let n = latest.fetch_add(1, Ordering::SeqCst) + 1;
        let pages = span.pages().count();
        if pages > AT_ONCE {
            say(&win, "Copying the text…", "جارٍ نسخ النص…");
            waiting.set(pages);
            let (slot, newest, weak) = (Arc::clone(&read), Arc::clone(&latest), win.as_weak());
            let doc = Arc::clone(&doc);
            let spawned = std::thread::Builder::new()
                .name("wathaeq-copy".into())
                .spawn(move || {
                    let wanted = || newest.load(Ordering::SeqCst) == n;
                    let Some(text) = span.text(&doc, wanted) else {
                        return;
                    };
                    if let Ok(mut slot) = slot.lock() {
                        *slot = Some((n, text));
                    }
                    let _ = weak.upgrade_in_event_loop(|win| win.invoke_text_read());
                });
            if spawned.is_ok() {
                return;
            }
        }
        if let Some(text) = span.text(&doc, || true) {
            copied(&win, &clipboard, pages, text);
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
