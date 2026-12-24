// SPDX-License-Identifier: MPL-2.0
//! The text of the pages in view, line by line, for screen readers.
//!
//! Slint asks for the name of an element only on behalf of a screen reader or a similar tool. So
//! the name of a page is what asks for its text: without such a tool nothing is read, and with one
//! only the pages in view are, away from the window's thread.

use super::{
    ask_to_open, page_rect_to_view, ActivatedTarget, ReadAloud, ReadLine, ReadLink, Session,
    ViewerWindow,
};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use wathaeq_core::{classify_link, Document, LinkClass, MarkKind, PageText, Rect};

/// Elements for one page. A page with more lines gets several lines in each element.
const MOST_ELEMENTS: usize = 400;
/// Pages waiting to be read. More than fit in a window; older ones were scrolled past.
const MOST_WAITING: usize = 64;

/// Pages kept around the one that was asked for last.
const MOST_KEPT: usize = 64;
/// The longest name of a link, in characters.
const LONGEST_NAME: usize = 200;

/// A page to read, and the areas on it that are read as form fields or comments instead.
#[derive(Clone)]
struct Wanted {
    doc: Arc<Document>,
    page: usize,
    elsewhere: Vec<Rect>,
}

/// What became of reading a page.
enum Read {
    /// Not read yet.
    Waiting,
    Failed,
    Done(Arc<PageText>),
    /// The document has it.
    InDocument,
}

/// A page read without some of its areas, or one that cannot be read.
struct Kept {
    doc: Weak<Document>,
    elsewhere: Vec<Rect>,
    text: Option<Arc<PageText>>,
}

/// By page, and whether the whole page was read.
type Pages = Arc<Mutex<HashMap<(usize, bool), Kept>>>;

impl Wanted {
    fn whole(doc: &Arc<Document>, page: usize) -> Self {
        Self {
            doc: Arc::clone(doc),
            page,
            elsewhere: Vec::new(),
        }
    }

    fn key(&self) -> (usize, bool) {
        (self.page, self.elsewhere.is_empty())
    }

    /// The text of the page if it was read before. Never reads it now.
    fn known(&self, pages: &Pages) -> Read {
        let pages = pages.lock().unwrap_or_else(PoisonError::into_inner);
        match pages.get(&self.key()) {
            Some(kept)
                if std::ptr::eq(kept.doc.as_ptr(), Arc::as_ptr(&self.doc))
                    && kept.elsewhere == self.elsewhere =>
            {
                kept.text.clone().map_or(Read::Failed, Read::Done)
            }
            _ if self.elsewhere.is_empty() && self.in_document().is_some() => Read::InDocument,
            _ => Read::Waiting,
        }
    }

    fn in_document(&self) -> Option<&PageText> {
        self.doc
            .page_text_cancellable(self.page, &AtomicBool::new(true))
            .ok()
    }

    /// Run `f` with the text of the page, if it is known.
    fn with<R>(&self, read: &Read, f: impl FnOnce(&PageText) -> R) -> Option<R> {
        match read {
            Read::Done(text) => Some(f(text)),
            Read::InDocument => self.in_document().map(f),
            Read::Waiting | Read::Failed => None,
        }
    }

    /// Read the page now.
    fn read(&self, pages: &Pages) {
        if !matches!(self.known(pages), Read::Waiting) {
            return;
        }
        let text = unharmed(|| {
            if self.elsewhere.is_empty() {
                self.doc.page_text(self.page).map(|_| None)
            } else {
                let text = self.doc.page_text_without(self.page, &self.elsewhere);
                text.map(|text| Some(Arc::new(text)))
            }
        });
        let text = match text {
            Some(Ok(None)) => return,
            Some(Ok(text)) => text,
            Some(Err(_)) | None => None,
        };
        let mut pages = pages.lock().unwrap_or_else(PoisonError::into_inner);
        if pages.len() > MOST_KEPT {
            pages.retain(|(page, _), _| page.abs_diff(self.page) <= MOST_KEPT / 4);
        }
        pages.insert(
            self.key(),
            Kept {
                doc: Arc::downgrade(&self.doc),
                elsewhere: self.elsewhere.clone(),
                text,
            },
        );
    }
}

/// Run `f`. One page that cannot be read must not end the reading of the others.
fn unharmed<T>(f: impl FnOnce() -> T) -> Option<T> {
    let done = catch_unwind(AssertUnwindSafe(f));
    if done.is_err() {
        tracing::error!("reading a page for a screen reader failed");
    }
    done.ok()
}

impl Session {
    /// A page to read. The `fields` that can be filled in and the text comments are elements of
    /// their own, so what they write on the page is not read as a line as well.
    fn to_read(&self, page: usize, fields: bool) -> Wanted {
        let mut elsewhere = Vec::new();
        if fields {
            for (field, widget) in &self.forms.form.order {
                let widget = self.forms.form.fields.get(*field).and_then(|f| f.widgets.get(*widget));
                if let Some(widget) = widget.filter(|w| w.page == Some(page)) {
                    elsewhere.extend(self.doc.quad_display(page, &widget.quad));
                }
            }
        }
        for mark in &self.markup.list {
            if mark.page == page && mark.kind == MarkKind::TextBox && !mark.text.trim().is_empty() {
                let areas = mark.quads.iter();
                elsewhere.extend(areas.filter_map(|quad| self.doc.quad_display(page, quad).ok()));
            }
        }
        Wanted {
            doc: Arc::clone(&self.doc),
            page,
            elsewhere,
        }
    }

    /// The links of a page that lead somewhere, with their places.
    fn open_links(&self, page: usize) -> Vec<(Rect, ActivatedTarget)> {
        let links = self.doc.page_links(page).unwrap_or_default();
        let open = links.iter().filter_map(|l| Some((l.rect, Self::target(&l.target)?)));
        open.collect()
    }
}

/// The name of a link: the words it is on, and where it leads.
fn link_name(words: Option<String>, target: &ActivatedTarget, rtl: bool) -> String {
    let words = words.filter(|w| !w.is_empty());
    let to = match target {
        ActivatedTarget::JumpPage(page) if rtl => format!("إلى صفحة {}", page + 1),
        ActivatedTarget::JumpPage(page) => format!("to page {}", page + 1),
        ActivatedTarget::ExternalUri(uri) => match classify_link(uri) {
            LinkClass::Allowed { host, .. } if !host.is_empty() => host,
            _ => uri.chars().take(LONGEST_NAME).collect(),
        },
    };
    match (words, rtl) {
        (Some(words), false) => format!("Link: {words}, {to}"),
        (Some(words), true) => format!("رابط: {words}، {to}"),
        (None, false) => format!("Link: {to}"),
        (None, true) => format!("رابط: {to}"),
    }
}

/// The words of a page inside an area.
fn words_in(text: &PageText, area: Rect) -> String {
    let mut out = String::new();
    let mut end = 0;
    let inside = text.glyphs.iter().filter(|g| {
        area.contains(g.rect.x + g.rect.w / 2.0, g.rect.y + g.rect.h / 2.0)
    });
    for g in inside {
        if g.byte_start != end {
            out.push(' ');
        }
        out.push_str(text.slice(g.byte_start..g.byte_end));
        end = g.byte_end;
        if out.len() > 4 * LONGEST_NAME {
            break;
        }
    }
    let words: Vec<&str> = out.split_whitespace().collect();
    words.join(" ").chars().take(LONGEST_NAME).collect()
}

/// The parts of a page's text to read one after another, with their places on the page.
fn parts(text: &PageText, most: usize) -> Vec<(String, Rect)> {
    let mut lines: Vec<Range<usize>> = Vec::new();
    let mut start = 0;
    for line in text.text.split('\n') {
        if !line.trim().is_empty() {
            lines.push(start..start + line.len());
        }
        start += line.len() + 1;
    }
    let mut place = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    lines
        .chunks(lines.len().div_ceil(most.max(1)).max(1))
        .map(|lines| {
            let range = lines[0].start..lines[lines.len() - 1].end;
            // Text without a place of its own is where the text before it was.
            if let Some(r) = text.selection_rects(range.clone()).into_iter().reduce(around) {
                place = r;
            }
            // Some screen readers take no control characters.
            let said = text
                .slice(range)
                .replace(|c: char| c.is_control(), " ")
                .trim()
                .to_string();
            (said, place)
        })
        .collect()
}

/// The smallest rectangle around both.
fn around(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect {
        x,
        y,
        w: (a.x + a.w).max(b.x + b.w) - x,
        h: (a.y + a.h).max(b.y + b.h) - y,
    }
}

fn name(page: usize, text: Option<&PageText>, failed: bool, rtl: bool) -> String {
    let n = page + 1;
    let (en, ar) = match text {
        None if failed => (", its text could not be read", "، تعذّرت قراءة نصها"),
        None => (", its text is still being read", "، ما زال نصها يُقرأ"),
        // Some files draw letters without saying which ones they are.
        Some(t) if t.text.trim().is_empty() && (t.truncated || t.unknown_letters) => {
            (", its text could not be read", "، تعذّرت قراءة نصها")
        }
        Some(t) if t.text.trim().is_empty() => (", no text", "، لا نص فيها"),
        Some(t) if t.truncated || t.unknown_letters => (
            ", some of its text could not be read",
            "، تعذّرت قراءة بعض نصها",
        ),
        Some(_) => ("", ""),
    };
    if rtl {
        format!("صفحة {n}{ar}")
    } else {
        format!("Page {n}{en}")
    }
}

/// Have the names and lines of the pages in view asked for again.
pub(crate) fn refresh(win: &ViewerWindow) {
    let ui = win.global::<ReadAloud>();
    ui.set_version(ui.get_version().wrapping_add(1));
}

fn refresh_soon(win: &slint::Weak<ViewerWindow>) {
    let _ = win.upgrade_in_event_loop(|win| refresh(&win));
}

/// Read the pages asked for, the newest first, until the window shows another file or closes.
fn reader(win: slint::Weak<ViewerWindow>, pages: Pages) -> mpsc::Sender<Wanted> {
    let (tx, rx) = mpsc::channel::<Wanted>();
    let work = move || {
        let mut waiting: Vec<Wanted> = Vec::new();
        loop {
            if waiting.is_empty() {
                let Ok(next) = rx.recv() else { return };
                waiting.push(next);
            }
            loop {
                match rx.try_recv() {
                    Ok(next) => waiting.push(next),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            waiting.drain(..waiting.len().saturating_sub(MOST_WAITING));
            if let Some(wanted) = waiting.pop() {
                wanted.read(&pages);
                refresh_soon(&win);
            }
        }
    };
    if let Err(err) = std::thread::Builder::new()
        .name("wathaeq-read".to_string())
        .spawn(work)
    {
        tracing::error!(%err, "failed to start reading pages for a screen reader");
    }
    tx
}

/// The elements of a page. They stay the same ones until what they show changes, so that a screen
/// reader keeps its place, and the keyboard its link.
struct Shown<T> {
    doc: Weak<Document>,
    rotation: u16,
    elsewhere: Vec<Rect>,
    rows: ModelRc<T>,
}

type Rows<T> = RefCell<HashMap<usize, Shown<T>>>;

fn same_rows<T: Clone + 'static>(
    shown: &Rows<T>,
    wanted: &Wanted,
    rotation: u16,
    make: impl FnOnce() -> Vec<T>,
) -> ModelRc<T> {
    let mut shown = shown.borrow_mut();
    if let Some(old) = shown.get(&wanted.page).filter(|old| {
        std::ptr::eq(old.doc.as_ptr(), Arc::as_ptr(&wanted.doc))
            && old.rotation == rotation
            && old.elsewhere == wanted.elsewhere
    }) {
        return old.rows.clone();
    }
    let rows: ModelRc<T> = Rc::new(VecModel::from(make())).into();
    if shown.len() > MOST_KEPT {
        shown.retain(|page, _| page.abs_diff(wanted.page) <= MOST_KEPT / 4);
    }
    shown.insert(
        wanted.page,
        Shown {
            doc: Arc::downgrade(&wanted.doc),
            rotation,
            elsewhere: wanted.elsewhere.clone(),
            rows: rows.clone(),
        },
    );
    rows
}

/// Give the text of `state` to screen readers that use `win`, and its links to the keyboard.
pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
    let ui = win.global::<ReadAloud>();
    let listening = Rc::new(Cell::new(false));
    let pages = Pages::default();
    // What is known of a page. Reading it starts now if a screen reader asks for the first time.
    let ask = {
        let (listening, pages) = (Rc::clone(&listening), Arc::clone(&pages));
        let weak = win.as_weak();
        let worker = OnceCell::new();
        Rc::new(move |wanted: &Wanted| {
            let known = wanted.known(&pages);
            if matches!(known, Read::Waiting) {
                let _ = worker
                    .get_or_init(|| reader(weak.clone(), Arc::clone(&pages)))
                    .send(wanted.clone());
            }
            if !listening.replace(true) {
                // The text of some pages can be known already, from a search for example.
                refresh_soon(&weak);
            }
            known
        })
    };
    {
        let (state, ask) = (Rc::clone(state), Rc::clone(&ask));
        ui.on_name(move |page, rtl, fields, _| {
            let page = page.max(0) as usize;
            let wanted = state.borrow().to_read(page, fields);
            let read = ask(&wanted);
            let failed = matches!(read, Read::Failed);
            wanted
                .with(&read, |text| name(page, Some(text), false, rtl))
                .unwrap_or_else(|| name(page, None, failed, rtl))
                .into()
        });
    }
    {
        let state = Rc::clone(state);
        ui.on_link_name(move |page, link, rtl, _| {
            let state = state.borrow();
            // The words of the whole page do, whatever else is on it.
            let wanted = Wanted::whole(&state.doc, page.max(0) as usize);
            let links = state.open_links(wanted.page);
            let Some((area, target)) = links.get(link.max(0) as usize) else {
                return Default::default();
            };
            let words = wanted.with(&ask(&wanted), |text| words_in(text, *area));
            link_name(words, target, rtl).into()
        });
    }
    {
        let state = Rc::clone(state);
        let weak = win.as_weak();
        ui.on_open_link(move |page, link| {
            let links = state.borrow().open_links(page.max(0) as usize);
            let (Some(win), Some((_, target))) = (
                weak.upgrade(),
                links.into_iter().nth(link.max(0) as usize),
            ) else {
                return;
            };
            match target {
                ActivatedTarget::JumpPage(page) => {
                    win.invoke_jump(page as i32, 0.0);
                }
                ActivatedTarget::ExternalUri(uri) => ask_to_open(&win, &uri),
            }
        });
    }
    {
        let state = Rc::clone(state);
        let shown = Rows::<ReadLink>::default();
        ui.on_links(move |page, _| {
            let state = state.borrow();
            let page = page.max(0) as usize;
            let Ok(info) = state.doc.page_info(page) else {
                return ModelRc::default();
            };
            let wanted = Wanted::whole(&state.doc, page);
            let turned = state.options.rotation;
            same_rows(&shown, &wanted, turned, || {
                let links = state.open_links(page).into_iter();
                let place = links.map(|(r, _)| page_rect_to_view(info, turned, r));
                place.map(|r| ReadLink { x: r.x, y: r.y, w: r.w, h: r.h }).collect()
            })
        });
    }
    let state = Rc::clone(state);
    let shown = Rows::<ReadLine>::default();
    ui.on_lines(move |page, fields, _| {
        let state = state.borrow();
        let page = page.max(0) as usize;
        let info = state.doc.page_info(page);
        let (true, Ok(info)) = (listening.get(), info) else {
            return ModelRc::default();
        };
        let wanted = state.to_read(page, fields);
        let turned = state.options.rotation;
        wanted
            .with(&wanted.known(&pages), |text| {
                same_rows(&shown, &wanted, turned, || {
                    let line = |(text, r): (String, Rect)| {
                        let r = page_rect_to_view(info, turned, r);
                        ReadLine {
                            text: text.into(),
                            x: r.x,
                            y: r.y,
                            w: r.w,
                            h: r.h,
                        }
                    };
                    parts(text, MOST_ELEMENTS).into_iter().map(line).collect()
                })
            })
            .unwrap_or_default()
    });
    refresh(win);
}

#[cfg(test)]
mod tests {
    use super::*;
    use wathaeq_core::GlyphBox;

    fn page(lines: &[&str]) -> PageText {
        let mut page = PageText::default();
        for (n, line) in lines.iter().enumerate() {
            for (i, c) in line.chars().enumerate() {
                let start = page.text.len();
                page.text.push(c);
                page.glyphs.push(GlyphBox {
                    byte_start: start,
                    byte_end: page.text.len(),
                    rect: Rect {
                        x: 10.0 * i as f32,
                        y: 20.0 * n as f32,
                        w: 10.0,
                        h: 12.0,
                    },
                });
            }
            page.text.push('\n');
        }
        page
    }

    #[test]
    fn lines_keep_their_order_and_place() {
        let read = parts(&page(&["Total", "  ", "المجموع\u{0}"]), 10);
        let said: Vec<_> = read.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(said, ["Total", "المجموع"]);
        let (first, last) = (read[0].1, read[1].1);
        assert_eq!((first.x, first.y, first.w, first.h), (0.0, 0.0, 50.0, 12.0));
        assert_eq!((last.y, last.h), (40.0, 12.0));
    }

    #[test]
    fn a_page_with_very_many_lines_loses_none_of_them() {
        let lines: Vec<String> = (0..25).map(|n| format!("line{n}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let read = parts(&page(&lines), 10);
        assert!(read.len() <= 10, "{}", read.len());
        let said: Vec<&str> = read.iter().flat_map(|(s, _)| s.split_whitespace()).collect();
        assert_eq!(said, lines);
        assert!(parts(&page(&[]), 10).is_empty());
    }

    #[test]
    fn a_page_says_when_its_text_is_missing() {
        let full = page(&["Total"]);
        let mut cut = page(&["Total"]);
        cut.truncated = true;
        assert_eq!(name(2, None, false, false), "Page 3, its text is still being read");
        assert_eq!(name(2, None, true, false), "Page 3, its text could not be read");
        assert_eq!(name(2, None, false, true), "صفحة 3، ما زال نصها يُقرأ");
        assert_eq!(name(2, Some(&full), false, false), "Page 3");
        assert_eq!(name(2, Some(&page(&[])), false, false), "Page 3, no text");
        assert_eq!(name(2, Some(&page(&[])), false, true), "صفحة 3، لا نص فيها");
        assert!(name(2, Some(&cut), false, false).contains("could not be read"));
        assert!(name(2, Some(&cut), false, true).contains("تعذّرت"));
        // Letters are there, but not known.
        cut.truncated = false;
        cut.unknown_letters = true;
        assert!(name(2, Some(&cut), false, false).contains("some of its text"));
        let mut drawn = page(&[]);
        drawn.unknown_letters = true;
        let unread = "Page 3, its text could not be read";
        assert_eq!(name(2, Some(&drawn), false, false), unread);
        assert_eq!(name(2, Some(&drawn), false, true), "صفحة 3، تعذّرت قراءة نصها");
    }

    #[test]
    fn a_page_that_breaks_the_reading_ends_only_itself() {
        assert_eq!(unharmed(|| 1), Some(1));
        assert_eq!(unharmed(|| -> i32 { panic!("a broken page") }), None);
    }

    #[test]
    fn a_link_is_named_after_its_words_and_where_it_leads() {
        let text = page(&["See the terms", "here"]);
        let area = |x, y, w| Rect { x, y, w, h: 12.0 };
        assert_eq!(words_in(&text, area(40.0, 0.0, 90.0)), "the terms");
        assert_eq!(words_in(&text, area(0.0, 200.0, 90.0)), "");
        let web = ActivatedTarget::ExternalUri("https://example.com/terms".into());
        let words = || Some("the terms".to_string());
        assert_eq!(link_name(words(), &web, false), "Link: the terms, example.com");
        assert_eq!(link_name(None, &web, true), "رابط: example.com");
        let jump = ActivatedTarget::JumpPage(4);
        assert_eq!(link_name(words(), &jump, false), "Link: the terms, to page 5");
        assert_eq!(link_name(None, &jump, true), "رابط: إلى صفحة 5");
    }
}
