// SPDX-License-Identifier: MPL-2.0
//! Blacking out: the places marked on the pages, and the copy that no longer has what is there.
//! The open file is never written to.

use super::parts::{done, failed, name_of, not_written, say, PartsWriter, Said};
use super::selection::{redraw, MOST_PAGES};
use super::{
    page_rect_to_view, tabs::TabSet, ExportFlightGuard, Markup, PagesToCheck, RedactBox, Redacting,
    Session, ViewerWindow,
};
use slint::{ComponentHandle, VecModel};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use wathaeq_core::redact::{extras, redact, text_marks, text_strips, Counts, Extras, PagePicture};
use wathaeq_core::{
    covers, find_divided, Divided, Document, EditSession, Error, GlyphBox, OverlayLayer, PagePlace,
    PageText, PendingMarks, Rect, RedactArea, RedactError, RedactOptions, Redacted,
    WatermarkContent,
};
use wathaeq_render::{render_checked, RenderOptions};

/// The tool in the window that marks what to black out.
const TOOL: i32 = 5;
/// Smallest free area worth marking, in points.
const MIN_AREA: f32 = 3.0;
/// Marking every search result takes no longer than this, or a bit more.
const LONGEST: Duration = Duration::from_secs(2);

/// The part of a [`Session`] that belongs to blacking out.
#[derive(Default)]
pub(crate) struct Marked {
    areas: Vec<RedactArea>,
    /// How many places each press marked, so that one press takes them away again.
    steps: Vec<usize>,
    /// The pages as they were when the document that is shown was made. The marks lie on these.
    places: Vec<PagePlace>,
    /// What was printed over them then.
    layers: Vec<OverlayLayer>,
    /// How many marks were removed because their pages changed, by the number of the page, until a
    /// new file is made. A page that was deleted can come back.
    lost: HashMap<u64, usize>,
    /// The bar asks whether everything is marked, because marks were removed.
    asks_lost: bool,
    /// That was answered with yes.
    without_lost: bool,
    /// Pages that could not be read well enough, until the person says what to do with them.
    asked: BTreeSet<usize>,
    /// Pages that may become pictures.
    pictures: BTreeSet<usize>,
    /// Search results were marked, so the pages where a search can miss a word are named.
    looked: bool,
    /// Those pages, by their numbers: text lies over other text, letters cannot be read, or the
    /// page is a picture.
    over: HashSet<u64>,
    unread: HashSet<u64>,
    scans: HashSet<u64>,
    /// The same, but with some words of their own.
    stamped: HashSet<u64>,
    /// Pages where one of the names that were looked for may be divided, and those that there was
    /// no time to look at.
    divided: HashSet<u64>,
    unchecked: HashSet<u64>,
    /// The pages are being read again after a change.
    reading: Option<Reading>,
}

/// Reads every page of a document on a thread of its own, for as long as anyone wants it.
struct Reading {
    doc: Weak<Document>,
    stop: Arc<AtomicBool>,
    /// Nothing more comes, whether every page could be read or not.
    done: Arc<AtomicBool>,
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Reading {
    /// The bar hears when it is done.
    fn start(doc: &Arc<Document>, win: &ViewerWindow) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (all, stopped, weak) = (Arc::clone(doc), Arc::clone(&stop), win.as_weak());
        let end = Arc::clone(&done);
        let read = move || {
            // Whatever happens, the bar must not wait for ever.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for page in 0..all.page_count() {
                    if stopped.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = all.page_text_cancellable(page, &stopped);
                }
            }));
            end.store(true, Ordering::Relaxed);
            let _ = weak.upgrade_in_event_loop(|w| w.global::<Redacting>().invoke_read_again());
        };
        let thread = std::thread::Builder::new().name("wathaeq-read-again".into());
        if thread.spawn(read).is_err() {
            done.store(true, Ordering::Relaxed);
        }
        Self {
            doc: Arc::downgrade(doc),
            stop,
            done,
        }
    }

    fn is_of(&self, doc: &Arc<Document>) -> bool {
        self.doc.as_ptr() == Arc::as_ptr(doc)
    }
}

/// Page numbers as people write them: "1–3; 7".
fn ranges(pages: &[usize]) -> String {
    let runs = pages.chunk_by(|a, b| a + 1 == *b).map(|run| match run {
        [first, .., last] => format!("{first}–{last}"),
        _ => run[0].to_string(),
    });
    runs.collect::<Vec<_>>().join("; ")
}

impl Marked {
    pub(crate) fn on(edit: &EditSession) -> Self {
        Self {
            places: edit.page_places(),
            layers: edit.overlays().to_vec(),
            ..Self::default()
        }
    }

    /// The marks that came back with a copy of unsaved changes, on the pages of `edit`.
    pub(crate) fn back(edit: &EditSession, kept: PendingMarks) -> Self {
        let marks = kept.areas.len();
        if marks > 0 {
            tracing::info!(marks, "marks to black out came back");
        }
        Self {
            areas: kept.areas,
            steps: kept.steps,
            lost: kept.lost.into_iter().collect(),
            looked: kept.looked,
            divided: kept.divided.into_iter().collect(),
            unchecked: kept.unchecked.into_iter().collect(),
            ..Self::on(edit)
        }
    }

    /// What a copy keeps in case the app stops. The rest is worked out again, and a question that
    /// was open is asked again.
    pub(crate) fn to_keep(&self) -> PendingMarks {
        let sorted = |pages: &HashSet<u64>| {
            let mut pages: Vec<u64> = pages.iter().copied().collect();
            pages.sort_unstable();
            pages
        };
        let mut lost: Vec<_> = self.lost.iter().map(|(page, n)| (*page, *n)).collect();
        lost.sort_unstable();
        PendingMarks {
            areas: self.areas.clone(),
            steps: self.steps.clone(),
            lost,
            looked: self.looked,
            divided: sorted(&self.divided),
            unchecked: sorted(&self.unchecked),
        }
    }

    /// The document that is shown changed from `old` to `new`, and its pages are those of `edit`.
    /// A mark stays on its page, wherever that is now, if the page has the same content and shape
    /// as before, and if no letter that was printed over it left the mark. Every other mark is
    /// removed and counted.
    pub(crate) fn follow(&mut self, edit: &EditSession, old: &Document, new: &Document) {
        self.forget_answer();
        let before = std::mem::replace(&mut self.places, edit.page_places());
        let layers = std::mem::replace(&mut self.layers, edit.overlays().to_vec());
        if self.areas.is_empty() {
            return;
        }
        let places = self.places.iter().enumerate();
        let at: HashMap<u64, usize> = places.map(|(i, place)| (place.id(), i)).collect();
        // What was printed is printed still, and says the same on a page with the same number.
        let kept = self.layers.starts_with(&layers) && before.len() == self.places.len();
        let mut check = Vec::new();
        let mut still: Vec<Option<usize>> = self
            .areas
            .iter()
            .enumerate()
            .map(|(i, area)| {
                let was = before.get(area.page)?;
                let page = *at.get(&was.id())?;
                if self.places[page] != *was || !same_shape(old, area.page, new, page) {
                    return None;
                }
                if layers.is_empty() || kept && page == area.page {
                    return Some(page);
                }
                check.push((i, page));
                None
            })
            .collect();
        if !check.is_empty() {
            let areas = &self.areas;
            let compare =
                |(i, page): &(usize, usize)| keeps_print(&layers, &areas[*i], old, new, *page);
            for ((i, page), keep) in check.iter().zip(compare_marks(&check, compare)) {
                if keep {
                    still[*i] = Some(*page);
                }
            }
        }
        for (i, page) in still.into_iter().enumerate().rev() {
            if let Some(page) = page {
                self.areas[i].page = page;
            } else {
                let was = before.get(self.areas[i].page).map(PagePlace::id);
                self.remove(i);
                if let Some(id) = was {
                    *self.lost.entry(id).or_default() += 1;
                }
            }
        }
    }

    /// The pages with marks.
    pub(crate) fn pages(&self) -> BTreeSet<usize> {
        self.areas.iter().map(|area| area.page).collect()
    }

    /// Places are marked, and no new file was made yet.
    pub(crate) fn is_unused(&self) -> bool {
        !self.areas.is_empty()
    }

    /// How many marks were removed from the pages that are there. What was on a deleted page is
    /// not in the new file anyway.
    fn lost(&self) -> usize {
        if self.lost.is_empty() {
            return 0;
        }
        let here = self.places.iter();
        here.filter_map(|place| self.lost.get(&place.id())).sum()
    }

    /// The numbers to show for these pages.
    fn to_check(&self, pages: &HashSet<u64>) -> PagesToCheck {
        let places = self.places.iter().enumerate();
        let numbers: Vec<usize> = places
            .filter(|(_, place)| pages.contains(&place.id()))
            .map(|(i, _)| i + 1)
            .collect();
        PagesToCheck {
            count: numbers.len() as i32,
            pages: ranges(&numbers).into(),
            all: numbers.len() > 1 && numbers.len() == self.places.len(),
        }
    }

    /// The new file is made.
    fn done(&mut self) {
        self.clear();
        for place in &self.places {
            self.lost.remove(&place.id());
        }
    }

    /// Whether these are the pages of the document that was shown, in the same order.
    pub(crate) fn has_pages(&self, places: &[PagePlace]) -> bool {
        let ids = |places: &[PagePlace]| places.iter().map(PagePlace::id).collect::<Vec<_>>();
        ids(&self.places) == ids(places)
    }

    fn clear(&mut self) {
        self.areas.clear();
        self.steps.clear();
        for pages in [
            &mut self.over,
            &mut self.unread,
            &mut self.scans,
            &mut self.stamped,
            &mut self.divided,
            &mut self.unchecked,
        ] {
            pages.clear();
        }
        self.looked = false;
        self.reading = None;
        self.forget_answer();
    }

    /// The question was about other marks.
    fn forget_answer(&mut self) {
        self.asked.clear();
        self.pictures.clear();
        self.asks_lost = false;
        self.without_lost = false;
    }

    /// Add what is not marked yet. False when that is nothing.
    fn add(&mut self, new: Vec<RedactArea>) -> bool {
        let before = self.areas.len();
        for area in new {
            if !self.areas.contains(&area) {
                self.areas.push(area);
            }
        }
        let added = self.areas.len() - before;
        if added > 0 {
            self.forget_answer();
            self.steps.push(added);
        }
        added > 0
    }

    fn undo(&mut self) {
        if let Some(last) = self.steps.pop() {
            self.forget_answer();
            let keep = self.areas.len().saturating_sub(last);
            self.areas.truncate(keep);
        }
    }

    fn remove(&mut self, i: usize) {
        if i >= self.areas.len() {
            return;
        }
        self.forget_answer();
        self.areas.remove(i);
        let mut end = 0;
        for step in &mut self.steps {
            end += *step;
            if i < end {
                *step -= 1;
                break;
            }
        }
        self.steps.retain(|step| *step > 0);
    }
}

/// Whether a page has the size and rotation it had.
fn same_shape(old: &Document, before: usize, new: &Document, now: usize) -> bool {
    let (Ok(a), Ok(b)) = (old.page_info(before), new.page_info(now)) else {
        return false;
    };
    // Sizes are written with a few decimals.
    let same = |a: f32, b: f32| (a - b).abs() < 0.01;
    a.rotation == b.rotation && same(a.width, b.width) && same(a.height, b.height)
}

/// Each page is extracted at most once per snapshot through Document's OnceLock,
/// even when marks on one page straddle two chunks. Only the caller mutates history.
#[tracing::instrument(level="debug", skip_all, fields(marks=checks.len()))]
fn compare_marks(
    checks: &[(usize, usize)],
    compare: impl Fn(&(usize, usize)) -> bool + Sync,
) -> Vec<bool> {
    #[cfg(not(target_arch = "wasm32"))]
    if checks.len() >= 8 {
        let workers = std::thread::available_parallelism()
            .map_or(2, usize::from)
            .clamp(2, 8);
        let mut keep = vec![false; checks.len()];
        let size = checks.len().div_ceil(workers);
        std::thread::scope(|scope| {
            for (chunk, out) in checks.chunks(size).zip(keep.chunks_mut(size)) {
                let compare = &compare;
                // A failed worker leaves its unverified marks refused.
                if let Err(err) = std::thread::Builder::new()
                    .name("wathaeq-printed-text".into())
                    .spawn_scoped(scope, move || {
                        for (check, slot) in chunk.iter().zip(out) {
                            *slot = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                compare(check)
                            }))
                            .unwrap_or(false);
                        }
                    })
                {
                    tracing::warn!(%err,"could not check printed letters");
                }
            }
        });
        tracing::debug!(
            workers,
            removed = keep.iter().filter(|v| !**v).count(),
            "checked printed letters"
        );
        return keep;
    }
    checks.iter().map(compare).collect()
}

/// Whether every letter that a mark touched is where it was, and no new one is next to them. Page
/// numbers, headers and watermarks can change, grow or go, and the mark may have been for them.
fn keeps_print(
    layers: &[OverlayLayer],
    area: &RedactArea,
    old: &Document,
    new: &Document,
    now: usize,
) -> bool {
    // A picture has no letters to compare.
    let picture = layers.iter().any(|layer| match layer {
        OverlayLayer::Watermark(mark) => {
            let pages = mark.pages.as_ref();
            !matches!(mark.content, WatermarkContent::Text { .. })
                && pages.is_none_or(|pages| pages.contains(&area.page))
        }
        _ => false,
    });
    if picture {
        return false;
    }
    let (Ok(old), Ok(new)) = (old.page_text(area.page), new.page_text(now)) else {
        return false;
    };
    same_print(area.rect, old, new)
}

fn same_print(mark: Rect, old: &PageText, new: &PageText) -> bool {
    if old.truncated || new.truncated {
        return false;
    }
    let near = |a: Rect, b: Rect| {
        let pairs = [(a.x, b.x), (a.y, b.y), (a.w, b.w), (a.h, b.h)];
        pairs.iter().all(|(a, b)| (a - b).abs() < 0.1)
    };
    let meet =
        |a: Rect, b: Rect| a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
    let is_blank = |text: &PageText, glyph: &GlyphBox| {
        let letter = text.text.get(glyph.byte_start..glyph.byte_end);
        letter.is_some_and(|l| !l.is_empty() && l.trim().is_empty())
    };
    // The same letter at the same place.
    let is_in = |text: &PageText, from: &PageText, glyph: &GlyphBox| {
        let letter = from.text.get(glyph.byte_start..glyph.byte_end);
        text.glyphs.iter().any(|other| {
            near(glyph.rect, other.rect)
                && text.text.get(other.byte_start..other.byte_end) == letter
        })
    };
    // A changed header can shift every byte offset. Compare decoded letters and
    // geometry from both ends, never assuming a margin is free of body text.
    let matches = |(a, b): &(&GlyphBox, &GlyphBox)| {
        near(a.rect, b.rect)
            && old.text.get(a.byte_start..a.byte_end) == new.text.get(b.byte_start..b.byte_end)
    };
    let (prefix, suffix) = {
        let prefix = old
            .glyphs
            .iter()
            .zip(&new.glyphs)
            .take_while(matches)
            .count();
        let suffix = old.glyphs[prefix..]
            .iter()
            .rev()
            .zip(new.glyphs[prefix..].iter().rev())
            .take_while(matches)
            .count();
        (prefix, suffix)
    };
    let changed = &new.glyphs[prefix..new.glyphs.len() - suffix];
    if prefix + suffix == old.glyphs.len() && changed.is_empty() {
        return true;
    }
    let mut around = Vec::new();
    for (i, g) in old.glyphs.iter().enumerate() {
        if !meet(g.rect, mark) || is_blank(old, g) {
            continue;
        }
        if i >= prefix && i < old.glyphs.len() - suffix && !is_in(new, old, g) {
            return false;
        }
        let (r, by) = (g.rect, g.rect.w.max(g.rect.h));
        around.push(Rect {
            x: r.x - by,
            y: r.y - by,
            w: r.w + 2. * by,
            h: r.h + 2. * by,
        });
    }
    // Unchanged neighbours already have an exact witness. Only changed print
    // intersecting a touched letter's neighbourhood needs the full lookup.
    changed
        .iter()
        .all(|g| is_blank(new, g) || !around.iter().any(|r| meet(*r, g.rect)) || is_in(old, new, g))
}

impl Session {
    pub(crate) fn has_marks_to_black_out(&self) -> bool {
        !self.marked.areas.is_empty()
    }

    /// The places of some text on its page, as high as its letters. The same letters go when
    /// `quick`, but tails can look out of a mark.
    fn text_areas(&self, page: usize, parts: &[(usize, usize)], quick: bool) -> Vec<RedactArea> {
        self.areas_of(page, parts, None, quick)
    }

    /// Everything the last search looked for, with the pages where it may be divided. The search
    /// reads a page as people do and can miss a word that lies over other text or goes on in the
    /// next line of a cell, so these are looked for as well.
    fn found_areas(&self) -> (Vec<RedactArea>, Divided) {
        let start = Instant::now();
        // Only pages that were searched are asked, so nothing is read here.
        let known = AtomicBool::new(true);
        let mut areas = Vec::new();
        let pages = 0..self.doc.page_count();
        let texts = pages.map(|page| self.doc.page_text_cancellable(page, &known).ok());
        // The rest of the time is for the marks.
        let is_late = || start.elapsed() > LONGEST / 2;
        let divided = find_divided(texts, &self.last_query, is_late);
        for page in 0..self.doc.page_count() {
            let more = divided.marks.iter().filter(|(on, _)| *on == page);
            let more: Vec<Rect> = more.map(|(_, rect)| *rect).collect();
            let from = self.matches.partition_point(|m| m.page < page);
            let found = self.matches[from..].iter().take_while(|m| m.page == page);
            let parts: Vec<_> = found.map(|m| (m.start, m.end)).collect();
            let text = self.doc.page_text_cancellable(page, &known);
            if parts.is_empty() && more.is_empty() && !text.is_ok_and(|t| t.apart.is_some()) {
                continue;
            }
            // The window must not stand still for a long file.
            let quick = start.elapsed() > LONGEST;
            let also = Some((self.last_query.as_str(), more));
            areas.extend(self.areas_of(page, &parts, also, quick));
        }
        (areas, divided)
    }

    /// Work out again on which pages a search can miss a word. True while pages are still being
    /// read; those stay as they were. A page that cannot be read is one to look at.
    fn look_again(&mut self, win: &ViewerWindow) -> bool {
        if !self.marked.looked {
            return false;
        }
        let known = AtomicBool::new(true);
        let mut unread = Vec::new();
        for (page, place) in self.marked.places.iter().enumerate() {
            let Ok(text) = self.doc.page_text_cancellable(page, &known) else {
                unread.push(place.id());
                continue;
            };
            let has_words = text.text.chars().any(char::is_alphanumeric);
            for (pages, is_one) in [
                (&mut self.marked.over, text.over),
                (&mut self.marked.unread, text.unread || text.truncated),
                (&mut self.marked.scans, text.picture && !has_words),
                (&mut self.marked.stamped, text.picture && has_words),
            ] {
                if is_one {
                    pages.insert(place.id());
                } else {
                    pages.remove(&place.id());
                }
            }
        }
        if unread.is_empty() {
            return false;
        }
        let reading = self.marked.reading.take().filter(|r| r.is_of(&self.doc));
        let reading = reading.unwrap_or_else(|| Reading::start(&self.doc, win));
        let done = reading.done.load(Ordering::Relaxed);
        self.marked.reading = Some(reading);
        if done {
            self.marked.unread.extend(unread);
        }
        !done
    }

    /// What a search that found nothing has to add, or nothing.
    pub(crate) fn may_be_missed(&self, rtl: bool) -> Option<String> {
        // Only pages that were searched are asked, so nothing is read here.
        let known = AtomicBool::new(true);
        let over = |page: &usize| {
            let text = self.doc.page_text_cancellable(*page, &known);
            text.is_ok_and(|t| t.over)
        };
        let pages: Vec<usize> = (0..self.doc.page_count()).filter(over).collect();
        // The status bar has no room for a list. The bar for blacking out shows it.
        Some(match (pages.as_slice(), rtl) {
            ([], _) => return None,
            ([page], false) => format!("a word can be missed on page {}", page + 1),
            ([page], true) => format!("قد تفوت كلمة في الصفحة {}", page + 1),
            (many, false) => format!("a word can be missed on {} pages", many.len()),
            (many, true) => format!("قد تفوت كلمة في صفحات عددها {}", many.len()),
        })
    }

    fn areas_of(
        &self,
        page: usize,
        parts: &[(usize, usize)],
        also: Option<(&str, Vec<Rect>)>,
        quick: bool,
    ) -> Vec<RedactArea> {
        let Ok(text) = self.doc.page_text(page) else {
            return Vec::new();
        };
        let parts = parts.iter();
        let mut lines: Vec<Rect> = parts
            .flat_map(|(start, end)| text.selection_rects(*start..*end))
            .collect();
        if let Some((query, more)) = also {
            lines.extend(text.found_apart(query, &lines));
            for new in more {
                if !lines.iter().any(|line| covers(line, &new)) {
                    lines.push(new);
                }
            }
        }
        let marks = if quick {
            text_strips(&self.doc, page, &lines)
        } else {
            text_marks(&self.doc, page, &lines)
        };
        let marks = marks.into_iter();
        marks.map(|rect| RedactArea { page, rect }).collect()
    }

    fn boxes_to_black_out(&self, page: usize) -> Vec<RedactBox> {
        let Ok(info) = self.doc.page_info(page) else {
            return Vec::new();
        };
        self.marked
            .areas
            .iter()
            .enumerate()
            .filter(|(_, a)| a.page == page)
            .map(|(i, a)| {
                let r = page_rect_to_view(info, self.options.rotation, a.rect);
                RedactBox {
                    id: i as i32,
                    x: r.x,
                    y: r.y,
                    w: r.w,
                    h: r.h,
                }
            })
            .collect()
    }
}

/// Show the marks of the session. Called after every edit as well.
pub(crate) fn sync(win: &ViewerWindow, session: &mut Session) {
    let checking = session.look_again(win);
    let ui = win.global::<Redacting>();
    ui.set_checking(checking);
    ui.set_count(session.marked.areas.len() as i32);
    ui.set_lost(session.marked.lost() as i32);
    let marked = &session.marked;
    ui.set_over(marked.to_check(&marked.over));
    ui.set_unread(marked.to_check(&marked.unread));
    ui.set_pictures(marked.to_check(&marked.scans));
    ui.set_mostly_pictures(marked.to_check(&marked.stamped));
    ui.set_divided(marked.to_check(&marked.divided));
    ui.set_unchecked(marked.to_check(&marked.unchecked));
    ui.set_asks_lost(session.marked.asks_lost);
    ui.set_version(ui.get_version().wrapping_add(1));
    // A title can be added while the bar is open.
    if ui.get_open() && !session.doc.outline().is_empty() {
        ui.set_has_outline(true);
    }
    let asked = &session.marked.asked;
    ui.set_question_many(asked.len() > 1);
    let numbers: Vec<String> = asked.iter().map(|p| (p + 1).to_string()).collect();
    ui.set_question(numbers.join("; ").into());
}

/// A page as it is shown, or nothing when a part of it cannot be drawn.
fn drawn(doc: &Document, page: usize, scale: f64) -> Option<PagePicture> {
    let still = AtomicBool::new(false);
    let shown = render_checked(doc, page, scale as f32, RenderOptions::default(), &still).ok()?;
    (!shown.partial).then_some(PagePicture {
        width: shown.width,
        height: shown.height,
        rgba: shown.rgba,
    })
}

struct Pen {
    weak: slint::Weak<ViewerWindow>,
    state: Rc<RefCell<Session>>,
    installing: Arc<AtomicBool>,
}

impl Pen {
    /// The window, unless something is being made of the marks or an update is being installed.
    fn window(&self) -> Option<ViewerWindow> {
        self.weak.upgrade().filter(|win| {
            !self.installing.load(Ordering::SeqCst) && !win.global::<Redacting>().get_busy()
        })
    }

    fn change(&self, act: impl FnOnce(&mut Session) -> bool) -> bool {
        let Some(win) = self.window() else {
            return false;
        };
        let changed = {
            let mut s = self.state.borrow_mut();
            let changed = act(&mut s);
            sync(&win, &mut s);
            changed
        };
        // The copy in case the app stops holds the marks, too.
        win.global::<crate::Recover>().invoke_edited();
        changed
    }

    /// Mark the selected text, or nothing if there is none.
    fn add_selection(self: &Rc<Self>) -> bool {
        let Some(span) = self.state.borrow().selection else {
            return false;
        };
        let doc = Arc::clone(&self.state.borrow().doc);
        #[cfg(not(target_arch = "wasm32"))]
        if (2..=MOST_PAGES).contains(&span.pages().count()) {
            let pen = Rc::downgrade(self);
            return slint::spawn_local(async move {
                let source = Arc::clone(&doc);
                let areas = super::selection::worker(move || Self::prepare(&source, span))
                    .await
                    .flatten();
                let Some(pen) = pen.upgrade() else { return };
                {
                    let s = pen.state.borrow();
                    if !Arc::ptr_eq(&s.doc, &doc) || s.selection != Some(span) {
                        return;
                    }
                }
                pen.finish_selection(span, areas);
            })
            .is_ok();
        }
        self.finish_selection(span, Self::prepare(&doc, span))
    }

    #[tracing::instrument(level="debug",skip_all,fields(pages=span.pages().count()))]
    fn prepare(doc: &Document, span: super::selection::Span) -> Option<Vec<RedactArea>> {
        if span.pages().count() > MOST_PAGES {
            return None;
        }
        let mut areas = Vec::new();
        for page in span.pages() {
            let text = doc.page_text_without(page, &[]).ok()?;
            if text.truncated {
                return None;
            }
            if let Some(range) = span.on(page, text.text.len()) {
                let lines = text.selection_rects(range);
                areas.extend(
                    text_marks(doc, page, &lines)
                        .into_iter()
                        .map(|rect| RedactArea { page, rect }),
                );
            }
        }
        Some(areas)
    }

    fn finish_selection(
        &self,
        span: super::selection::Span,
        areas: Option<Vec<RedactArea>>,
    ) -> bool {
        let Some(areas) = areas else {
            if let Some(win) = self.window() {
                say(
                    &win,
                    failed(
                        &format!("The selected text can't be marked at once. Select {MOST_PAGES} pages at most, or mark the pages one by one."),
                        &format!("يتعذر تحديد النص المختار دفعة واحدة. اختر {MOST_PAGES} صفحة على الأكثر، أو حدد الصفحات واحدة واحدة."),
                    ),
                );
            }
            return false;
        };
        let added = self.change(|s| {
            s.selection = None;
            s.selection_anchor = None;
            s.marked.add(areas)
        });
        // The marks take the place of the selection.
        if let Some(win) = self.weak.upgrade() {
            redraw(&win, Some(span), self.state.borrow().selection);
        }
        added
    }

    /// Mark the selected text or the search result that is showing.
    fn add_at_once(self: &Rc<Self>) -> bool {
        self.add_selection()
            || self.change(|s| {
                let Some(m) = s.active_match.and_then(|i| s.matches.get(i)).cloned() else {
                    return false;
                };
                let areas = s.text_areas(m.page, &[(m.start, m.end)], false);
                s.marked.add(areas)
            })
    }

    fn start(self: &Rc<Self>) {
        let Some(win) = self.window() else { return };
        let ui = win.global::<Redacting>();
        if !ui.get_available() || win.get_pages() == 0 {
            return;
        }
        {
            let s = self.state.borrow();
            if !s.edit.can_protect() {
                say(
                    &win,
                    failed(
                        "The author of this file limits what may be done with it, so nothing can be blacked out here.",
                        "وضع صاحب هذا الملف قيودًا على استخدامه، لذلك لا يمكن حجب شيء منه هنا.",
                    ),
                );
                return;
            }
            let signatures = &s.edit.base_document().security_report().signatures;
            ui.set_signed(!signatures.is_empty());
            let Extras {
                outline,
                attachments,
                hidden,
            } = extras(&s.doc);
            ui.set_has_outline(if s.projected_titles {
                !s.doc.outline().is_empty()
            } else {
                outline
            });
            ui.set_has_attachments(attachments);
            ui.set_keep_outline(false);
            ui.set_keep_attachments(false);
            ui.set_has_hidden(hidden);
            ui.set_keep_hidden(false);
        }
        ui.set_report("".into());
        ui.set_open(true);
        win.global::<Markup>().set_tool(TOOL);
        self.add_at_once();
    }

    fn close(&self) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        win.global::<Redacting>().set_open(false);
        let marks = win.global::<Markup>();
        if marks.get_tool() == TOOL {
            marks.set_tool(0);
        }
    }
}

/// Wire the marks of `win` to its session.
pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>, installing: &Arc<AtomicBool>) {
    let ui = win.global::<Redacting>();
    let pen = Rc::new(Pen {
        weak: win.as_weak(),
        state: Rc::clone(state),
        installing: Arc::clone(installing),
    });
    let p = Rc::clone(&pen);
    ui.on_boxes(move |page, _| {
        let boxes = p.state.borrow().boxes_to_black_out(page.max(0) as usize);
        Rc::new(VecModel::from(boxes)).into()
    });
    let p = Rc::clone(&pen);
    ui.on_start(move || p.start());
    let p = Rc::clone(&pen);
    ui.on_close(move || p.close());
    let p = Rc::clone(&pen);
    ui.on_mark(move || {
        if p.add_at_once() {
            return;
        }
        if let Some(win) = p.window() {
            let marks = win.global::<Markup>();
            marks.set_tool(if marks.get_tool() == TOOL { 0 } else { TOOL });
        }
    });
    let p = Rc::clone(&pen);
    ui.on_mark_found(move || {
        // Mark all must never silently use just the first pages of a live search.
        if p.window().is_some_and(|w| w.get_search_busy()) { return; }
        if p.state.borrow().last_query.trim().is_empty() {
            if let Some(win) = p.window() {
                win.set_status(
                    if win.get_rtl() {
                        "ابحث عن شيء أولًا، ثم حدد نتائجه."
                    } else {
                        "Search for something first, then mark its results."
                    }
                    .into(),
                );
            }
            return;
        }
        let (mut nothing, mut found_none) = (false, false);
        p.change(|s| {
            let (areas, divided) = s.found_areas();
            let places = &s.marked.places;
            let ids = |pages: &[usize]| -> Vec<u64> {
                let pages = pages.iter().filter_map(|page| places.get(*page));
                pages.map(PagePlace::id).collect()
            };
            let (unsure, unchecked) = (ids(&divided.unsure), ids(&divided.unchecked));
            s.marked.divided.extend(unsure);
            s.marked.unchecked.extend(unchecked);
            nothing = areas.is_empty();
            found_none = s.matches.is_empty();
            s.marked.looked = true;
            s.marked.add(areas)
        });
        if let Some(win) = p.window().filter(|_| nothing || found_none) {
            // The search found nothing, but there are marks now: it must not say so any longer.
            let status = if nothing {
                p.state.borrow().format_search_status(win.get_rtl())
            } else {
                String::new()
            };
            win.set_status(status.into());
        }
        let capped = p.state.borrow().matches_capped;
        if let Some(win) = p.window().filter(|_| capped) {
            say(
                &win,
                failed(
                    "The search has more results than can be shown. Only those shown are marked, so search again in the new file.",
                    "نتائج البحث أكثر مما يمكن عرضه، وقد حُدد المعروض منها فقط. ابحث مرة أخرى في الملف الجديد.",
                ),
            );
        }
    });
    let p = Rc::clone(&pen);
    ui.on_read_again(move || {
        if let Some(win) = p.weak.upgrade() {
            sync(&win, &mut p.state.borrow_mut());
        }
    });
    let p = Rc::clone(&pen);
    ui.on_add_dragged(move || {
        p.add_selection();
    });
    let p = Rc::clone(&pen);
    ui.on_add_area(move |page, x0, y0, x1, y1| {
        let page = page.max(0) as usize;
        p.change(|s| match s.page_rect(page, (x0, y0), (x1, y1)) {
            Ok(rect) if rect.w >= MIN_AREA && rect.h >= MIN_AREA => {
                s.marked.add(vec![RedactArea { page, rect }])
            }
            _ => false,
        });
    });
    let p = Rc::clone(&pen);
    ui.on_remove(move |i| {
        p.change(|s| {
            s.marked.remove(usize::try_from(i).unwrap_or(usize::MAX));
            true
        });
    });
    let p = Rc::clone(&pen);
    ui.on_undo(move || {
        p.change(|s| {
            s.marked.undo();
            true
        });
    });
    ui.on_clear(move || {
        pen.change(|s| {
            s.marked.clear();
            true
        });
    });
    sync(win, &mut state.borrow_mut());
}

fn refused(why: &RedactError) -> Said {
    match why {
        RedactError::Nothing => failed("Mark what to black out first.", "حدد أولًا ما تريد حجبه."),
        // The bar asks what to do with them.
        RedactError::Unreadable(_) => failed(
            "Some pages need your answer first. No file was made.",
            "بعض الصفحات تحتاج إلى جوابك أولًا. لم يُنشأ أي ملف.",
        ),
        RedactError::NotDrawn(page) => {
            let n = page + 1;
            failed(
                &format!("Page {n} can't become a picture either, because a part of it can't be shown. No file was made."),
                &format!("لا يمكن أن تصبح الصفحة {n} صورة أيضًا، لأن جزءًا منها يتعذر عرضه. لم يُنشأ أي ملف."),
            )
        }
        RedactError::TooLarge => failed(
            "This file has parts that unpack to more than Wathaeq can read safely, so nobody could be sure that everything marked is gone. Nothing was blacked out, and no file was made.",
            "في هذا الملف أجزاء يزيد حجمها بعد فك ضغطها على ما يستطيع وثائق قراءته بأمان، فلا يمكن التأكد من حذف كل ما حُدد. لم يُحجب شيء، ولم يُنشأ أي ملف.",
        ),
        RedactError::Unsure(page) => {
            let n = page + 1;
            failed(
                &format!("Page {n} didn't come out right when the new file was checked. No file was made."),
                &format!("لم تظهر الصفحة {n} كما يجب عند فحص الملف الجديد. لم يُنشأ أي ملف."),
            )
        }
        RedactError::Other(Error::EncryptionUnsupported(_)) => failed(
            "This file is locked in a way that doesn't allow a changed copy. No file was made.",
            "هذا الملف مقفل بطريقة لا تسمح بإنشاء نسخة معدّلة. لم يُنشأ أي ملف.",
        ),
        other => failed(
            &format!("Nothing could be blacked out, and no file was made ({other})."),
            "تعذّر الحجب، ولم يُنشأ أي ملف.",
        ),
    }
}

/// What was taken out, and what the person should still look at.
fn report(name: &str, done: &Redacted, options: &RedactOptions, had: Extras, rtl: bool) -> String {
    let Counts {
        letters,
        pictures,
        whole_pictures,
        drawings,
        whole_drawings,
        comments,
        fields,
        emptied,
        outside,
        through,
        attachments,
        flat_pages,
        hidden,
        layers,
    } = done.counts;
    let kinds = [
        (letters, "letters", "الحروف"),
        (pictures, "pictures", "الصور"),
        (drawings, "drawings", "الرسوم"),
        (comments, "comments and links", "التعليقات والروابط"),
        (fields, "form fields", "حقول النموذج"),
        (attachments, "attached files", "الملفات المرفقة"),
    ];
    let list: Vec<String> = kinds
        .into_iter()
        .filter(|(n, ..)| *n > 0)
        .map(|(n, en, ar)| format!("{}: {n}", if rtl { ar } else { en }))
        .collect();
    let list = list.join(if rtl { "، " } else { ", " });
    let mut text = match (rtl, list.is_empty()) {
        (false, true) if through > 0 || flat_pages > 0 => format!("Saved as {name}."),
        (true, true) if through > 0 || flat_pages > 0 => format!("حُفظ الملف باسم {name}."),
        (false, false) => format!("Saved as {name}. Removed: {list}."),
        (true, false) => format!("حُفظ الملف باسم {name}. حُذف منه: {list}."),
        (false, true) => {
            format!("Saved as {name}. There was nothing under the marks to remove, so they are only black boxes.")
        }
        (true, true) => {
            format!("حُفظ الملف باسم {name}. لم يكن تحت التحديدات ما يُحذف، فهي مربعات سوداء فقط.")
        }
    };
    let mut add = |on: bool, en: &str, ar: &str| {
        if on {
            text.push(' ');
            text.push_str(if rtl { ar } else { en });
        }
    };
    add(
        flat_pages > 0,
        &format!("Pages that are pictures now: {flat_pages}."),
        &format!("عدد الصفحات التي صارت صورًا: {flat_pages}."),
    );
    add(
        through > 0,
        "Surfaces or lines that go on beyond a mark stay under its black box.",
        "بقيت تحت المربع الأسود مساحات أو خطوط تمتد خارج التحديد.",
    );
    add(
        whole_pictures > 0,
        "A picture that can't be changed in part was removed whole.",
        "حُذفت كاملةً صورة لا يمكن تغيير جزء منها.",
    );
    add(
        whole_drawings > 0,
        "A drawing that was only partly marked was removed whole.",
        "حُذف كاملًا رسم حُدد جزء منه فقط.",
    );
    add(
        emptied > 0,
        "A removed form field is also shown in another place, where it is empty now.",
        "يظهر حقل مما حُذف في موضع آخر أيضًا، وقد أُفرغ هناك.",
    );
    add(
        outside > 0,
        "What lay outside the visible part of these pages was removed too.",
        "حُذف أيضًا ما كان خارج الجزء الظاهر من هذه الصفحات.",
    );
    add(
        hidden > 0,
        &format!("Hidden form fields and comments that were removed or emptied: {hidden}."),
        &format!("عدد الحقول والتعليقات المخفية التي حُذفت أو أُفرغت: {hidden}."),
    );
    add(
        layers > 0,
        &format!("Hidden layers whose contents were removed: {layers}."),
        &format!("عدد الطبقات المخفية التي حُذف محتواها: {layers}."),
    );
    add(
        done.elsewhere,
        "A removed picture or drawing is also used in another place of the file, where it stays.",
        "توجد صورة أو رسم مما حُذف في موضع آخر من الملف، وهو باقٍ هناك.",
    );
    let [en, ar] = super::parts::UNCLEAR;
    add(done.unclear, en, ar);
    add(
        true,
        "The new file has no title, author, scripts or reading structure for screen readers.",
        "ليس في الملف الجديد عنوان ولا اسم مؤلف ولا نصوص برمجية ولا بنية قراءة لقارئات الشاشة.",
    );
    add(
        had.outline && !options.keep_outline,
        "It has no outline.",
        "وليس فيه فهرس.",
    );
    add(
        true,
        "Look through it before you share it.",
        "راجعه قبل مشاركته.",
    );
    add(
        had.outline && options.keep_outline,
        "Its outline was kept and not searched.",
        "أُبقي فهرسه ولم يُفحص.",
    );
    add(
        had.attachments && options.keep_attachments,
        "Its attached files were kept and not searched.",
        "أُبقيت ملفاته المرفقة ولم تُفحص.",
    );
    add(
        had.hidden && options.keep_hidden,
        "Its hidden layers, form fields and comments were kept and not searched.",
        "أُبقيت طبقاته وحقوله وتعليقاته المخفية ولم تُفحص.",
    );
    text
}

type Made = std::result::Result<(PathBuf, Redacted), Failed>;

enum Failed {
    /// These pages need an answer.
    Ask(Vec<usize>),
    Say(Said),
}

/// What is being made, and from what.
struct Running {
    source: PathBuf,
    state: Rc<RefCell<Session>>,
    areas: Vec<RedactArea>,
    options: RedactOptions,
    had: Extras,
}

struct Maker {
    tabs: std::rc::Weak<TabSet>,
    weak: slint::Weak<ViewerWindow>,
    writer: Arc<dyn PartsWriter>,
    running: RefCell<Option<Running>>,
    made: Arc<Mutex<Option<Made>>>,
}

impl Maker {
    fn apply(&self) -> std::result::Result<(), Option<Said>> {
        let win = self.weak.upgrade().ok_or(None)?;
        let tabs = self.tabs.upgrade().ok_or(None)?;
        let ui = win.global::<Redacting>();
        if ui.get_busy() {
            return Err(None);
        }
        let (source, state) = tabs.showing().ok_or(None)?;
        if win.invoke_finish_typing() || !win.global::<Markup>().get_question().is_empty() {
            return Err(None);
        }
        let consent = win.get_allow_decrypt_save();
        let (doc, areas, protection, pictures) = {
            let mut s = state.borrow_mut();
            let protection = s.edit.protection().cloned();
            if s.edit.requires_decrypt_consent() && !consent && protection.is_none() {
                return Err(Some(failed(
                    "This file is encrypted and the new file would not be. Give it a password with “File password”, or turn on “Confirm saving an unencrypted Compact copy”.",
                    "هذا الملف مشفّر، والملف الجديد لن يكون مشفّرًا. عيّن له كلمة مرور من «كلمة مرور للملف»، أو فعّل «تأكيد حفظ نسخة غير مشفرة بوضع مضغوط».",
                )));
            }
            s.sync_live_document()
                .map_err(|err| Some(refused(&err.into())))?;
            // Said once more, because something may not be marked any more.
            let lost = s.marked.lost() > 0 && !s.marked.without_lost;
            s.marked.asks_lost = lost && !s.marked.areas.is_empty();
            sync(&win, &mut s);
            // The bar says so. Its pages to look at come before the new file.
            if s.marked.asks_lost || ui.get_checking() {
                return Err(None);
            }
            let pictures = s.marked.pictures.clone();
            (
                s.output_document()
                    .map_err(|err| Some(refused(&err.into())))?,
                s.marked.areas.clone(),
                protection,
                pictures,
            )
        };
        if areas.is_empty() {
            return Err(Some(refused(&RedactError::Nothing)));
        }
        let had = extras(&doc);
        // Pages that were added since the bar was opened can bring more.
        if had.outline && !ui.get_has_outline()
            || had.attachments && !ui.get_has_attachments()
            || had.hidden && !ui.get_has_hidden()
        {
            ui.set_has_outline(had.outline);
            ui.set_has_attachments(had.attachments);
            ui.set_has_hidden(had.hidden);
            return Err(Some(failed(
                "The file has more parts now that aren't searched. Choose which to keep, and try again. No file was made.",
                "في الملف الآن أجزاء أخرى لا يُبحث فيها. اختر ما تريد إبقاءه ثم أعد المحاولة. لم يُنشأ أي ملف.",
            )));
        }
        let options = RedactOptions {
            // A choice counts only if it was on the screen.
            keep_outline: ui.get_keep_outline() && ui.get_has_outline(),
            keep_attachments: ui.get_keep_attachments() && ui.get_has_attachments(),
            keep_hidden: ui.get_keep_hidden() && ui.get_has_hidden(),
            pictures,
            allow_decrypt: consent || protection.is_some(),
        };
        ui.set_report("".into());
        ui.set_busy(true);
        win.set_error_text("".into());
        win.set_status("".into());
        self.running.replace(Some(Running {
            source: source.clone(),
            state,
            areas: areas.clone(),
            options: options.clone(),
            had,
        }));
        // An update waits until the file is written.
        let stop = Arc::<AtomicBool>::default();
        let flight = ExportFlightGuard::enter(tabs.exports(), &stop);
        let writer = Arc::clone(&self.writer);
        let made = Arc::clone(&self.made);
        let weak = self.weak.clone();
        let spawned = std::thread::Builder::new()
            .name("wathaeq-redact".into())
            .spawn(move || {
                // Whatever happens, the window must not wait for ever.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let new = redact(doc, &areas, protection, &options, Some(&drawn)).map_err(
                        |e| match e {
                            RedactError::Unreadable(pages) => Failed::Ask(pages),
                            e => Failed::Say(refused(&e)),
                        },
                    )?;
                    if stop.load(Ordering::Relaxed) {
                        return Err(Failed::Say(done(
                            "Stopped. No file was made.".into(),
                            "أُوقف العمل، ولم يُنشأ أي ملف.".into(),
                        )));
                    }
                    match writer.redacted(&source, &new.bytes) {
                        Ok(path) => Ok((path, new)),
                        Err(err) => Err(Failed::Say(not_written(&err))),
                    }
                }))
                .unwrap_or_else(|_| Err(Failed::Say(refused(&RedactError::Unsure(areas[0].page)))));
                if let Ok(mut slot) = made.lock() {
                    *slot = Some(result);
                }
                drop(flight);
                let _ = weak.upgrade_in_event_loop(|win| {
                    win.global::<Redacting>().invoke_finished();
                });
            });
        if spawned.is_err() {
            ui.set_busy(false);
            self.running.replace(None);
            return Err(Some(failed(
                "The new file couldn't be made: the computer is too busy.",
                "تعذّر إنشاء الملف الجديد لأن الجهاز مشغول.",
            )));
        }
        Ok(())
    }

    fn finished(&self) {
        let (Some(win), Some(tabs)) = (self.weak.upgrade(), self.tabs.upgrade()) else {
            return;
        };
        // The question about closing is about the file that shows. The window calls again when it
        // is over.
        if crate::close::holds(&win) {
            return self.used(&win, &tabs);
        }
        let made = self.made.lock().ok().and_then(|mut slot| slot.take());
        let Some(made) = made else { return };
        let Some(running) = self.running.take() else {
            return;
        };
        let ui = win.global::<Redacting>();
        ui.set_busy(false);
        let (path, new) = match made {
            Ok(made) => made,
            Err(Failed::Say(said)) => return say(&win, said),
            Err(Failed::Ask(pages)) => return self.ask(&win, &tabs, &running, pages),
        };
        // Marks that were done with, unless they were changed meanwhile.
        {
            let mut s = running.state.borrow_mut();
            if s.marked.areas == running.areas {
                s.marked.done();
            }
        }
        let still = tabs.path().as_ref() == Some(&running.source);
        if still {
            sync(&win, &mut running.state.borrow_mut());
            // The marks are done with, so nobody is asked about them later.
            win.global::<crate::Recover>().invoke_edited();
            ui.invoke_close();
            // Whoever is reading another file by now is not taken away from it.
            tabs.open(path.clone());
        }
        win.set_error_text("".into());
        let name = name_of(&path);
        let said = report(&name, &new, &running.options, running.had, win.get_rtl());
        ui.set_report(said.into());
    }

    /// The new file is there, so its marks are no reason to stay any more, while the rest waits.
    fn used(&self, win: &ViewerWindow, tabs: &Rc<TabSet>) {
        let is_made = |made: &Option<Made>| matches!(made, Some(Ok(_)));
        if !self.made.lock().is_ok_and(|made| is_made(&made)) {
            return;
        }
        if let Some(running) = self.running.borrow().as_ref() {
            let mut s = running.state.borrow_mut();
            if s.marked.areas != running.areas {
                return;
            }
            s.marked.done();
            if tabs.path().as_ref() == Some(&running.source) {
                sync(win, &mut s);
            }
            drop(s);
            win.global::<crate::Recover>().invoke_edited();
        }
        crate::close::left_out_changed(win);
    }

    /// The marks stay, and their bar asks about the pages when they are shown again.
    fn ask(&self, win: &ViewerWindow, tabs: &Rc<TabSet>, running: &Running, pages: Vec<usize>) {
        let still = tabs.path().as_ref() == Some(&running.source);
        let mut s = running.state.borrow_mut();
        // Without the same marks the answer would be about something else.
        let same = s.marked.areas == running.areas;
        if same {
            s.marked.asked = pages.into_iter().collect();
        }
        if still {
            sync(win, &mut s);
        }
        drop(s);
        if !still || !same {
            say(win, refused(&RedactError::Unreadable(Vec::new())));
        }
    }

    /// Everything is marked although marks were removed, or the person goes back to the marks.
    fn answer_lost(&self, yes: bool) -> std::result::Result<(), Option<Said>> {
        let win = self.weak.upgrade().ok_or(None)?;
        let tabs = self.tabs.upgrade().ok_or(None)?;
        let (_, state) = tabs.showing().ok_or(None)?;
        {
            let mut s = state.borrow_mut();
            if !std::mem::take(&mut s.marked.asks_lost) {
                return Err(None);
            }
            s.marked.without_lost = yes;
            sync(&win, &mut s);
        }
        if yes {
            self.apply()
        } else {
            Ok(())
        }
    }

    fn answer(&self, yes: bool) -> std::result::Result<(), Option<Said>> {
        let win = self.weak.upgrade().ok_or(None)?;
        let tabs = self.tabs.upgrade().ok_or(None)?;
        let (_, state) = tabs.showing().ok_or(None)?;
        if win.global::<Redacting>().get_busy() {
            return Err(None);
        }
        {
            let mut s = state.borrow_mut();
            let asked = std::mem::take(&mut s.marked.asked);
            if yes {
                s.marked.pictures.extend(asked);
            }
            sync(&win, &mut s);
        }
        if yes {
            self.apply()
        } else {
            Ok(())
        }
    }
}

/// Let the window make copies without what is marked, written by `writer`.
pub(crate) fn set_writer(tabs: &Rc<TabSet>, win: &ViewerWindow, writer: Arc<dyn PartsWriter>) {
    let maker = Rc::new(Maker {
        tabs: Rc::downgrade(tabs),
        weak: win.as_weak(),
        writer,
        running: RefCell::default(),
        made: Arc::default(),
    });
    let ui = win.global::<Redacting>();
    ui.set_available(true);
    let m = Rc::clone(&maker);
    ui.on_apply(move || {
        if let (Err(Some(said)), Some(win)) = (m.apply(), m.weak.upgrade()) {
            say(&win, said);
        }
    });
    let m = Rc::clone(&maker);
    ui.on_answer(move |yes| {
        if let (Err(Some(said)), Some(win)) = (m.answer(yes), m.weak.upgrade()) {
            say(&win, said);
        }
    });
    let m = Rc::clone(&maker);
    ui.on_answer_lost(move |yes| {
        if let (Err(Some(said)), Some(win)) = (m.answer_lost(yes), m.weak.upgrade()) {
            say(&win, said);
        }
    });
    ui.on_finished(move || maker.finished());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(n: u8) -> RedactArea {
        RedactArea {
            page: 0,
            rect: Rect {
                x: f32::from(n),
                y: 0.0,
                w: 5.0,
                h: 5.0,
            },
        }
    }

    #[test]
    fn one_press_takes_back_what_one_press_marked() {
        let mut marked = Marked::default();
        assert!(marked.add(vec![area(1)]));
        assert!(marked.add(vec![area(2), area(3), area(1)]));
        assert!(!marked.add(vec![area(2)]));
        marked.remove(1);
        assert_eq!(marked.areas, [area(1), area(3)]);
        marked.undo();
        assert_eq!(marked.areas, [area(1)]);
        marked.undo();
        marked.undo();
        assert!(marked.areas.is_empty());
    }

    #[test]
    fn a_picture_that_goes_takes_only_the_marks_of_its_pages() {
        let sample = include_bytes!("../../docs/samples/agreement-en.pdf").to_vec();
        let mut edit = EditSession::open(sample, wathaeq_core::Limits::standalone()).unwrap();
        let size = wathaeq_core::PageSize::A4;
        edit.insert_blank_pages(0, 1, size).unwrap();
        let picture = wathaeq_core::WatermarkConfig {
            content: WatermarkContent::Image {
                bytes: include_bytes!("../tests/library.jpg").to_vec(),
            },
            pages: Some(vec![1]),
            ..Default::default()
        };
        edit.add_overlay(OverlayLayer::Watermark(picture)).unwrap();
        let old = edit.live_document().unwrap();
        let mut marked = Marked::on(&edit);
        let other = RedactArea { page: 1, ..area(1) };
        marked.add(vec![area(1), other]);
        edit.remove_overlays(false).unwrap();
        let new = edit.live_document().unwrap();
        marked.follow(&edit, &old, &new);
        assert_eq!(
            (marked.areas.as_slice(), marked.lost()),
            (&[area(1)][..], 1)
        );
    }
}

#[cfg(test)]
mod print_equivalence {
    use super::*;

    // Frozen pre-optimization predicate. Keep independent of the fast path.
    fn original(mark: Rect, old: &PageText, new: &PageText) -> bool {
        if old.truncated || new.truncated {
            return false;
        }
        let near = |a: Rect, b: Rect| {
            let pairs = [(a.x, b.x), (a.y, b.y), (a.w, b.w), (a.h, b.h)];
            pairs.iter().all(|(a, b)| (a - b).abs() < 0.1)
        };
        let meet = |a: Rect, b: Rect| {
            a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
        };
        let is_blank = |text: &PageText, glyph: &GlyphBox| {
            let letter = text.text.get(glyph.byte_start..glyph.byte_end);
            letter.is_some_and(|l| !l.is_empty() && l.trim().is_empty())
        };
        // The same letter at the same place.
        let is_in = |text: &PageText, from: &PageText, glyph: &GlyphBox| {
            let letter = from.text.get(glyph.byte_start..glyph.byte_end);
            text.glyphs.iter().any(|other| {
                near(glyph.rect, other.rect)
                    && text.text.get(other.byte_start..other.byte_end) == letter
            })
        };
        let touched = old.glyphs.iter();
        let touched: Vec<&GlyphBox> = touched
            .filter(|g| meet(g.rect, mark) && !is_blank(old, g))
            .collect();
        // A letter that is this close belongs to the same words, whichever way they run.
        let around: Vec<Rect> = touched
            .iter()
            .map(|g| {
                let (r, by) = (g.rect, g.rect.w.max(g.rect.h));
                Rect {
                    x: r.x - by,
                    y: r.y - by,
                    w: r.w + 2. * by,
                    h: r.h + 2. * by,
                }
            })
            .collect();
        let mut close = new.glyphs.iter().filter(|g| {
            let next = around.iter().any(|around| meet(*around, g.rect));
            next && !is_blank(new, g)
        });
        touched.iter().all(|g| is_in(new, old, g)) && close.all(|g| is_in(old, new, g))
    }
    #[test]
    fn filtering_agrees_with_checking_every_letter() {
        let rect = |x, y| Rect { x, y, w: 5., h: 8. };
        let page = |word: &str, dx: f32, y: f32| PageText {
            text: word.into(),
            glyphs: word
                .char_indices()
                .enumerate()
                .map(|(i, (byte_start, c))| GlyphBox {
                    byte_start,
                    byte_end: byte_start + c.len_utf8(),
                    rect: rect(i as f32 * 6. + dx, y),
                })
                .collect(),
            ..Default::default()
        };
        let old = page("AB Cد", 0., 10.);
        for word in ["", "AB Cد", "AB CدE", "AB Xد", "A  Cد", "XAB Cد"] {
            for dx in [0., 0.09, 0.1, -6., 80.] {
                for y in [10., 11., 80.] {
                    let mut new = page(word, dx, y);
                    for x in -1..40 {
                        let mark = rect(x as f32, 10.);
                        assert_eq!(same_print(mark, &old, &new), original(mark, &old, &new));
                    }
                    new.truncated = true;
                    assert!(!same_print(rect(0., 90.), &old, &new));
                }
            }
        }
        let checks: Vec<_> = (0..500).map(|i| (i, i)).collect();
        let keep = compare_marks(&checks, |(i, _)| i % 3 != 0);
        assert_eq!(keep, (0..500).map(|i| i % 3 != 0).collect::<Vec<_>>());
    }
}
