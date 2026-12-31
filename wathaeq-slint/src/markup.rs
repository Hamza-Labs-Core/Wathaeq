// SPDX-License-Identifier: MPL-2.0
//! Highlights and notes in the window: what the [`Session`] knows about them, and the wiring
//! of the tool bar and the list at the side.

use super::{
    page_rect_to_view,
    save_as::{self, take_chosen, with_target, LateSave, Later, SaveTarget},
    selection::{Span, MOST_PAGES},
    view_to_page, MarkBox, MarkCard, Markup, Pixels, RefreshReader, Session, Signing, ViewerWindow,
};
use slint::{Color, ComponentHandle, Model, SharedString, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wathaeq_core::marks::Drawing;
use wathaeq_core::{
    EditNotice, EditSession, Error, FieldId, FieldValue, Mark, MarkId, MarkKind, NewMark, Quad,
    Rect, Result, ReviewState, SignPicture, NOTE_SIZE,
};

/// Smallest free area worth marking, in points.
const MIN_AREA: f32 = 3.0;
/// Longest piece of marked text shown on a card, in characters.
const EXCERPT: usize = 160;
/// Time spent per pass on finding what existing marks cover.
const EXCERPT_BUDGET: Duration = Duration::from_millis(30);

/// The part of a [`Session`] that belongs to comments.
#[derive(Default)]
pub(crate) struct MarkState {
    list: Vec<Mark>,
    visible: Vec<usize>,
    capped: bool,
    listed_revision: Option<u64>,
    selected: Option<MarkId>,
    /// The comment a reply is being written to. The editor then holds the reply.
    replying: Option<MarkId>,
    /// The comment in the editor and the words it was last given.
    edited: Option<(MarkId, String)>,
    /// Marked areas never move, so what they cover is read once.
    excerpts: HashMap<MarkId, String>,
    /// Per page: which marks it shows, in which colours.
    looks: Vec<u64>,
    /// The live document has the base file's pages in their places.
    untouched: bool,
    base: std::sync::Weak<wathaeq_core::Document>,
    /// Last picture of a page whose marks changed, shown until the new one is ready.
    pub(crate) stale: HashMap<(usize, bool), Pixels>,
}

/// Seconds since 1970, in UTC.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Year, month and day of a number of days since 1970 (Howard Hinnant's algorithm).
pub(crate) fn civil(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year as i32, month as u32, day as u32)
}

pub(crate) fn today() -> (i32, u32, u32) {
    civil(now().div_euclid(86_400))
}

/// Current time as a PDF date in UTC.
pub(crate) fn pdf_date() -> String {
    let now = now();
    let (year, month, day) = civil(now.div_euclid(86_400));
    let rest = now.rem_euclid(86_400);
    format!(
        "D:{year:04}{month:02}{day:02}{:02}{:02}{:02}Z",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// `2026-12-23` out of `D:20261223101500Z`, or nothing for anything else.
fn day(date: &str) -> String {
    let d = date.strip_prefix("D:").unwrap_or(date);
    match (d.get(..4), d.get(4..6), d.get(6..8)) {
        (Some(y), Some(m), Some(day)) if d.as_bytes()[..8].iter().all(u8::is_ascii_digit) => {
            format!("{y}-{m}-{day}")
        }
        _ => String::new(),
    }
}

fn tool_kind(tool: i32) -> Option<MarkKind> {
    Some(match tool {
        1 => MarkKind::Highlight,
        2 => MarkKind::Underline,
        3 => MarkKind::StrikeOut,
        4 => MarkKind::Note,
        15 => MarkKind::Caret,
        16 => MarkKind::ReplaceText,
        17 => MarkKind::Squiggly,
        _ => return None,
    })
}

pub(crate) fn kind_id(kind: MarkKind) -> i32 {
    match kind {
        MarkKind::Highlight => 1,
        MarkKind::Underline => 2,
        MarkKind::StrikeOut => 3,
        MarkKind::Note => 4,
        MarkKind::TextBox => 5,
        MarkKind::Other => 6,
        MarkKind::Signature => 7,
        MarkKind::Ink => 8,
        MarkKind::Line => 9,
        MarkKind::Arrow => 10,
        MarkKind::Rectangle => 11,
        MarkKind::Oval => 12,
        MarkKind::Callout => 13,
        MarkKind::Stamp => 14,
        MarkKind::Caret => 15,
        MarkKind::ReplaceText => 16,
        MarkKind::Squiggly => 17,
        MarkKind::Distance => 18,
        MarkKind::Perimeter => 19,
        MarkKind::Area => 20,
        MarkKind::FileAttachment => 21,
    }
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

fn new_mark(kind: MarkKind, quads: Vec<Quad>, color: [u8; 3], author: &str) -> NewMark {
    NewMark {
        kind,
        quads,
        color,
        text: String::new(),
        author: author.trim().to_string(),
        date: pdf_date(),
    }
}

fn caret_rect(info: wathaeq_core::PageInfo, x: f32, y: f32) -> Rect {
    let w = info.width.min(10.);
    let h = info.height.min(8.);
    Rect {
        x: (x - w * 0.5).clamp(0., info.width - w),
        y: (y - 1.).clamp(0., info.height - h),
        w,
        h,
    }
}

fn focus_proof_editor(win: &ViewerWindow) {
    let ui = win.global::<Markup>();
    ui.set_open(true);
    ui.set_tool(0);
    ui.set_focus_editor(ui.get_focus_editor().wrapping_add(1).max(1));
}

struct Prepared {
    marks: Vec<(usize, NewMark)>,
    excerpts: Vec<String>,
}

impl Session {
    /// Every comment in the document, in page order.
    pub fn comments(&mut self) -> &[Mark] {
        let revision = self.edit.revision();
        if self.markup.listed_revision != Some(revision) {
            let (list, capped) = self.edit.marks();
            self.markup.list = list;
            self.markup.capped = capped;
            self.markup.listed_revision = Some(revision);
            if let Some(id) = self.markup.selected {
                if !self.markup.list.iter().any(|m| m.id == id) {
                    self.markup.selected = None;
                }
            }
            if self.markup.replying.is_some() && self.markup.replying != self.markup.selected {
                self.stop_reply();
            }
        }
        &self.markup.list
    }

    /// Where the text comments of a page are, in the page's own space.
    pub(crate) fn text_comment_quads(&self, page: usize) -> Vec<Quad> {
        self.markup
            .list
            .iter()
            .filter(|m| {
                m.page == page
                    && matches!(
                        m.kind,
                        MarkKind::TextBox | MarkKind::Callout | MarkKind::Stamp
                    )
                    && !m.text.trim().is_empty()
            })
            .flat_map(|m| m.quads.iter().copied())
            .collect()
    }

    /// The selected comment.
    pub fn selected_comment(&self) -> Option<MarkId> {
        self.markup.selected
    }

    /// Select a comment, or none.
    pub fn select_comment(&mut self, id: Option<MarkId>) {
        self.stop_reply();
        self.markup.selected = id;
    }

    /// What waits for an answer and would change the document.
    pub(crate) fn waiting(&self) -> Vec<Action> {
        let pending = self.pending.borrow();
        let changes = |a: &&Action| {
            !matches!(
                a,
                Action::Save(..) | Action::Write(..) | Action::Rewrite(..)
            )
        };
        pending.iter().filter(changes).cloned().collect()
    }

    /// The document as its copy keeps it while nothing waits for an answer.
    pub(crate) fn to_keep(&self) -> EditSession {
        let mut copy = self.edit.snapshot();
        copy.set_pending_marks(self.marked.to_keep());
        copy
    }

    /// The document as its copy keeps it, in case the app stops: with the words that wait for
    /// the answer to a question. This document stays as it is, and so does the question. `None`
    /// when that is nothing more than the file has. Also whether all that waits is in there.
    pub(crate) fn with_waiting(&mut self, author: &str) -> (Option<EditSession>, bool) {
        let mut copy = self.to_keep();
        let before = copy.revision();
        let mut whole = true;
        for action in self.waiting() {
            let date = pdf_date();
            whole &= match &action {
                Action::Fill(id, value) => {
                    let filled = copy.fill_field(*id, value.clone(), super::forms::font());
                    matches!(filled, Ok(Ok(_)))
                }
                Action::Text(id, text) => copy.edit_mark(*id, None, Some(text), &date).is_ok(),
                Action::Recolor(id, color) => {
                    copy.edit_mark(*id, Some(*color), None, &date).is_ok()
                }
                Action::Reply(to, text) => copy.add_reply(*to, text, author.trim(), &date).is_ok(),
                Action::State(id, state) => copy
                    .set_review_state(*id, *state, author.trim(), &date)
                    .is_ok(),
                Action::Type(..) | Action::Retype(..) => {
                    self.write_into(&mut copy, &action, author)
                }
                // Nobody agreed yet to clear the form or delete a comment. The others are one
                // click, and nothing that was typed: they are made from what is selected.
                _ => false,
            };
        }
        let has_work = self.edit.is_dirty() || self.marked.is_unused() || copy.revision() != before;
        (has_work.then_some(copy), whole)
    }

    /// Leave the reply that is being written.
    fn stop_reply(&mut self) {
        if self.markup.replying.take().is_some() {
            // The next words in the editor are other ones.
            self.markup.edited = None;
        }
    }

    /// Answer a comment, and select the answer.
    fn reply(&mut self, to: MarkId, text: &str, author: &str) -> Result<bool> {
        let id = self.edit.add_reply(to, text, author.trim(), &pdf_date())?;
        self.select_comment(Some(id));
        Ok(true)
    }

    /// Replace the live document after an edit. Returns whether only comments changed, in
    /// which case the pictures of the other pages were kept.
    pub(crate) fn note_live_change(&mut self) -> bool {
        let pages = self.doc.page_count();
        let mut looks = vec![0u64; pages];
        for m in self.comments() {
            let mut h = DefaultHasher::new();
            (m.id, m.color).hash(&mut h);
            if let Some(size) = m.size {
                (size.to_bits(), &m.text).hash(&mut h);
            }
            if m.can_move {
                for v in m.quads.iter().flatten() {
                    v.to_bits().hash(&mut h);
                }
            }
            if let Some(slot) = looks.get_mut(m.page) {
                *slot = slot.rotate_left(5) ^ h.finish();
            }
        }
        self.mix_form_looks(&mut looks);
        let untouched = self.edit.pages_untouched() && !self.edit.has_form_layout_changes();
        let base = Arc::downgrade(self.edit.base_document());
        let same_base = self.markup.base.ptr_eq(&base);
        if !same_base {
            self.markup.base = base;
            self.markup.excerpts.clear();
            self.markup.stale.clear();
        }
        let kept =
            same_base && untouched && self.markup.untouched && self.markup.looks.len() == pages;
        if kept {
            for (page, _) in looks
                .iter()
                .zip(&self.markup.looks)
                .enumerate()
                .filter(|(_, (new, old))| new != old)
            {
                for (thumb, cache) in [(false, &mut self.page_cache), (true, &mut self.thumb_cache)]
                {
                    if let Some(old) = cache.take_page(page) {
                        self.markup.stale.insert((page, thumb), old);
                    }
                }
                self.partial_pages.remove(&page);
            }
        } else {
            self.markup.stale.clear();
        }
        self.markup.looks = looks;
        self.markup.untouched = untouched;
        kept
    }

    pub(crate) fn note_opened(&mut self) {
        self.note_live_change();
    }

    pub(crate) fn page_rect(&self, page: usize, a: (f32, f32), b: (f32, f32)) -> Result<Rect> {
        let info = self.doc.page_info(page)?;
        let (ax, ay) = view_to_page(info, self.options.rotation, a.0, a.1);
        let (bx, by) = view_to_page(info, self.options.rotation, b.0, b.1);
        let x0 = ax.min(bx).clamp(0.0, info.width);
        let y0 = ay.min(by).clamp(0.0, info.height);
        Ok(Rect {
            x: x0,
            y: y0,
            w: ax.max(bx).clamp(0.0, info.width) - x0,
            h: ay.max(by).clamp(0.0, info.height) - y0,
        })
    }

    /// Whether a point in the turned view lies on a letter or in the gap between two.
    pub fn is_on_text(&self, page: usize, vx: f32, vy: f32) -> bool {
        let Ok(info) = self.doc.page_info(page) else {
            return false;
        };
        let (x, y) = view_to_page(info, self.options.rotation, vx, vy);
        self.selection_text(page).is_ok_and(|t| {
            t.glyphs.iter().any(|g| {
                let pad = g.rect.h.min(g.rect.w.max(g.rect.h * 0.3)) * 0.4;
                Rect {
                    x: g.rect.x - pad,
                    y: g.rect.y - pad * 0.5,
                    w: g.rect.w + pad * 2.0,
                    h: g.rect.h + pad,
                }
                .contains(x, y)
            })
        })
    }

    /// The text a tool applies to without the pointer: the selection, or the
    /// search result being shown.
    fn markable(&self) -> Option<Span> {
        self.selection.or_else(|| {
            let m = self.matches.get(self.active_match?)?;
            Some(Span {
                from: (m.page, m.start),
                to: (m.page, m.end),
            })
        })
    }

    /// Something is selected that a highlight, underline or strike can mark at once.
    pub fn has_markable_text(&self) -> bool {
        self.markable().is_some()
    }

    fn add_comment(
        &mut self,
        page: usize,
        kind: MarkKind,
        rects: &[Rect],
        color: [u8; 3],
        author: &str,
    ) -> Result<MarkId> {
        let quads = rects
            .iter()
            .map(|r| self.doc.display_quad(page, *r))
            .collect::<Result<Vec<Quad>>>()?;
        let id = self
            .edit
            .add_mark(page, new_mark(kind, quads, color, author))?;
        self.markup.selected = Some(id);
        Ok(id)
    }

    /// Mark the selected text, or the search result being shown.
    pub fn mark_selection(
        &mut self,
        kind: MarkKind,
        color: [u8; 3],
        author: &str,
    ) -> Result<Option<MarkId>> {
        let Some(span) = self.markable() else {
            return Ok(None);
        };
        self.apply_selection(Self::prepare_selection(
            &self.doc, span, kind, color, author,
        )?)
    }

    #[tracing::instrument(level="debug",skip_all,fields(pages=span.pages().count()))]
    fn prepare_selection(
        doc: &wathaeq_core::Document,
        span: Span,
        kind: MarkKind,
        color: [u8; 3],
        author: &str,
    ) -> Result<Prepared> {
        if span.pages().count() > MOST_PAGES {
            return Err(Error::BudgetExceeded(format!(
                "text of more than {MOST_PAGES} pages was selected"
            )));
        }
        let mut marks = Vec::new();
        let mut excerpts = Vec::new();
        for page in span.pages() {
            let text = doc.page_text_without(page, &[])?;
            let parts = span.shown(doc, page, &text);
            if kind == MarkKind::Caret {
                // Insert once, at the logical start even when the selection runs right to left.
                if let Some(g) = text
                    .glyphs
                    .iter()
                    .find(|g| parts.iter().any(|p| p.contains(&g.byte_start)))
                {
                    let r = g.rect;
                    let rtl =
                        super::read::line_language(text.slice(g.byte_start..g.byte_end)) == "ar";
                    let rect = caret_rect(
                        doc.page_info(page)?,
                        if rtl { r.x + r.w } else { r.x },
                        r.y + r.h,
                    );
                    marks.push((
                        page,
                        new_mark(kind, vec![doc.display_quad(page, rect)?], color, author),
                    ));
                    excerpts.push(String::new());
                    break;
                }
                continue;
            }
            let quads = parts
                .iter()
                .flat_map(|part| text.selection_rects(part.clone()))
                .filter(|r| r.w > 0.0 && r.h > 0.0)
                .map(|r| doc.display_quad(page, r))
                .collect::<Result<Vec<Quad>>>()?;
            if !quads.is_empty() {
                marks.push((page, new_mark(kind, quads, color, author)));
                let words: String = parts.into_iter().map(|part| text.slice(part)).collect();
                excerpts.push(shorten(&words));
            }
        }
        Ok(Prepared { marks, excerpts })
    }

    fn apply_selection(
        &mut self,
        Prepared { marks, excerpts }: Prepared,
    ) -> Result<Option<MarkId>> {
        // One step to undo, also over several pages.
        let ids = self.edit.add_marks(marks)?;
        let first = ids.first().copied();
        if first.is_some() {
            self.markup.excerpts.extend(ids.into_iter().zip(excerpts));
            self.markup.selected = first;
            self.selection = None;
            self.selection_anchor = None;
        }
        Ok(first)
    }

    /// Put the tip at the baseline. Keep the entire caret inside the page.
    fn insert_at(
        &mut self,
        page: usize,
        vx: f32,
        vy: f32,
        color: [u8; 3],
        author: &str,
    ) -> Result<MarkId> {
        let info = self.doc.page_info(page)?;
        let (x, y) = view_to_page(info, self.options.rotation, vx, vy);
        let (x, y) = self
            .selection_text(page)
            .ok()
            .and_then(|text| text.hit(x, y))
            .filter(|p| (p.x - x).abs() <= 12. && (p.y - y).abs() <= p.height + 4.)
            .map_or((x, y), |p| (p.x, p.y + p.height));
        self.add_comment(
            page,
            MarkKind::Caret,
            &[caret_rect(info, x, y)],
            color,
            author,
        )
    }

    /// Mark the area between two points of the turned view.
    pub fn mark_area(
        &mut self,
        page: usize,
        kind: MarkKind,
        a: (f32, f32),
        b: (f32, f32),
        color: [u8; 3],
        author: &str,
    ) -> Result<Option<MarkId>> {
        let rect = self.page_rect(page, a, b)?;
        if rect.w < MIN_AREA || rect.h < MIN_AREA {
            return Ok(None);
        }
        self.add_comment(page, kind, &[rect], color, author)
            .map(Some)
    }

    /// Put a note's icon at a point of the turned view, or in the first free place at the
    /// top of the page.
    pub fn place_note(
        &mut self,
        page: usize,
        at: Option<(f32, f32)>,
        rtl: bool,
        color: [u8; 3],
        author: &str,
    ) -> Result<MarkId> {
        let rect = self.note_rect(page, at, rtl)?;
        self.add_comment(page, MarkKind::Note, &[rect], color, author)
    }

    fn note_rect(&mut self, page: usize, at: Option<(f32, f32)>, rtl: bool) -> Result<Rect> {
        let info = self.doc.page_info(page)?;
        let size = NOTE_SIZE.min(info.width).min(info.height);
        let mut rect = match at {
            Some((vx, vy)) => {
                let (x, y) = view_to_page(info, self.options.rotation, vx, vy);
                Rect {
                    x: x - size / 2.0,
                    y: y - size / 2.0,
                    w: size,
                    h: size,
                }
            }
            None => Rect {
                x: if rtl { info.width - size - 18.0 } else { 18.0 },
                y: 18.0,
                w: size,
                h: size,
            },
        };
        if at.is_none() {
            let taken: Vec<Rect> = self
                .comments()
                .iter()
                .filter(|m| {
                    m.page == page && matches!(m.kind, MarkKind::Note | MarkKind::FileAttachment)
                })
                .flat_map(|m| m.quads.clone())
                .collect::<Vec<_>>()
                .iter()
                .filter_map(|q| self.doc.quad_display(page, q).ok())
                .collect();
            while rect.y + size * 2.0 < info.height && taken.iter().any(|t| overlaps(*t, rect)) {
                rect.y += size + 6.0;
            }
        }
        rect.x = rect.x.clamp(0.0, info.width - size);
        rect.y = rect.y.clamp(0.0, info.height - size);
        Ok(rect)
    }

    fn attach(
        &mut self,
        name: &str,
        bytes: &Arc<[u8]>,
        page: Option<usize>,
        rtl: bool,
    ) -> Result<bool> {
        let at = if let Some(p) = page {
            let rect = self.note_rect(p, None, rtl)?;
            Some((p, self.doc.display_quad(p, rect)?))
        } else {
            None
        };
        self.edit.attach_file(name, Arc::clone(bytes), at)?;
        Ok(true)
    }

    pub(crate) fn view_rects(&self, mark: &Mark) -> Vec<Rect> {
        let Ok(info) = self.doc.page_info(mark.page) else {
            return Vec::new();
        };
        mark.quads
            .iter()
            .filter_map(|q| self.doc.quad_display(mark.page, q).ok())
            .map(|r| page_rect_to_view(info, self.options.rotation, r))
            .collect()
    }

    /// The topmost comment at a point of the turned view.
    pub fn comment_at(&mut self, page: usize, vx: f32, vy: f32) -> Option<MarkId> {
        self.comments();
        self.markup
            .list
            .iter()
            .rev()
            .filter(|m| m.page == page && m.answers.is_none())
            .find(|m| self.view_rects(m).iter().any(|r| r.contains(vx, vy)))
            .map(|m| m.id)
    }

    pub(crate) fn selected_mark(&self) -> Option<&Mark> {
        let id = self.markup.selected?;
        self.markup.list.iter().find(|m| m.id == id)
    }

    /// Outlines of the selected comment on `page`, in the turned view.
    fn selected_boxes(&self, page: usize) -> Vec<MarkBox> {
        self.selected_mark()
            .filter(|m| m.page == page)
            .map(|m| self.view_rects(m))
            .unwrap_or_default()
            .into_iter()
            .map(|r| MarkBox {
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
            })
            .collect()
    }

    /// Read what marks cover, for up to `budget`. Returns whether some are still unread.
    fn read_excerpts(&mut self, budget: Duration) -> bool {
        self.comments();
        let start = Instant::now();
        for m in &self.markup.list {
            let covers = matches!(
                m.kind,
                MarkKind::Highlight
                    | MarkKind::Underline
                    | MarkKind::StrikeOut
                    | MarkKind::Squiggly
                    | MarkKind::ReplaceText
            );
            if !covers || self.markup.excerpts.contains_key(&m.id) {
                continue;
            }
            if start.elapsed() > budget {
                return true;
            }
            let areas: Vec<Rect> = m
                .quads
                .iter()
                .filter_map(|q| self.doc.quad_display(m.page, q).ok())
                .collect();
            let mut covered = String::new();
            if let Ok(text) = self.doc.page_text(m.page) {
                let mut last = 0;
                for g in &text.glyphs {
                    let (x, y) = (g.rect.x + g.rect.w / 2.0, g.rect.y + g.rect.h / 2.0);
                    if !areas.iter().any(|a| a.contains(x, y)) {
                        continue;
                    }
                    if !covered.is_empty() {
                        // Whatever separates two marked letters is a space at most.
                        if g.byte_start > last {
                            covered.push(' ');
                        }
                    }
                    covered.push_str(text.slice(g.byte_start..g.byte_end));
                    last = g.byte_end;
                    if covered.len() > EXCERPT * 8 {
                        break;
                    }
                }
            }
            self.markup.excerpts.insert(m.id, shorten(&covered));
        }
        false
    }
}

fn shorten(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= EXCERPT {
        return text;
    }
    let mut out: String = text.chars().take(EXCERPT).collect();
    out.push('…');
    out
}

/// Bring `model` in line with `rows` in place, so a card keeps the keyboard focus.
pub(crate) fn sync_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, row) in rows.into_iter().enumerate() {
        match model.row_data(i) {
            Some(old) if old == row => {}
            Some(_) => model.set_row_data(i, row),
            None => model.push(row),
        }
    }
}

fn summary(rows: &[Mark], rtl: bool) -> Vec<u8> {
    use std::fmt::Write;
    let (lang, dir, title, page, kinds) = if rtl {
        (
            "ar",
            "rtl",
            "التعليقات",
            "صفحة",
            [
                "تظليل",
                "تسطير",
                "يتوسطه خط",
                "ملاحظة",
                "مربع نص",
                "أخرى",
                "توقيع",
                "قلم حبر",
                "خط",
                "سهم",
                "مستطيل",
                "شكل بيضاوي",
                "تعليق بسهم",
                "ختم",
                "إدراج نص",
                "استبدال نص",
                "تسطير متموج",
                "المسافة",
                "المحيط",
                "المساحة",
                "ملف مرفق",
            ],
        )
    } else {
        (
            "en",
            "ltr",
            "Comments",
            "Page",
            [
                "Highlight",
                "Underline",
                "Strikethrough",
                "Note",
                "Text box",
                "Other",
                "Signature",
                "Ink pen",
                "Line",
                "Arrow",
                "Rectangle",
                "Oval",
                "Callout",
                "Stamp",
                "Insert text",
                "Replace text",
                "Wavy underline",
                "Distance",
                "Perimeter",
                "Area",
                "Attached file",
            ],
        )
    };
    let mut out = format!(
        r#"<!doctype html><html lang="{lang}" dir="{dir}"><meta charset="utf-8"><title>{title}</title><style>body{{color-scheme:light dark;background:Canvas;color:CanvasText;font:1rem/1.6 system-ui;margin:2em}}article{{white-space:pre-wrap;overflow-wrap:anywhere}}</style><h1>{title}</h1>"#
    );
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    for m in rows {
        write!(
            out,
            "<article><h2>{page} {} · {}</h2><bdi>{}</bdi> · <bdi>{}</bdi><p>{}</p></article>",
            m.page + 1,
            kinds[kind_id(m.kind) as usize - 1],
            escape(&m.author),
            escape(&day(&m.date)),
            escape(&m.text)
        )
        .unwrap();
    }
    out.push_str("</html>");
    out.into_bytes()
}

/// Show the session's comments in the window. Called after every edit, undo and redo.
pub(crate) fn sync(win: &ViewerWindow, session: &mut Session) {
    let ui = win.global::<Markup>();
    if !ui.get_available() {
        return;
    }
    let more = session.read_excerpts(EXCERPT_BUDGET);
    let colors: Vec<Color> = ui.get_colors().iter().collect();
    let state = &mut session.markup;
    let query = ui.get_search_comments().trim().to_lowercase();
    let kind = ui.get_filter_kind();
    let list = &state.list;
    state.visible = (0..list.len())
        .filter(|&i| {
            let m = &list[i];
            if kind != 0 && kind_id(m.kind) != kind {
                return false;
            }
            if let Some(author) = query.strip_prefix('@') {
                return m.author.to_lowercase().contains(author.trim());
            }
            query.is_empty()
                || m.author.to_lowercase().contains(&query)
                || m.text.to_lowercase().contains(&query)
                || state
                    .excerpts
                    .get(&m.id)
                    .is_some_and(|s| s.to_lowercase().contains(&query))
        })
        .collect();
    match ui.get_sort_comments() {
        1 => state
            .visible
            .sort_by_cached_key(|&i| list[i].author.to_lowercase()),
        2 => state.visible.sort_by_key(|&i| kind_id(list[i].kind)),
        3 => state
            .visible
            .sort_by_key(|&i| std::cmp::Reverse(list[i].date.as_str())),
        _ => {}
    }
    let rows: Vec<MarkCard> = state
        .visible
        .iter()
        .map(|&i| {
            let m = &list[i];
            let ink = m.color.map(|[r, g, b]| Color::from_rgb_u8(r, g, b));
            MarkCard {
                id: i as i32,
                page: m.page as i32,
                kind: kind_id(m.kind),
                ink: ink.unwrap_or_default(),
                has_ink: ink.is_some(),
                ink_index: ink
                    .and_then(|c| colors.iter().position(|&o| o == c))
                    .map_or(-1, |i| i as i32),
                excerpt: state
                    .excerpts
                    .get(&m.id)
                    .cloned()
                    .unwrap_or_default()
                    .into(),
                text: m.text.clone().into(),
                author: m.author.clone().into(),
                day: day(&m.date).into(),
                // Typed text is changed where it is on the page.
                can_recolor: m.can_recolor && m.size.is_none(),
                can_edit: m.can_edit_text && m.size.is_none(),
                on_page: m.can_edit_text && m.size.is_some(),
                can_delete: m.can_delete,
                can_answer: m.kind != MarkKind::Signature,
                reply: m.answers.is_some(),
                state: state_id(m.state),
                state_by: m.state_by.clone().into(),
            }
        })
        .collect();
    let index = state
        .selected
        .and_then(|id| state.list.iter().position(|m| m.id == id));
    let selected = index.and_then(|i| state.visible.iter().position(|&j| j == i));
    let model = ui.get_cards();
    if let Some(model) = model.as_any().downcast_ref::<VecModel<MarkCard>>() {
        sync_rows(model, rows);
    } else {
        ui.set_cards(Rc::new(VecModel::from(rows)).into());
    }
    ui.set_capped(state.capped);
    let replying = state.replying.is_some();
    let edited = index.map(|i| {
        let text = if replying { "" } else { &state.list[i].text };
        (state.list[i].id, text.to_string())
    });
    // Words typed since then are only on the screen, so they are never replaced.
    let typing = edited.is_some()
        && edited == state.edited
        && edited
            .as_ref()
            .is_some_and(|(_, text)| ui.get_draft() != *text);
    if !typing {
        let text = edited.as_ref().map_or("", |(_, text)| text.as_str());
        if ui.get_draft() != text {
            ui.set_draft(text.into());
        }
    }
    session.markup.edited = edited;
    ui.set_replying(replying);
    ui.set_selected(selected.map_or(-1, |i| i as i32));
    ui.set_version(ui.get_version().wrapping_add(1));
    super::sign::sync(win, session);
    super::writing::sync(win, session);
    super::redact::sync(win, session);
    if more {
        let weak = win.as_weak();
        slint::Timer::single_shot(Duration::from_millis(60), move || {
            if let Some(w) = weak.upgrade() {
                w.invoke_refresh_comments();
            }
        });
    }
}

/// The states as the window counts them.
const STATES: [ReviewState; 5] = [
    ReviewState::None,
    ReviewState::Accepted,
    ReviewState::Rejected,
    ReviewState::Completed,
    ReviewState::Cancelled,
];

fn state_id(state: ReviewState) -> i32 {
    STATES.iter().position(|s| *s == state).unwrap_or(0) as i32
}

/// What a person asked for, kept while a question about a signed file is open.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    Import(Vec<u8>),
    ImportData(Arc<[u8]>),
    Attach(String, Arc<[u8]>, Option<usize>),
    Detach(usize),
    Review(usize, NewMark, Option<Drawing>),
    Measure(usize, NewMark, wathaeq_core::marks::Measurement),
    Insert(usize, f32, f32),
    Selection(i32),
    Area(usize, i32, (f32, f32), (f32, f32)),
    Note(usize, Option<(f32, f32)>),
    Recolor(MarkId, [u8; 3]),
    Text(MarkId, String),
    Remove(MarkId),
    Reply(MarkId, String),
    State(MarkId, ReviewState),
    Fill(FieldId, FieldValue),
    ClearForm,
    Design(usize, String, wathaeq_core::FieldTool, wathaeq_core::Rect),
    /// A signature, on this page, around this height of the turned view.
    Sign(Arc<SignPicture>, usize, f32),
    Move(MarkId, Rect),
    /// Open the field for new text at a point of the turned view.
    Write(usize, f32, f32),
    /// Open it for text that is on the page already.
    Rewrite(MarkId),
    /// New text in a box of the turned view.
    Type(usize, Rect, String, f32, [u8; 3]),
    /// The words, size and colour of typed text.
    Retype(MarkId, String, f32, [u8; 3]),
    /// Compact, without encryption, and the file chosen for it.
    Save(bool, bool, Option<SaveTarget>),
}

/// Which question is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Asked {
    /// What a change does to the signatures.
    #[default]
    Signed,
    /// That filling in drops Adobe's copy of the form.
    Copy,
    /// What saving does to the signatures.
    Save,
}

/// Why comments cannot be added, for the message bar.
fn refusal(notice: EditNotice, rtl: bool) -> &'static str {
    match (notice, rtl) {
        (EditNotice::Restricted, false) => "The owner of this file doesn't allow comments.",
        (EditNotice::Restricted, true) => "صاحب هذا الملف لا يسمح بإضافة التعليقات.",
        (EditNotice::Truncated, false) => {
            "Only part of this file is open, so it can't be changed safely."
        }
        (EditNotice::Truncated, true) => "لم يُفتح إلا جزء من هذا الملف، لذلك لا يمكن تغييره بأمان.",
        (_, false) => {
            "This file is protected. Comments can't be added without removing its protection."
        }
        (_, true) => "هذا الملف محمي. لا يمكن إضافة التعليقات دون إزالة حمايته.",
    }
}

/// What a change does to the signatures of the file, said before anything changes.
fn warning(notice: EditNotice, pages: bool, compact: bool, rtl: bool) -> &'static str {
    if compact {
        return if rtl {
            "هذا الملف موقّع. الحفظ المضغوط يعيد كتابته ويُبطل التوقيع."
        } else {
            "This file is signed. A compact save rewrites it and the signature stops being valid."
        };
    }
    match (notice, pages, rtl) {
        (EditNotice::Certified(1), _, false) => {
            "The author certified this file and allows no changes. Any change makes the certification invalid."
        }
        (EditNotice::Certified(1), _, true) => {
            "اعتمد صاحب الملف هذه النسخة ولا يسمح بأي تغيير. أي تغيير يُبطل الاعتماد."
        }
        (EditNotice::Certified(2), false, false) => {
            "The author certified this file and allows only filling in and signing. A comment makes the certification invalid."
        }
        (EditNotice::Certified(2), false, true) => {
            "اعتمد صاحب الملف هذه النسخة ولا يسمح إلا بالتعبئة والتوقيع. إضافة تعليق تُبطل الاعتماد."
        }
        (EditNotice::Certified(_), true, false) => {
            "The author certified this file. Changing its pages makes the certification invalid."
        }
        (EditNotice::Certified(_), true, true) => {
            "اعتمد صاحب الملف هذه النسخة. تغيير صفحاتها يُبطل الاعتماد."
        }
        (_, true, false) => "This file is signed. Changing its pages makes the signature invalid.",
        (_, true, true) => "هذا الملف موقّع. تغيير صفحاته يُبطل التوقيع.",
        (_, false, false) => {
            "This file is signed. The signature stays in the copy you save, but readers will show that the file changed after signing."
        }
        (_, false, true) => {
            "هذا الملف موقّع. يبقى التوقيع في النسخة التي تحفظها، لكن برامج القراءة ستُظهر أن الملف تغيّر بعد التوقيع."
        }
    }
}

/// Said after a comment took its replies with it.
fn replies_gone(n: usize, rtl: bool) -> String {
    match (rtl, n) {
        (false, 1) => "The comment and its reply were deleted. Undo brings them back.".into(),
        (false, n) => {
            format!("The comment and its {n} replies were deleted. Undo brings them back.")
        }
        (true, 1) => "حُذف التعليق مع الرد عليه. يعيدهما «تراجع».".into(),
        (true, 2) => "حُذف التعليق مع ردّين عليه. يعيدها «تراجع».".into(),
        (true, 3..=10) => format!("حُذف التعليق مع {n} ردود عليه. يعيدها «تراجع»."),
        (true, n) => format!("حُذف التعليق مع {n} ردًّا عليه. يعيدها «تراجع»."),
    }
}

fn failure(err: &Error, rtl: bool) -> String {
    match err {
        Error::EncryptionUnsupported(_) => refusal(EditNotice::Protected, rtl).to_string(),
        Error::BudgetExceeded(_) if rtl => {
            format!("النص المحدد طويل جدًا. حدد {MOST_PAGES} صفحة على الأكثر في المرة الواحدة.")
        }
        Error::BudgetExceeded(_) => {
            format!("That is too much text to mark at once. Select {MOST_PAGES} pages at most.")
        }
        _ if rtl => "تعذّر تغيير التعليقات في هذا الملف.".to_string(),
        _ => format!("The comments in this file couldn't be changed ({err})."),
    }
}

/// Saves the document `(compact, allow decrypt)`. False when nothing was written.
pub(crate) type Saver = Rc<dyn Fn(&ViewerWindow, bool, bool) -> bool>;

pub(crate) struct Parts {
    pub state: Rc<RefCell<Session>>,
    pub refresh: RefreshReader,
    pub installing: Arc<AtomicBool>,
    pub save: Saver,
}

pub(crate) struct Desk {
    pub(crate) parts: Parts,
    pub(crate) weak: slint::Weak<ViewerWindow>,
    asked: Cell<Asked>,
    /// The person was told that filling in drops Adobe's copy of the form.
    told_copy: Cell<bool>,
    /// The person was told what comments do to the signatures of this file.
    told: Cell<bool>,
    /// Where text is being typed.
    pub(crate) typing: Cell<super::writing::Place>,
}

impl Desk {
    /// Keep `action` until the open question is answered.
    fn wait(&self, action: Action) {
        let pending = self.pending();
        let mut pending = pending.borrow_mut();
        let known = pending.iter().rposition(|old| match (old, &action) {
            (Action::Text(old, _), Action::Text(new, _)) => old == new,
            // Still the same words in the editor.
            (Action::Reply(old, _), Action::Reply(new, _)) => old == new,
            (Action::Fill(old, _), Action::Fill(new, _)) => old == new,
            // The panel is still open, so the later signature replaces the earlier one.
            (Action::Sign(..), Action::Sign(..)) => true,
            (Action::Save(..), Action::Save(..)) => true,
            (old, new) => old == new,
        });
        // A value typed after the form was cleared comes after that.
        let cleared = pending.iter().rposition(|a| *a == Action::ClearForm);
        match known.filter(|i| cleared.is_none_or(|c| *i >= c)) {
            Some(i) => pending[i] = action,
            None => pending.push(action),
        }
        drop(pending);
        self.edited();
    }

    /// What waits for the answer, in the order it was asked for.
    fn pending(&self) -> Rc<RefCell<Vec<Action>>> {
        Rc::clone(&self.parts.state.borrow().pending)
    }

    /// The copy in case the app stops holds what waits, too.
    fn edited(&self) {
        if let Some(win) = self.weak.upgrade() {
            win.global::<super::Recover>().invoke_edited();
        }
    }

    fn ask(&self, win: &ViewerWindow, asked: Asked, action: Action, question: &str) {
        self.wait(action);
        self.asked.set(asked);
        let answer = if win.get_rtl() {
            "متابعة"
        } else {
            "Continue"
        };
        let ui = win.global::<Markup>();
        ui.set_question_action(answer.into());
        ui.set_question(question.into());
    }

    /// Do what was asked, after saying what it does to a signed file. False when a value did
    /// not fit its field.
    pub(crate) fn request(&self, action: Action) -> bool {
        // Showing the change would empty the editor.
        if !matches!(action, Action::Text(..) | Action::Reply(..))
            && !self.keep()
            && matches!(action, Action::Save(..))
        {
            return false;
        }
        self.request_now(action)
    }

    pub(crate) fn request_now(&self, action: Action) -> bool {
        let Some(win) = self.weak.upgrade() else {
            return false;
        };
        if self.parts.installing.load(Ordering::SeqCst) {
            return false;
        }
        // The outline is read again after the change, and a name being written goes with the old
        // one. The keyboard of a new note belongs to its text.
        if matches!(action, Action::Note(..)) {
            super::bookmarks::settle_name(&win);
        } else {
            super::bookmarks::settle(&win);
        }
        // Said while the text can still be corrected, not after a question.
        if !super::forms::fits(self, &win, &action) {
            return false;
        }
        // The question already open covers this too, and a save must not overtake it.
        if !self.pending().borrow().is_empty() {
            self.wait(action);
            return true;
        }
        let filling = matches!(
            action,
            Action::Fill(..) | Action::ImportData(..) | Action::ClearForm
        );
        let signing = match &action {
            Action::Sign(..) => true,
            Action::Move(id, _) => {
                let s = self.parts.state.borrow();
                let mark = s.markup.list.iter().find(|m| m.id == *id);
                mark.is_none_or(|m| m.kind == MarkKind::Signature)
            }
            _ => false,
        };
        let rtl = win.get_rtl();
        let (notice, dirty, pages, copy, locked) = {
            let s = self.parts.state.borrow();
            // A file with a password is always written anew.
            let locked = s.edit.protection().is_some();
            let notice = match action {
                Action::Save(compact, ..) => s.edit.save_notice(compact || locked),
                _ if filling => s.edit.fill_notice(),
                _ => s.edit.comment_notice(),
            };
            (
                notice,
                s.edit.is_dirty(),
                !s.edit.pages_untouched(),
                s.has_adobe_copy() && !s.lost_adobe_copy(),
                locked,
            )
        };
        let signed = matches!(notice, EditNotice::Signed | EditNotice::Certified(_));
        match action {
            Action::Save(compact, ..) => {
                let compact = compact || locked;
                if signed && dirty && (compact || pages || !self.told.get()) {
                    let text = warning(notice, pages, compact, rtl);
                    self.ask(&win, Asked::Save, action, text);
                    return true;
                }
            }
            _ if notice.is_refusal() => {
                let text = if signing {
                    super::sign::refusal(notice, rtl)
                } else {
                    refusal(notice, rtl)
                };
                win.set_error_text(text.into());
                return false;
            }
            _ if signed && !self.told.get() => {
                let text = signing
                    .then(|| super::sign::warning(notice, rtl))
                    .flatten()
                    .unwrap_or_else(|| warning(notice, false, false, rtl));
                self.ask(&win, Asked::Signed, action, text);
                return true;
            }
            _ if filling && copy && !self.told_copy.get() => {
                self.ask(&win, Asked::Copy, action, super::forms::copy_warning(rtl));
                return true;
            }
            _ => {}
        }
        self.run(&win, action)
    }

    /// The pages, or the way the file is written, break the signature of a file.
    fn breaks_signature(&self, compact: bool) -> bool {
        let s = self.parts.state.borrow();
        let compact = compact || s.edit.protection().is_some();
        let notice = s.edit.save_notice(compact);
        matches!(notice, EditNotice::Signed | EditNotice::Certified(_))
            && s.edit.is_dirty()
            && (compact || !s.edit.pages_untouched())
    }

    /// Write the file, once its drive answers. Everything is asked and finished by now, so that
    /// the answer disturbs nobody.
    fn save(&self, win: &ViewerWindow, compact: bool, decrypt: bool, target: Option<SaveTarget>) {
        if target.is_none() && win.global::<crate::Tabs>().get_untitled() {
            win.global::<crate::Tabs>().invoke_save_as();
            return;
        }
        let state = &self.parts.state;
        let place = match &target {
            Some(target) => Some(target.path.clone()),
            None => state
                .borrow()
                .save_place
                .as_ref()
                .map(|p| p.borrow().clone()),
        };
        if let Some(path) = place {
            if super::drives::keeps_waiting(&path) {
                let later = Later {
                    path,
                    compact,
                    decrypt,
                    target,
                    told: self.breaks_signature(compact),
                    number: 0,
                };
                return save_as::wait(win, state, later);
            }
        }
        let chosen = target.is_some();
        // One that fails leaves what waits as it is.
        if with_target(target, || (self.parts.save)(win, compact, decrypt)) {
            save_as::drop_older(win, state, chosen, u64::MAX);
        }
    }

    /// The same after the wait.
    fn save_late(&self, win: &ViewerWindow, later: Later) {
        let target = later.target;
        match &target {
            Some(target) => {
                if !save_as::is_free(win, target) {
                    return;
                }
            }
            None => {
                // It was saved as another file meanwhile.
                let place = self.parts.state.borrow().save_place.clone();
                if place.is_none_or(|place| *place.borrow() != later.path) {
                    return;
                }
            }
        }
        if !later.told && self.breaks_signature(later.compact) {
            // Because of a change that came during the wait.
            self.request_now(Action::Save(later.compact, later.decrypt, target));
            return;
        }
        let chosen = target.is_some();
        if with_target(target, || {
            (self.parts.save)(win, later.compact, later.decrypt)
        }) {
            save_as::drop_older(win, &self.parts.state, chosen, later.number);
        }
    }

    fn run(&self, win: &ViewerWindow, action: Action) -> bool {
        if matches!(
            action,
            Action::Fill(..) | Action::ImportData(..) | Action::ClearForm
        ) {
            return super::forms::run(self, win, &action);
        }
        // Asked about a signed file first, so that no words wait for the answer.
        match action {
            Action::Write(page, x, y) => {
                self.select(None);
                super::writing::begin(self, win, page, x, y);
                return true;
            }
            Action::Rewrite(id) => {
                super::writing::edit(self, win, id);
                return true;
            }
            _ => {}
        }
        let ui = win.global::<Markup>();
        let rtl = win.get_rtl();
        let author = ui.get_author().to_string();
        let ink = |tool: i32| {
            let c = ui
                .get_chosen()
                .row_data(tool.max(0) as usize)
                .and_then(|i| ui.get_colors().row_data(i.max(0) as usize))
                .unwrap_or(Color::from_rgb_u8(255, 226, 102));
            [c.red(), c.green(), c.blue()]
        };
        if let Action::Save(compact, decrypt, target) = action {
            self.save(win, compact, decrypt, target);
            return true;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Action::Selection(tool) = &action {
            let s = self.parts.state.borrow();
            if let (Some(span), Some(kind)) = (
                s.selection
                    .filter(|span| (2..=MOST_PAGES).contains(&span.pages().count())),
                tool_kind(*tool),
            ) {
                let color = ink(*tool);
                let doc = Arc::clone(&s.doc);
                let rev = s.edit.revision();
                let state = Rc::downgrade(&self.parts.state);
                let refresh = Rc::downgrade(&self.parts.refresh);
                let weak = win.as_weak();
                let installing = Arc::clone(&self.parts.installing);
                return slint::spawn_local(async move {
                    let source = Arc::clone(&doc);
                    let result = super::selection::worker(move || {
                        Session::prepare_selection(&source, span, kind, color, &author)
                    })
                    .await;
                    let (Some(win), Some(state), Some(refresh)) =
                        (weak.upgrade(), state.upgrade(), refresh.upgrade())
                    else {
                        return;
                    };
                    let mut s = state.borrow_mut();
                    if installing.load(Ordering::SeqCst)
                        || !Arc::ptr_eq(&s.doc, &doc)
                        || s.edit.revision() != rev
                        || s.selection != Some(span)
                    {
                        return;
                    }
                    match result
                        .unwrap_or(Err(Error::Cancelled))
                        .and_then(|batch| s.apply_selection(batch))
                    {
                        Ok(Some(_)) => {
                            win.set_error_text("".into());
                            refresh(&win, &mut s);
                            drop(s);
                            if matches!(kind, MarkKind::Caret | MarkKind::ReplaceText) {
                                focus_proof_editor(&win);
                            }
                        }
                        Ok(None) => {}
                        Err(err) => win.set_error_text(failure(&err, win.get_rtl()).into()),
                    }
                })
                .is_ok();
            }
        }
        let mut s = self.parts.state.borrow_mut();
        if let Action::Text(id, text) = &action {
            if let Some(problem) = s.unfit_words(*id, text, rtl) {
                win.set_error_text(problem.into());
                return false;
            }
        }
        let before = s.edit.was_repaired();
        let mut placed = false;
        let mut replies = 0;
        let result = match &action {
            Action::Attach(name, bytes, page) => s.attach(name, bytes, *page, rtl),
            Action::Detach(index) => s.edit.remove_attachment(*index).map(|()| true),
            Action::Import(bytes) => {
                wathaeq_core::marks::exchange::import(&mut s.edit, bytes).map(|count| {
                    win.set_status(
                        if rtl {
                            format!("عدد التعليقات المضافة: {count}")
                        } else {
                            format!("Comments added: {count}")
                        }
                        .into(),
                    );
                    count != 0
                })
            }
            Action::Design(page, name, tool, rect) => s
                .edit
                .design_field(*page, name, tool.clone(), *rect, rtl)
                .map(|()| true),
            Action::Insert(page, x, y) => {
                s.insert_at(*page, *x, *y, ink(15), &author).map(|_| true)
            }
            Action::Measure(page, mark, path) => s
                .edit
                .add_measurement(*page, mark.clone(), path.clone(), rtl)
                .map(|id| {
                    s.select_comment(Some(id));
                    win.set_status(mark.text.clone().into());
                    true
                }),
            Action::Review(page, mark, drawing) => {
                let added = match drawing {
                    Some(path) => s.edit.add_drawing(*page, mark.clone(), path.clone()),
                    None => s.edit.add_label(*page, mark.clone(), 16.),
                };
                added.map(|id| {
                    s.select_comment(Some(id));
                    true
                })
            }
            Action::Selection(tool) => tool_kind(*tool).map_or(Ok(false), |kind| {
                s.mark_selection(kind, ink(*tool), &author)
                    .map(|m| m.is_some())
            }),
            Action::Area(page, tool, a, b) => tool_kind(*tool).map_or(Ok(false), |kind| {
                s.mark_area(*page, kind, *a, *b, ink(*tool), &author)
                    .map(|m| m.is_some())
            }),
            Action::Note(page, at) => {
                placed = true;
                s.place_note(*page, *at, rtl, ink(4), &author).map(|_| true)
            }
            Action::Recolor(id, color) => s.edit.edit_mark(*id, Some(*color), None, &pdf_date()),
            Action::Text(id, text) => s.edit.edit_mark(*id, None, Some(text), &pdf_date()),
            Action::Reply(id, text) => s.reply(*id, text, &author),
            Action::State(id, state) => {
                s.edit
                    .set_review_state(*id, *state, author.trim(), &pdf_date())
            }
            Action::Remove(id) => {
                replies = s.edit.replies(*id).len();
                s.edit.delete_mark(*id).map(|()| true)
            }
            Action::Sign(art, page, y) => s
                .place_signature(*page, Arc::clone(art), *y, &author)
                .map(|_| {
                    let ui = win.global::<Signing>();
                    ui.set_open(false);
                    ui.set_grab(true);
                    true
                }),
            Action::Move(id, to) => s.move_signature(*id, *to),
            Action::Type(page, to, text, size, color) => s
                .type_text(*page, *to, text, *size, *color, &author)
                .map(|_| true),
            Action::Retype(id, text, size, color) => s.retype(*id, text, *size, *color),
            Action::Fill(..)
            | Action::ImportData(..)
            | Action::ClearForm
            | Action::Save(..)
            | Action::Write(..)
            | Action::Rewrite(..) => Ok(false),
        };
        match result {
            Ok(changed) => {
                win.set_error_text("".into());
                if changed {
                    (self.parts.refresh)(win, &mut s);
                    // Only now, so that Cancel keeps nothing.
                    if let Action::Sign(art, ..) = &action {
                        super::sign::store(win, art);
                    }
                }
                if changed && matches!(action, Action::Review(..)) {
                    ui.set_tool(0);
                    win.global::<Signing>().set_grab(true);
                    win.set_status(
                        if rtl {
                            "تمت إضافة التعليق. استخدم الأسهم لنقله."
                        } else {
                            "Mark added. Use the arrow keys to move it."
                        }
                        .into(),
                    );
                }
                if matches!(action, Action::Attach(..) | Action::Detach(_)) {
                    win.set_status(
                        match (matches!(action, Action::Attach(..)), rtl) {
                            (true, false) => "File attached. Save the PDF to keep the change.",
                            (true, true) => "أُرفق الملف. احفظ ملف PDF للاحتفاظ بالتغيير.",
                            (false, false) => {
                                "Attachment removed. Use compact save to discard earlier revisions."
                            }
                            (false, true) => {
                                "أُزيل المرفق. استخدم الحفظ المضغوط لحذف النسخ السابقة."
                            }
                        }
                        .into(),
                    );
                }
                if matches!(action, Action::Design(..)) {
                    win.set_status(
                        if rtl {
                            "تم تحديث النموذج."
                        } else {
                            "Form updated."
                        }
                        .into(),
                    );
                }
                if replies > 0 {
                    win.set_status(replies_gone(replies, rtl).into());
                }
                if s.edit.was_repaired() && !before {
                    win.set_status(
                        if rtl {
                            "كان هذا الملف تالفًا، لذلك تُحفظ تغييراتك في نسخة مُصلحة."
                        } else {
                            "This file was damaged, so your changes are saved to a repaired copy."
                        }
                        .into(),
                    );
                }
                drop(s);
                if placed
                    || (changed
                        && matches!(
                            action,
                            Action::Insert(..)
                                | Action::Selection(15 | 16)
                                | Action::Area(_, 16, ..)
                        ))
                {
                    focus_proof_editor(win);
                }
            }
            Err(err) => {
                drop(s);
                if let (Action::Design(..), Error::FieldDesign(problem)) = (&action, &err) {
                    super::forms::design_refused(win, *problem);
                    return false;
                }
                let text = match action {
                    Action::Attach(..) | Action::Detach(_) => if rtl { "تعذّر تعديل المرفق. تحقّق من حجم الملف والأذونات." } else { "Could not change the attachment. Check the file size and permissions." }.to_string(),
                    Action::Import(..)=>if rtl {"تعذّر استيراد التعليقات. تحقّق من الملف والصفحات."}else{"Cannot import comments. Check the file and page numbers."}.to_string(),
                    Action::Design(..) => if rtl {"تعذّر تعديل الحقل. تحقّق من الاسم والخيارات والموضع وصلاحية تعديل الملف."} else {"Cannot edit this field. Check its name, choices, position and document permissions."}.to_string(),
                    Action::Sign(..) | Action::Move(..) => super::sign::failure(&err, rtl),
                    Action::Type(..) | Action::Retype(..)
                        if !matches!(err, Error::EncryptionUnsupported(_)) =>
                    {
                        super::writing::failure(&err, rtl)
                    }
                    _ => failure(&err, rtl),
                };
                win.set_error_text(text.into());
                return false;
            }
        }
        true
    }

    /// Keep what is in the comment editor and in the field on the page.
    fn commit(&self) {
        self.keep();
    }

    /// The same. False when typed text could not take the words: they are only in the field or
    /// the editor then.
    fn keep(&self) -> bool {
        self.keep_all().0
    }

    /// The same, and whether the document has all of the words, or gets them after a question.
    fn keep_all(&self) -> (bool, bool) {
        let typed = super::writing::finish(self, false);
        let Some(win) = self.weak.upgrade() else {
            return (typed, typed);
        };
        let draft = win.global::<Markup>().get_draft().to_string();
        let replying = self.parts.state.borrow().markup.replying;
        if let Some(to) = replying {
            let done = draft.trim().is_empty() || self.request_now(Action::Reply(to, draft));
            return (typed, typed && done);
        }
        let changed = {
            let s = self.parts.state.borrow();
            s.markup.selected.and_then(|id| {
                s.markup
                    .list
                    .iter()
                    .find(|m| m.id == id && m.can_edit_text && m.text != draft)
                    .map(|m| (id, m.size.is_some()))
            })
        };
        let Some((id, on_page)) = changed else {
            return (typed, typed);
        };
        let done = self.request_now(Action::Text(id, draft));
        (typed && (done || !on_page), typed && done)
    }

    fn review(&self, page: usize, mut points: Vec<(f32, f32)>) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let ui = win.global::<Markup>();
        let tool = ui.get_tool();
        let kind = match tool {
            7 => MarkKind::Ink,
            8 => MarkKind::Line,
            9 => MarkKind::Arrow,
            10 => MarkKind::Rectangle,
            11 => MarkKind::Oval,
            12 => MarkKind::Callout,
            13 => MarkKind::Stamp,
            _ => return,
        };
        let color = |i: i32| {
            ui.get_colors()
                .row_data(i as usize)
                .map(|c| [c.red(), c.green(), c.blue()])
        };
        let ink = ui
            .get_chosen()
            .row_data(tool as usize)
            .and_then(color)
            .unwrap_or_default();
        let mut mark = new_mark(kind, Vec::new(), ink, ui.get_author().as_str());
        let s = self.parts.state.borrow();
        let Ok(info) = s.doc.page_info(page) else {
            return;
        };
        let rotation = s.options.rotation;
        let (w, h) = if rotation.is_multiple_of(180) {
            (info.width, info.height)
        } else {
            (info.height, info.width)
        };
        let centered = points.is_empty();
        if centered {
            let (dx, dy) = ((w * 0.2).min(72.), (h * 0.1).min(30.));
            points = vec![(w / 2. - dx, h / 2. - dy), (w / 2. + dx, h / 2. + dy)];
        }
        let drawing = if matches!(kind, MarkKind::Stamp | MarkKind::Callout) {
            mark.text = ui.get_caption().trim().to_string();
            let Ok((natural, _)) = wathaeq_core::measure_text(&mark.text, 16., None) else {
                return;
            };
            let (x, y) = points[0];
            let drag = (points[1].0 - x).abs();
            let width = if centered || drag < 12. {
                natural.max(48.)
            } else {
                drag
            }
            .min(w);
            let Ok((_, height)) = wathaeq_core::measure_text(&mark.text, 16., Some(width)) else {
                return;
            };
            let height = height + if kind == MarkKind::Callout { 26. } else { 0. };
            if mark.text.is_empty() || height > h {
                win.set_error_text(
                    if win.get_rtl() {
                        "أدخل نصًا يتسع له الموضع."
                    } else {
                        "Enter text that fits on this page."
                    }
                    .into(),
                );
                return;
            }
            let (x, y) = if centered {
                ((w - width) / 2., (h - height) / 2.)
            } else {
                (x.min(points[1].0), y.min(points[1].1))
            };
            let (x, y) = (x.clamp(0., w - width), y.clamp(0., h - height));
            let Ok(rect) = s.page_rect(page, (x, y), (x + width, y + height)) else {
                return;
            };
            let Ok(quad) = s.doc.display_quad(page, rect) else {
                return;
            };
            mark.quads.push(super::sign::upright(quad, rotation));
            None
        } else {
            let path = points
                .into_iter()
                .map(|(x, y)| {
                    let (x, y) = view_to_page(info, rotation, x.clamp(0., w), y.clamp(0., h));
                    s.doc.display_to_user(page, x, y).map(|(x, y)| [x, y])
                })
                .collect::<Result<Vec<_>>>();
            let Ok(points) = path else { return };
            Some(Drawing {
                points,
                width: f64::from(1 << ui.get_thickness().clamp(0, 3)),
                opacity: 1. - 0.25 * f64::from(ui.get_alpha().clamp(0, 3)),
                fill: if matches!(kind, MarkKind::Rectangle | MarkKind::Oval)
                    && ui.get_interior() > 0
                {
                    color(ui.get_interior() - 1)
                } else {
                    None
                },
            })
        };
        drop(s);
        self.request(Action::Review(page, mark, drawing));
    }

    fn id_at(&self, row: i32) -> Option<MarkId> {
        let s = self.parts.state.borrow();
        let index = *s.markup.visible.get(usize::try_from(row).ok()?)?;
        s.markup.list.get(index).map(|m| m.id)
    }

    pub(crate) fn select(&self, id: Option<MarkId>) {
        if !self.keep() {
            return;
        }
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let mut s = self.parts.state.borrow_mut();
        s.select_comment(id);
        sync(&win, &mut s);
    }
}

/// What an export did, with the number of comments that are not in the file.
pub fn export_notice(exported: usize, skipped: usize, rtl: bool) -> String {
    match (exported, skipped, rtl) {
        (_, 0, false) => "Comments saved".into(),
        (_, 0, true) => "حُفظت التعليقات".into(),
        (0, _, false) => format!(
            "No comments were saved. Comments that this export does not support: {skipped}."
        ),
        (0, _, true) => {
            format!("لم يُحفظ أي تعليق. عدد التعليقات التي لا يدعمها هذا التصدير: {skipped}.")
        }
        (_, _, false) => format!(
            "Comments saved: {exported}. Left out because this export does not support them: {skipped}."
        ),
        (_, _, true) => format!(
            "عدد التعليقات المحفوظة: {exported}. عدد التعليقات التي لم تُحفظ لأن هذا التصدير لا يدعمها: {skipped}."
        ),
    }
}

/// Wire the tools, the list and the questions of `win` to its session. Saving goes through
/// here as well, so a signed file is never written without saying what that does.
pub(crate) fn bind(win: &ViewerWindow, parts: Parts, can_save: bool) {
    let ui = win.global::<Markup>();
    // A host that only shows files has nowhere to put a comment.
    ui.set_available(can_save);
    ui.set_cards(Rc::new(VecModel::<MarkCard>::default()).into());
    ui.set_question("".into());
    let desk = Rc::new(Desk {
        parts,
        weak: win.as_weak(),
        asked: Cell::default(),
        told_copy: Cell::new(false),
        told: Cell::new(false),
        typing: Cell::default(),
    });

    super::page_tools::bind(win, &desk);
    let attached = win.global::<super::Attached>();
    attached.set_editable(can_save);
    let d = Rc::clone(&desk);
    attached.on_remove_file(move |index| {
        if let Ok(index) = usize::try_from(index) {
            if can_save && d.keep_all().1 && d.pending().borrow().is_empty() {
                d.request_now(Action::Detach(index));
            }
        }
    });
    let d = Rc::clone(&desk);
    attached.on_add_file(move |comment, path| {
        let Some(win) = d.weak.upgrade() else { return };
        if !can_save || !d.keep_all().1 || !d.pending().borrow().is_empty() {
            return;
        }
        let path = std::path::Path::new(path.as_str());
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let mut limits = d.parts.state.borrow().doc.limits();
        limits.max_input_bytes = limits.max_stream_bytes;
        let Ok(bytes) = super::read_bounded_local_file(path, limits) else {
            win.set_error_text(
                if win.get_rtl() {
                    "تعذّرت قراءة الملف أو تجاوز الحجم المسموح."
                } else {
                    "Could not read the file or it is too large."
                }
                .into(),
            );
            return;
        };
        let page = comment.then(|| win.get_current_page().saturating_sub(1).max(0) as usize);
        d.request_now(Action::Attach(name.into(), bytes.into(), page));
    });
    let d = Rc::clone(&desk);
    ui.on_refilter(move || {
        if let Some(win) = d.weak.upgrade() {
            sync(&win, &mut d.parts.state.borrow_mut());
        }
    });
    let d = Rc::clone(&desk);
    ui.on_exchange(move |mode, path| {
        use wathaeq_core::marks::exchange;
        let Some(win) = d.weak.upgrade() else { return };
        if !d.keep_all().1 || !d.pending().borrow().is_empty() {
            return;
        }
        let path = std::path::Path::new(path.as_str());
        let rtl = win.get_rtl();
        // The summary is for reading. The others would pass a part of the list for all of it.
        if mode != 2 && d.parts.state.borrow().markup.capped {
            win.set_status("".into());
            win.set_error_text(
                if rtl {
                    "لا يمكن تصدير التعليقات أو استيرادها لأنها أكثر من أن تُقرأ كلها كاملة."
                } else {
                    "Comments cannot be exported or imported, because there are too many to read all of them in full."
                }
                .into(),
            );
            return;
        }
        if mode == 0 {
            let limits = wathaeq_core::Limits {
                max_input_bytes: exchange::MAX_BYTES,
                ..Default::default()
            };
            if let Ok(bytes) = super::read_bounded_local_file(path, limits) {
                d.request_now(Action::Import(bytes));
                return;
            }
        } else {
            let s = d.parts.state.borrow();
            let state = &s.markup;
            let rows: Vec<_> = state
                .visible
                .iter()
                .map(|&i| state.list[i].clone())
                .collect();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let export = match (mode, ext.as_str()) {
                (1, "xfdf" | "fdf") => exchange::export_session(&s.edit, &rows, ext == "fdf").ok(),
                (1 | 3, "json") => exchange::export_web_session(&s.edit, &rows).ok(),
                (2, "html") => Some(exchange::Export {
                    bytes: summary(&rows, rtl),
                    exported: rows.len(),
                    skipped: 0,
                }),
                _ => None,
            };
            if let Some(export) = export {
                let notice = export_notice(export.exported, export.skipped, rtl);
                // A file without any of the comments would only look like a copy of them.
                if export.exported == 0 && export.skipped > 0 {
                    win.set_status("".into());
                    win.set_error_text(notice.into());
                    return;
                }
                if wathaeq_core::write_atomic(path, &export.bytes).is_ok() {
                    win.set_error_text("".into());
                    win.set_status(notice.into());
                    return;
                }
            }
        }
        win.set_error_text(
            if rtl {
                "تعذّر نقل التعليقات. تحقّق من نوع الملف والتعليقات المعروضة."
            } else {
                "Could not share comments. Check the file extension and visible comment types."
            }
            .into(),
        );
    });
    let d = Rc::clone(&desk);
    ui.on_apply(move |tool| {
        let Some(win) = d.weak.upgrade() else { return };
        let ui = win.global::<Markup>();
        let (has_text, notice) = {
            let s = d.parts.state.borrow();
            (s.has_markable_text(), s.edit.comment_notice())
        };
        if notice.is_refusal() {
            ui.set_tool(0);
            win.set_error_text(refusal(notice, win.get_rtl()).into());
        } else if (tool < 4 || (15..=17).contains(&tool)) && has_text {
            d.request(Action::Selection(tool));
        } else {
            ui.set_tool(if ui.get_tool() == tool { 0 } else { tool });
            ui.set_open(true);
        }
    });
    let d = Rc::clone(&desk);
    ui.on_mark_dragged(move |tool| {
        // Only what was dragged over, never a search result.
        if d.parts.state.borrow().selection.is_some() {
            d.request(Action::Selection(tool));
        }
    });
    let d = Rc::clone(&desk);
    ui.on_on_text(move |page, x, y| {
        d.parts
            .state
            .borrow()
            .is_on_text(page.max(0) as usize, x, y)
    });
    let d = Rc::clone(&desk);
    ui.on_center_mark(move || {
        if let Some(win) = d.weak.upgrade() {
            d.review((win.get_current_page() - 1).max(0) as usize, Vec::new());
        }
    });
    let stroke = Rc::new(RefCell::new(Vec::<(f32, f32)>::new()));
    let path = Rc::clone(&stroke);
    let weak = win.as_weak();
    ui.on_trace(move |start, x, y| {
        let Some(win) = weak.upgrade() else { return };
        let mut path = path.borrow_mut();
        if start {
            path.clear();
            win.set_status(
                if win.get_rtl() {
                    "استخدم الأسهم للرسم ثم اضغط Enter للتثبيت أو Esc للإلغاء."
                } else {
                    "Use arrow keys to draw, Enter to place or Esc to cancel."
                }
                .into(),
            );
        }
        if path.len() >= 32767
            || path
                .last()
                .is_some_and(|&(a, b)| (a - x).hypot(b - y) < 0.65)
        {
            return;
        }
        path.push((x, y));
        win.global::<Markup>()
            .set_trail(wathaeq_core::stroke_commands(std::slice::from_ref(&*path)).into());
    });
    let d = Rc::clone(&desk);
    ui.on_free(move |page, tool, x0, y0, x1, y1| {
        if tool == 15 {
            d.request(Action::Insert(page.max(0) as usize, x0, y0));
            return;
        }
        if (7..=13).contains(&tool) {
            let mut points = if tool == 7 {
                std::mem::take(&mut *stroke.borrow_mut())
            } else {
                Vec::new()
            };
            if points.is_empty() {
                points.push((x0, y0));
            }
            points.push((x1, y1));
            d.review(page.max(0) as usize, points);
            return;
        }
        d.request(Action::Area(page.max(0) as usize, tool, (x0, y0), (x1, y1)));
    });
    let d = Rc::clone(&desk);
    ui.on_place_note(move |page, x, y| {
        let at = (x >= 0.0 && y >= 0.0).then_some((x, y));
        d.request(Action::Note(page.max(0) as usize, at));
    });
    let d = Rc::clone(&desk);
    ui.on_pick(move |page, x, y| {
        let found = d
            .parts
            .state
            .borrow_mut()
            .comment_at(page.max(0) as usize, x, y);
        let Some(win) = d.weak.upgrade() else {
            return false;
        };
        let ui = win.global::<Markup>();
        let (speaks, moves) = {
            let s = d.parts.state.borrow();
            let mark = s.markup.list.iter().find(|m| Some(m.id) == found);
            (
                mark.is_some_and(|m| m.kind == MarkKind::Note || !m.text.is_empty()),
                mark.is_some_and(|m| m.can_move),
            )
        };
        if moves {
            d.select(found);
            win.global::<Signing>().set_grab(true);
            return true;
        }
        // Links under a silent highlight still open while the list is closed.
        if !ui.get_open() && !speaks {
            d.select(None);
            return false;
        }
        d.select(found);
        if speaks {
            ui.set_open(true);
        }
        found.is_some()
    });
    let d = Rc::clone(&desk);
    ui.on_select(move |row| {
        let id = d.id_at(row);
        d.select(id);
        let Some(win) = d.weak.upgrade() else { return };
        let place = {
            let s = d.parts.state.borrow();
            s.markup
                .list
                .iter()
                .find(|m| Some(m.id) == id)
                .and_then(|m| Some((m.page, s.view_rects(m).first()?.y)))
        };
        if let Some((page, y)) = place {
            win.invoke_travel(page as i32, y, false);
        }
        // Its frame has the keys that change it.
        if win.global::<Signing>().get_placed() {
            win.global::<Signing>().set_grab(true);
        }
    });
    let d = Rc::clone(&desk);
    ui.on_recolor(move |row, color| {
        let Some(win) = d.weak.upgrade() else { return };
        let color = win
            .global::<Markup>()
            .get_colors()
            .row_data(color.max(0) as usize);
        if let (Some(id), Some(c)) = (d.id_at(row), color) {
            d.request(Action::Recolor(id, [c.red(), c.green(), c.blue()]));
        }
    });
    let d = Rc::clone(&desk);
    ui.on_remove(move |row| {
        if let Some(id) = d.id_at(row) {
            d.request(Action::Remove(id));
        }
    });
    let d = Rc::clone(&desk);
    ui.on_reply(move |row| {
        let (Some(id), Some(win)) = (d.id_at(row), d.weak.upgrade()) else {
            return;
        };
        let notice = d.parts.state.borrow().edit.comment_notice();
        if notice.is_refusal() {
            win.set_error_text(refusal(notice, win.get_rtl()).into());
            return;
        }
        d.select(Some(id));
        {
            let mut s = d.parts.state.borrow_mut();
            if s.markup.selected != Some(id) {
                return;
            }
            s.markup.replying = Some(id);
            s.markup.edited = None;
            sync(&win, &mut s);
        }
        let ui = win.global::<Markup>();
        ui.set_focus_editor(ui.get_focus_editor().wrapping_add(1).max(1));
    });
    let d = Rc::clone(&desk);
    ui.on_leave_reply(move || {
        if let Some(win) = d.weak.upgrade() {
            let mut s = d.parts.state.borrow_mut();
            s.stop_reply();
            sync(&win, &mut s);
        }
    });
    let d = Rc::clone(&desk);
    ui.on_set_state(move |row, state| {
        let state = usize::try_from(state).ok().and_then(|i| STATES.get(i));
        if let (Some(id), Some(mut state)) = (d.id_at(row), state.copied()) {
            let Some(win) = d.weak.upgrade() else { return };
            let author = win.global::<Markup>().get_author();
            let own = |m: &&Mark| m.id == id && m.state == state && m.state_by == author.trim();
            if d.parts.state.borrow().markup.list.iter().any(|m| own(&m)) {
                state = ReviewState::None;
            }
            d.request(Action::State(id, state));
        }
    });
    let d = Rc::clone(&desk);
    ui.on_commit(move || d.commit());
    let d = Rc::clone(&desk);
    ui.on_boxes(move |page, _| {
        let boxes = d.parts.state.borrow().selected_boxes(page.max(0) as usize);
        Rc::new(VecModel::from(boxes)).into()
    });
    let d = Rc::clone(&desk);
    ui.on_answer(move |answer| {
        let Some(win) = d.weak.upgrade() else { return };
        win.global::<Markup>().set_question("".into());
        let waiting = d.pending().take();
        let asked = d.asked.take();
        if answer == 0 {
            // Put the old words back, or the same question returns.
            let mut s = d.parts.state.borrow_mut();
            s.stop_reply();
            s.markup.edited = None;
            sync(&win, &mut s);
            super::forms::put_back(&win, &mut s);
            drop(s);
            d.edited();
            return;
        }
        match asked {
            Asked::Signed => d.told.set(true),
            Asked::Copy => d.told_copy.set(true),
            Asked::Save => {}
        }
        let mut answered = asked == Asked::Save;
        let mut fits = true;
        for action in waiting {
            if matches!(action, Action::Save(..)) && !fits {
                break;
            }
            // Only a save was agreed to for good. Anything else may bring one more question.
            fits &= if std::mem::take(&mut answered) {
                d.run(&win, action)
            } else {
                d.request_now(action)
            };
        }
        d.edited();
    });
    let d = Rc::clone(&desk);
    win.on_refresh_comments(move || {
        if let Some(win) = d.weak.upgrade() {
            let mut s = d.parts.state.borrow_mut();
            // Never replace words being typed.
            if !win.get_inline_editor_focused() {
                sync(&win, &mut s);
            }
        }
    });
    let d = Rc::clone(&desk);
    let filler = super::forms::bind(win, &desk, can_save);
    super::sign::bind(win, &desk);
    super::writing::bind(win, &desk);
    let f = Rc::clone(&filler);
    let late = {
        let d = Rc::clone(&desk);
        let late: Rc<LateSave> = Rc::new(move |win: &ViewerWindow, later| d.save_late(win, later));
        desk.parts.state.borrow_mut().late_save = Some(Rc::downgrade(&late));
        late
    };
    win.on_organize_save(move |compact, decrypt| {
        // Only this keeps it, so it is gone once another file shows.
        let _late = &late;
        if let Some(win) = d.weak.upgrade() {
            super::bookmarks::settle(&win);
        }
        if super::writing::settle(&d) && f.commit() {
            d.request(Action::Save(compact, decrypt, take_chosen()));
        }
    });
    let d = Rc::clone(&desk);
    let f = Rc::clone(&filler);
    // Whether the typed words don't fit, and whether a comment or an answer has them.
    let finish = Rc::new(move || {
        if let Some(win) = d.weak.upgrade() {
            // Leaving the field would drop a word that an input method has not finished.
            super::composing::finish(win.window());
            super::bookmarks::settle(&win);
        }
        let typed = super::writing::settle(&d);
        let (kept, all) = d.keep_all();
        (!f.commit() || !typed || !kept, all)
    });
    let last = Rc::clone(&finish);
    win.on_finish_last_words(move || {
        let (stuck, all) = last();
        stuck || !all
    });
    win.on_finish_typing(move || finish().0);
    let d = Rc::clone(&desk);
    win.on_save_warning(move || {
        let Some(win) = d.weak.upgrade() else {
            return SharedString::new();
        };
        let s = d.parts.state.borrow();
        let compact = win.get_save_compact() || s.edit.protection().is_some();
        let notice = s.edit.save_notice(compact);
        if !matches!(notice, EditNotice::Signed | EditNotice::Certified(_)) {
            return SharedString::new();
        }
        let pages = !s.edit.pages_untouched();
        warning(notice, pages, compact, win.get_rtl()).into()
    });
    let d = Rc::clone(&desk);
    win.on_save_answered(move |compact, decrypt| {
        let Some(win) = d.weak.upgrade() else {
            return false;
        };
        if win.global::<crate::Tabs>().get_untitled() {
            win.global::<crate::Tabs>().invoke_save_as();
            return false;
        }
        let place = d.parts.state.borrow().save_place.clone();
        if place.is_some_and(|place| super::drives::keeps_waiting(&place.borrow())) {
            let said = if win.get_rtl() {
                "لم يستجب القرص بعد، فلم يُحفظ شيء. حاول بعد قليل، أو استخدم «حفظ باسم»."
            } else {
                "The drive has not answered yet, so nothing was saved. Try again in a moment, or use Save As."
            };
            win.set_error_text(said.into());
            return false;
        }
        super::bookmarks::settle(&win);
        if !super::writing::settle(&d) {
            return false;
        }
        if !d.keep() {
            return false;
        }
        // A change that waits for an answer is not in the file yet.
        if !filler.settle() || !d.pending().borrow().is_empty() {
            return false;
        }
        (d.parts.save)(&win, compact, decrypt);
        true
    });

    let state = Rc::clone(&desk.parts.state);
    let mut s = state.borrow_mut();
    // Nobody is typing yet. A file that shows again must not take the words in the editor for its
    // own, because they were typed in another file.
    s.stop_reply();
    s.markup.edited = None;
    sync(win, &mut s);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_written_and_shown() {
        let now = pdf_date();
        assert_eq!(now.len(), "D:20261223101500Z".len());
        assert_eq!(day(&now).len(), 10);
        assert_eq!(day("D:20261223101500+03'00'"), "2026-12-23");
        assert_eq!(day("yesterday"), "");
        assert_eq!(day(""), "");
        assert_eq!(day("D:٢٠٢٦"), "");
    }

    #[test]
    fn a_printed_list_names_an_attached_file() {
        let limits = wathaeq_core::Limits::standalone();
        let blank = wathaeq_core::create::blank(1, wathaeq_core::PageSize::A4, limits).unwrap();
        let mut edit = EditSession::open(blank, limits).unwrap();
        let at = (0, [20., 40., 40., 40., 20., 20., 40., 20.]);
        edit.attach_file("data.txt", b"rows".as_slice().into(), Some(at))
            .unwrap();
        let rows = edit.marks().0;
        assert_eq!(rows.len(), 1);
        for (rtl, name) in [(false, "Attached file"), (true, "ملف مرفق")] {
            let page = String::from_utf8(summary(&rows, rtl)).unwrap();
            assert!(page.contains(name), "{page}");
        }
    }

    #[test]
    fn rows_change_in_place() {
        let model = VecModel::from(vec![1, 2, 3]);
        sync_rows(&model, vec![1, 5]);
        assert_eq!(model.iter().collect::<Vec<_>>(), [1, 5]);
        sync_rows(&model, vec![1, 5, 6, 7]);
        assert_eq!(model.iter().collect::<Vec<_>>(), [1, 5, 6, 7]);
    }
}
