// SPDX-License-Identifier: MPL-2.0
//! The text of the pages in view, line by line, for screen readers.
//!
//! Slint asks for the name of an element only on behalf of a screen reader or a similar tool. So
//! the name of a page is what asks for its text: without such a tool nothing is read, and with one
//! only the pages in view are, away from the window's thread.

use super::selection::{off_page, on_paper};
use super::{
    ask_to_open, page_rect_to_view, ActivatedTarget, ReadAloud, ReadLine, ReadLink, ReadParagraph,
    Session, ViewerWindow,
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
use wathaeq_core::{classify_link, Document, LinkClass, PageInfo, PageText, Rect};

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
        let mut quads = self.text_comment_quads(page);
        if fields {
            quads.extend(self.field_quads(page));
        }
        let areas = quads.iter().map(|quad| self.doc.quad_display(page, quad));
        let elsewhere = areas.filter_map(Result::ok).collect();
        Wanted {
            doc: Arc::clone(&self.doc),
            page,
            elsewhere,
        }
    }

    /// The links of a page that lead somewhere, with their places.
    fn open_links(&self, page: usize) -> Vec<(Rect, ActivatedTarget)> {
        let links = self.doc.page_links(page).unwrap_or_default();
        let Ok(info) = self.doc.page_info(page) else {
            return Vec::new();
        };
        let seen = links.iter().filter(|l| !off_page(info, &l.rect));
        let open = seen.filter_map(|l| Some((l.rect, Self::target(&l.target)?)));
        open.collect()
    }

    /// The links of the pages in view, in order: a page, and the place in its `open_links`.
    fn links_in_view(&self) -> Vec<(usize, usize)> {
        let mut pages = self.visible_pages.clone();
        pages.sort_unstable();
        let links = |page| (0..self.open_links(page).len()).map(move |link| (page, link));
        pages.into_iter().flat_map(links).collect()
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

/// The words of a page inside an area, without what a cropped page hides.
fn words_in(text: &PageText, info: PageInfo, area: Rect) -> String {
    let mut out = String::new();
    let mut end = 0;
    let inside = text.glyphs.iter().filter(|g| {
        !off_page(info, &g.rect)
            && area.contains(g.rect.x + g.rect.w / 2.0, g.rect.y + g.rect.h / 2.0)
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

/// Estimate a voice for Arabic and English documents independently of the UI.
/// Ignore punctuation and digits. Leave other scripts and neutral lines to the reader.
pub(crate) fn line_language(text: &str) -> &'static str {
    use unicode_script::{Script, UnicodeScript};

    let mut counts = [0usize; 3];
    let mut first = None;
    for c in text.chars().filter(|c| c.is_alphabetic()) {
        let index = match c.script() {
            Script::Arabic => 0,
            Script::Latin => 1,
            Script::Common | Script::Inherited => continue,
            _ => 2,
        };
        first.get_or_insert(index);
        counts[index] += 1;
    }
    let [arabic, latin, other] = counts;
    if other >= arabic.max(latin) {
        ""
    } else if arabic > latin || (arabic == latin && first == Some(0)) {
        "ar"
    } else {
        "en"
    }
}

/// The parts of a page's text to read one after another, with their places on the page. What a
/// cropped page hides is left out, as it is when copying.
fn parts(text: &PageText, info: PageInfo, most: usize) -> Vec<(String, Rect)> {
    // Each line is what is left of it.
    let mut lines: Vec<Vec<Range<usize>>> = vec![Vec::new()];
    for range in on_paper(text, info, 0..text.text.len()) {
        let mut start = range.start;
        for (n, piece) in text.slice(range).split('\n').enumerate() {
            if n > 0 {
                lines.push(Vec::new());
            }
            if let Some(line) = lines.last_mut() {
                line.push(start..start + piece.len());
            }
            start += piece.len() + 1;
        }
    }
    lines.retain(|line| line.iter().any(|r| !text.slice(r.clone()).trim().is_empty()));
    let mut place = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    lines
        .chunks(lines.len().div_ceil(most.max(1)).max(1))
        .map(|lines| {
            let ranges = lines.iter().flatten().cloned();
            let places = ranges.flat_map(|range| text.selection_rects(range));
            // Text without a place of its own is where the text before it was.
            if let Some(r) = places.reduce(around) {
                place = r;
            }
            let line = |line: &Vec<Range<usize>>| -> String {
                line.iter().map(|range| text.slice(range.clone())).collect()
            };
            let said: Vec<String> = lines.iter().map(line).collect();
            // Some screen readers take no control characters.
            let said = said.join(" ").replace(|c: char| c.is_control(), " ");
            (said.trim().to_string(), place)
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

/// Join soft line endings but keep gaps, changes of direction and paragraph endings.
/// Direction follows the first strong letter, independent of the language of the window.
fn paragraphs(text: &PageText, info: PageInfo, rtl: bool) -> Vec<ReadParagraph> {
    let mut result = Vec::new();
    let mut paragraph = String::new();
    let mut right = rtl;
    let mut previous: Option<Rect> = None;
    let mut glyphs = text.glyphs.iter().peekable();
    let flush = |buffer: &mut String, right: bool, out: &mut Vec<ReadParagraph>| {
        if !buffer.is_empty() {
            out.push(ReadParagraph {
                text: buffer.as_str().into(),
                language: line_language(buffer).into(),
                rtl: right,
                longest: buffer
                    .split_whitespace()
                    .map(|w| w.chars().count())
                    .max()
                    .unwrap_or(0) as i32,
            });
            buffer.clear();
        }
    };
    for range in on_paper(text, info, 0..text.text.len()) {
        let mut start = range.start;
        for line in text.slice(range).split('\n') {
            let end = start + line.len();
            while glyphs.next_if(|g| g.byte_end <= start).is_some() {}
            let place = glyphs.peek().filter(|g| g.byte_start < end).map(|g| g.rect);
            start = end + 1;
            let line = line.trim();
            let direction = wathaeq_core::paragraph_from_right(line);
            let gap = previous
                .zip(place)
                .is_some_and(|(a, b)| b.y < a.y - a.h || b.y - a.y > 1.7 * a.h.max(b.h));
            if line.is_empty()
                || gap
                || direction.is_some_and(|d| d != right)
                || paragraph.ends_with(['.', '!', '?', '؟', ':', '۔'])
                || paragraph.len() > 8192
            {
                flush(&mut paragraph, right, &mut result);
            }
            if line.is_empty() {
                continue;
            }
            if paragraph.is_empty() {
                right = direction.unwrap_or(rtl);
            } else if !paragraph.ends_with('-') {
                paragraph.push(' ');
            }
            paragraph.push_str(line);
            previous = place;
        }
    }
    flush(&mut paragraph, right, &mut result);
    result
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
        Some(t) if t.guessed_letters => (
            ", some of its text could not be read or may be wrong",
            "، تعذّرت قراءة بعض نصها أو قد يكون فيه خطأ",
        ),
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

/// The pages in view changed.
pub(crate) fn moved(win: &ViewerWindow) {
    let ui = win.global::<ReadAloud>();
    ui.set_moves(ui.get_moves().wrapping_add(1));
}

/// The link that the keyboard is at, in the document it was in.
type AtLink = Rc<RefCell<Option<(Weak<Document>, usize, usize)>>>;

/// Whether the keyboard is at this link.
fn at_link(at: &AtLink, session: &Session, link: (usize, usize)) -> bool {
    at.borrow().as_ref().is_some_and(|(doc, page, n)| {
        std::ptr::eq(doc.as_ptr(), Arc::as_ptr(&session.doc)) && (*page, *n) == link
    })
}

/// Let the keyboard go from link to link. The links come and go with their pages, so the keyboard
/// is never on their own elements.
fn bind_link_keys(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
    let ui = win.global::<ReadAloud>();
    let at = AtLink::default();
    let current = {
        let (state, at) = (Rc::clone(state), Rc::clone(&at));
        Rc::new(move || {
            let state = state.borrow();
            let mut links = state.links_in_view().into_iter();
            links.find(|link| at_link(&at, &state, *link))
        })
    };
    {
        let state = Rc::clone(state);
        ui.on_any_links(move |_, _| !state.borrow().links_in_view().is_empty());
    }
    {
        let (state, at) = (Rc::clone(state), Rc::clone(&at));
        ui.on_is_current(move |page, link, _, _| {
            let link = (page.max(0) as usize, link.max(0) as usize);
            at_link(&at, &state.borrow(), link)
        });
    }
    {
        let (current, weak) = (Rc::clone(&current), win.as_weak());
        ui.on_current_name(move |rtl, _, version| match (weak.upgrade(), current()) {
            (Some(win), Some((page, link))) => win
                .global::<ReadAloud>()
                .invoke_link_name(page as i32, link as i32, rtl, version),
            _ => Default::default(),
        });
    }
    {
        let (current, weak) = (Rc::clone(&current), win.as_weak());
        ui.on_press_link(move || {
            if let (Some(win), Some((page, link))) = (weak.upgrade(), current()) {
                win.global::<ReadAloud>()
                    .invoke_open_link(page as i32, link as i32);
            }
        });
    }
    let (state, weak) = (Rc::clone(state), win.as_weak());
    ui.on_go_link(move |by| {
        let next = {
            let state = state.borrow();
            let links = state.links_in_view();
            let place = links.iter().position(|link| at_link(&at, &state, *link));
            let next = match place {
                Some(place) => place.checked_add_signed(by as isize),
                None if by < 0 => links.len().checked_sub(1),
                None => Some(0),
            };
            let next = next.and_then(|n| links.get(n).copied());
            let doc = Arc::downgrade(&state.doc);
            *at.borrow_mut() = next.map(|(page, link)| (doc, page, link));
            next
        };
        if let Some(win) = weak.upgrade() {
            moved(&win);
        }
        next.is_some()
    });
}

/// Give the text of `state` to screen readers that use `win`, and its links to the keyboard.
pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
    let ui = win.global::<ReadAloud>();
    bind_link_keys(win, state);
    ui.set_reflow(false);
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
        ui.on_paragraphs(move |page, rtl, _| {
            let page = page.max(0) as usize;
            let state = state.borrow();
            let Ok(info) = state.doc.page_info(page) else {
                return ModelRc::default();
            };
            let wanted = Wanted::whole(&state.doc, page);
            let read = ask(&wanted);
            let mut lines = wanted
                .with(&read, |t| paragraphs(t, info, rtl))
                .unwrap_or_default();
            tracing::debug!(
                page,
                paragraphs = lines.len(),
                waiting = matches!(read, Read::Waiting),
                "reflow page"
            );
            if lines.is_empty() {
                let message = match (read, rtl) {
                    (Read::Waiting, true) => "جارٍ قراءة الصفحة…",
                    (Read::Waiting, false) => "Reading page…",
                    (Read::Failed, true) => "تعذّر استخراج نص هذه الصفحة.",
                    (Read::Failed, false) => "Could not extract text from this page.",
                    (_, true) => "لا يوجد نص قابل للاستخراج في هذه الصفحة. إذا كانت صورة أو صفحة ممسوحة ضوئيًا، جرّب التعرّف على النص (OCR).",
                    (_, false) => "No extractable text on this page. For a scan or picture, try text recognition (OCR).",
                };
                lines.push(ReadParagraph {
                    text: message.into(),
                    rtl,
                    longest: 0,
                    language: line_language(message).into(),
                });
            }
            Rc::new(VecModel::from(lines)).into()
        });
    }
    {
        let (state, ask) = (Rc::clone(state), Rc::clone(&ask));
        ui.on_name(move |page, rtl, fields, _| {
            let page = page.max(0) as usize;
            let (wanted, info) = {
                let state = state.borrow();
                (state.to_read(page, fields), state.doc.page_info(page).ok())
            };
            let read = ask(&wanted);
            let failed = matches!(read, Read::Failed);
            let called = |text: &PageText| {
                let all = 0..text.text.len();
                if info.is_some_and(|info| on_paper(text, info, all).is_empty()) {
                    // Whatever is there, a cropped page hides it.
                    let none = PageText {
                        truncated: text.truncated,
                        unknown_letters: text.unknown_letters,
                        ..PageText::default()
                    };
                    return name(page, Some(&none), false, rtl);
                }
                name(page, Some(text), false, rtl)
            };
            wanted
                .with(&read, called)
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
            let read = ask(&wanted);
            let info = state.doc.page_info(wanted.page).ok();
            let words = info.and_then(|info| wanted.with(&read, |text| words_in(text, info, *area)));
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
                            language: line_language(&text).into(),
                            text: text.into(),
                            x: r.x,
                            y: r.y,
                            w: r.w,
                            h: r.h,
                        }
                    };
                    let rows: Vec<_> = parts(text, info, MOST_ELEMENTS)
                        .into_iter()
                        .map(line)
                        .collect();
                    tracing::trace!(lines = rows.len(), "Prepared accessible page text");
                    rows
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

    #[test]
    fn dominant_script_and_first_letter_on_ties() {
        for (line, language) in [
            ("١٢٣ — Report", "en"),
            ("2026: مُلخّص PDF", "ar"),
            ("Total ريال", "en"),
            ("A ب", "en"),
            ("ب A", "ar"),
            ("١٢٣ 456 !", ""),
            ("東京 A", ""),
            ("", ""),
        ] {
            assert_eq!(line_language(line), language, "{line}");
        }
    }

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

    const PAPER: PageInfo = PageInfo {
        index: 0,
        width: 400.0,
        height: 600.0,
        rotation: 0,
    };

    #[test]
    fn soft_breaks_join_but_scripts_and_blank_lines_start_paragraphs() {
        let text = page(&["A long", "sentence.", "١٢٣ ـ عربي", "آخر", "", "Next"]);
        for rtl in [false, true] {
            let rows = paragraphs(&text, PAPER, rtl);
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0].text, "A long sentence.");
            assert_eq!(rows[1].text, "١٢٣ ـ عربي آخر");
            assert!(!rows[0].rtl && rows[1].rtl && !rows[2].rtl);
            let cropped = PageInfo {
                height: 15.,
                ..PAPER
            };
            let rows = paragraphs(&text, cropped, rtl);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].text, "A long");
        }
    }

    #[test]
    fn what_a_cropped_page_hides_is_not_in_its_lines() {
        let narrow = PageInfo { width: 50.0, height: 30.0, ..PAPER };
        let text = page(&["Total hidden", "Next", "Below"]);
        for most in [10, 1] {
            let read = parts(&text, narrow, most);
            let said: Vec<_> = read.iter().map(|(s, _)| s.as_str()).collect();
            assert_eq!(said.join(" "), "Total Next");
            assert!(read.iter().all(|(_, r)| r.x + r.w <= 50.0), "{read:?}");
        }
    }

    #[test]
    fn lines_keep_their_order_and_place() {
        let read = parts(&page(&["Total", "  ", "المجموع\u{0}"]), PAPER, 10);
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
        let read = parts(&page(&lines), PAPER, 10);
        assert!(read.len() <= 10, "{}", read.len());
        let said: Vec<&str> = read.iter().flat_map(|(s, _)| s.split_whitespace()).collect();
        assert_eq!(said, lines);
        assert!(parts(&page(&[]), PAPER, 10).is_empty());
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
        cut.guessed_letters = true;
        assert!(name(2, Some(&cut), false, false).ends_with("or may be wrong"));
        assert!(name(2, Some(&cut), false, true).ends_with("قد يكون فيه خطأ"));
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
        assert_eq!(words_in(&text, PAPER, area(40.0, 0.0, 90.0)), "the terms");
        assert_eq!(words_in(&text, PAPER, area(0.0, 200.0, 90.0)), "");
        let web = ActivatedTarget::ExternalUri("https://example.com/terms".into());
        let words = || Some("the terms".to_string());
        assert_eq!(link_name(words(), &web, false), "Link: the terms, example.com");
        assert_eq!(link_name(None, &web, true), "رابط: example.com");
        let jump = ActivatedTarget::JumpPage(4);
        assert_eq!(link_name(words(), &jump, false), "Link: the terms, to page 5");
        assert_eq!(link_name(None, &jump, true), "رابط: إلى صفحة 5");
    }
}
