// SPDX-License-Identifier: MPL-2.0
//! Highlights, underlines, strikes and notes as standard PDF annotations.
//!
//! Marks live in the undoable patch of an [`EditSession`]. When the document is saved or
//! shown, they are written as one incremental revision on top of the source file, so its
//! bytes stay as they were and every other entry of a page survives.

use crate::document::{Document, Rect};
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::pages::{ensure_not_truncated, EditSession, PageOrigin};
use crate::security::decode_pdf_string_bounded;
use crate::sign_picture::SignPicture;
use crate::writer::{
    checked_pdf_gen, convert_dict_preserving_refs, convert_maybe_ref_preserving,
    inspect_pdf_base_xref, IncrementalWriter, PdfBuilder, PdfVal,
};
use hayro_interpret::kurbo::Point;
use hayro_interpret::util::TransformExt;
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier,
    String as HString,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

mod attachments;
mod drawing;
pub mod exchange;
mod measure;
mod proof;
mod threads;
mod typed;
pub use drawing::Drawing;
use drawing::StoredDrawing;
pub use measure::{number as measurement_number, Measurement, Unit};
pub use threads::ReviewState;
use threads::{taken_along, Decision, Link, Threads};
pub use typed::{fonts_read, measure_text, typed_text, untypable_letters, TEXT_SIZES};

/// Longest text kept in one note or comment, in characters.
pub const MAX_MARK_TEXT: usize = 32_000;
/// Room for a comment of [`MAX_MARK_TEXT`] characters in any encoding, with the mark before it.
const MAX_CONTENTS_BYTES: usize = 4 * MAX_MARK_TEXT + 8;
/// Most marks listed for one document. More are still drawn and kept.
pub const MAX_LISTED_MARKS: usize = 5_000;
/// Side of a note's icon, in points.
pub const NOTE_SIZE: f32 = 20.0;

/// Four corners in PDF user space: top left, top right, bottom left, bottom right
/// as the reader sees the page.
pub type Quad = [f64; 8];

/// What a mark is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarkKind {
    /// Coloured band behind text.
    Highlight,
    /// Line under text.
    Underline,
    /// Line through text.
    StrikeOut,
    /// Wavy underline on one or more lines.
    Squiggly,
    /// Insert the supplied text at this caret.
    Caret,
    /// A strike and its grouped insertion caret, edited as one comment.
    ReplaceText,
    /// Length of a single line.
    Distance,
    /// Length of a connected path.
    Perimeter,
    /// Enclosed area of a polygon.
    Area,
    /// A note pinned to a place on the page.
    Note,
    /// Text typed straight onto the page.
    TextBox,
    /// A picture of a signature that this app put there.
    Signature,
    /// A freehand pen stroke.
    Ink,
    /// A straight segment.
    Line,
    /// A segment with an arrowhead.
    Arrow,
    /// A rectangular review box.
    Rectangle,
    /// An ellipse.
    Oval,
    /// Text with a bent leader.
    Callout,
    /// A rubber stamp with a shaped label.
    Stamp,
    /// A file attached at a point on a page.
    FileAttachment,
    /// Any other comment made by another app (drawing, stamp, shape…).
    Other,
}

impl MarkKind {
    fn subtype(self) -> &'static [u8] {
        match self {
            Self::Highlight => b"Highlight",
            Self::Underline => b"Underline",
            Self::StrikeOut | Self::ReplaceText => b"StrikeOut",
            Self::Squiggly => b"Squiggly",
            Self::Caret => b"Caret",
            Self::Perimeter => b"PolyLine",
            Self::Area => b"Polygon",
            Self::Note => b"Text",
            Self::FileAttachment => b"FileAttachment",
            Self::TextBox => b"FreeText",
            Self::Signature | Self::Stamp => b"Stamp",
            Self::Callout => b"FreeText",
            Self::Ink => b"Ink",
            Self::Distance | Self::Line | Self::Arrow => b"Line",
            Self::Rectangle => b"Square",
            Self::Oval => b"Circle",
            Self::Other => b"",
        }
    }

    fn from_subtype(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"Highlight" => Self::Highlight,
            b"Underline" => Self::Underline,
            b"StrikeOut" => Self::StrikeOut,
            b"Text" => Self::Note,
            b"FileAttachment" => Self::FileAttachment,
            b"FreeText" => Self::TextBox,
            b"Squiggly" => Self::Squiggly,
            b"Caret" => Self::Caret,
            b"Ink" | b"Square" | b"Circle" | b"Line" | b"Polygon" | b"PolyLine" | b"Stamp" => {
                Self::Other
            }
            _ => return None,
        })
    }

    /// Kinds this app draws itself.
    fn drawn_here(self) -> bool {
        matches!(
            self,
            Self::Highlight
                | Self::Underline
                | Self::StrikeOut
                | Self::Squiggly
                | Self::Caret
                | Self::ReplaceText
                | Self::Note
        )
    }

    fn dimension(self) -> bool {
        matches!(self, Self::Distance | Self::Perimeter | Self::Area)
    }

    fn drawing(self) -> bool {
        matches!(
            self,
            Self::Ink | Self::Line | Self::Arrow | Self::Rectangle | Self::Oval
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum MarkRef {
    /// Position in the page's `/Annots` array.
    Existing(usize),
    New(u64),
}

/// Stable name of a mark within one editing session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MarkId {
    source: usize,
    page: usize,
    mark: MarkRef,
}

/// A mark as listed at the side of the document.
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    /// Identity for later edits.
    pub id: MarkId,
    /// Zero-based position of its page in the edited document.
    pub page: usize,
    /// What it is.
    pub kind: MarkKind,
    /// Marked areas in PDF user space.
    pub quads: Vec<Quad>,
    /// Colour, if the file gives one.
    pub color: Option<[u8; 3]>,
    /// The comment's text.
    pub text: String,
    /// Author, if given.
    pub author: String,
    /// `D:YYYYMMDD…` date of the last change, if given.
    pub date: String,
    /// The colour can be changed here.
    pub can_recolor: bool,
    /// The text can be changed here.
    pub can_edit_text: bool,
    /// The mark can be deleted.
    pub can_delete: bool,
    /// The mark can be moved and resized.
    pub can_move: bool,
    /// Height of the letters in points, for text typed with this app.
    pub size: Option<f32>,
    /// The first comment of the thread, when this is a reply.
    pub answers: Option<MarkId>,
    /// What was decided about it last, and by whom.
    pub state: ReviewState,
    /// Who decided, if given.
    pub state_by: String,
}

/// A mark to add. `date` is a PDF date such as `D:20261223101500Z`.
#[derive(Debug, Clone, PartialEq)]
pub struct NewMark {
    /// Annotation kind. Use the corresponding add method for drawings and text.
    pub kind: MarkKind,
    /// One area per line of text, or one free area. A note uses its icon's area.
    pub quads: Vec<Quad>,
    /// Colour.
    pub color: [u8; 3],
    /// Comment text, may be empty.
    pub text: String,
    /// Author, left out when empty.
    pub author: String,
    /// Creation date, left out when empty.
    pub date: String,
}

/// What a change to the file would mean, so the reader can be told first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditNotice {
    /// Nothing special.
    Free,
    /// Encrypted, and its permissions do not allow comments.
    Restricted,
    /// Encrypted. A changed copy could not keep the protection.
    Protected,
    /// Only part of the document was read.
    Truncated,
    /// Signed: readers will report changes made after signing.
    Signed,
    /// Certified, with the level of changes the author allows (1 none, 2 forms, 3 comments).
    Certified(u8),
}

impl EditNotice {
    /// The change cannot be made at all.
    pub fn is_refusal(self) -> bool {
        matches!(self, Self::Restricted | Self::Protected | Self::Truncated)
    }
}

/// How this app names the signatures it adds, to know them again.
const SIGNATURE_NAME: &str = "wathaeq-signature-";

/// A comment's dictionary, with its object number when it has one.
type FoundDict = (PdfVal, Option<(u32, u16)>);

#[derive(Debug, Clone)]
struct Added {
    id: u64,
    source: usize,
    page: usize,
    mark: NewMark,
    /// What a signature looks like.
    art: Option<Arc<SignPicture>>,
    /// Height of the letters of typed text.
    typed: Option<f32>,
    drawing: Option<StoredDrawing>,
    measurement: Option<Measurement>,
    /// The comment this is a reply to, or a decision about.
    answers: Option<MarkRef>,
    state: Option<ReviewState>,
    file: Option<attachments::File>,
    /// The name it had in the file it was imported from, empty when that gave it none. `None` for
    /// what was made here.
    name: Option<String>,
}

impl Added {
    /// Its name without what tells the tools of this app. Empty when it was imported without one,
    /// and then a saved file gives it none either.
    fn plain_name(&self) -> String {
        match (&self.name, self.typed) {
            (Some(name), _) => name.clone(),
            (None, Some(_)) => format!("{}-{}", self.mark.date, self.id),
            (None, None) => format!("wathaeq-{}-{}", self.mark.date, self.id),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Change {
    /// The new place of a signature or of typed text.
    quad: Option<Quad>,
    /// The new height of the letters of typed text.
    typed: Option<f32>,
    color: Option<[u8; 3]>,
    text: Option<String>,
    date: String,
    deleted: bool,
}

/// Every mark change of one document state. Cheap to snapshot behind an `Arc`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Marks {
    added: Vec<Added>,
    changed: BTreeMap<(usize, usize, usize), Change>,
    /// Changes to the EmbeddedFiles tree, indexed by its original binary keys.
    files: BTreeMap<Vec<u8>, Option<attachments::File>>,
    /// Values filled into form fields.
    pub(crate) entries: crate::forms::Entries,
}

impl Marks {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
            && self.added.is_empty()
            && self.changed.is_empty()
            && self.entries.is_empty()
    }

    /// Removing a widget shifts subsequent annotation indices, including pending replies.
    pub(crate) fn widget_removed(&mut self, source: usize, page: usize, pos: usize) {
        self.changed = std::mem::take(&mut self.changed)
            .into_iter()
            .map(|((s, p, i), change)| {
                let index = if (s, p) == (source, page) && i > pos {
                    i - 1
                } else {
                    i
                };
                ((s, p, index), change)
            })
            .collect();
        for added in &mut self.added {
            if (added.source, added.page) == (source, page) {
                if let Some(MarkRef::Existing(i)) = &mut added.answers {
                    if *i > pos {
                        *i -= 1;
                    }
                }
            }
        }
    }

    /// Form values are the only change.
    pub(crate) fn only_entries(&self) -> bool {
        self.files.is_empty()
            && self.added.is_empty()
            && self.changed.is_empty()
            && self.entries.designs.is_empty()
    }

    pub(crate) fn sources(&self) -> BTreeSet<usize> {
        self.added
            .iter()
            .map(|a| a.source)
            .chain(self.changed.keys().map(|k| k.0))
            .chain(self.entries.sources())
            .chain((!self.files.is_empty()).then_some(0))
            .collect()
    }
}

packed!(enum MarkKind {
    0: Highlight {}, 1: Underline {}, 2: StrikeOut {}, 3: Note {}, 4: TextBox {}, 5: Signature {},
    6: Other {}, 7: Ink {}, 8: Line {}, 9: Arrow {}, 10: Rectangle {}, 11: Oval {}, 12: Callout {}, 13: Stamp {}, 14: FileAttachment {},
    15: Squiggly {}, 16: Caret {}, 17: ReplaceText {},
    18: Distance {}, 19: Perimeter {}, 20: Area {},
});
packed!(enum MarkRef { 0: Existing { 0: index }, 1: New { 0: id } });
packed!(struct NewMark { kind, quads, color, text, author, date });
packed!(enum ReviewState {
    0: None {}, 1: Accepted {}, 2: Rejected {}, 3: Cancelled {}, 4: Completed {},
});
packed!(struct Added {
    id, source, page, mark, art, typed since 3, drawing since 6, measurement since 7, answers, state, file since 7,
    name since 9,
});
packed!(struct Change { quad, typed since 3, color, text, date, deleted });
packed!(struct Marks { added, changed, entries, files since 7 });

/// An annotation read from a source page.
struct Existing {
    index: usize,
    /// The comment it answers.
    answers: Option<u32>,
    /// It only belongs together with that comment, and is no reply.
    grouped: bool,
    kind: MarkKind,
    quads: Vec<Quad>,
    color: Option<[u8; 3]>,
    text: String,
    author: String,
    date: String,
    flags: i64,
    /// Height of the letters, when this app typed them.
    typed: Option<f32>,
}

impl Document {
    /// Convert a displayed point (top left origin, page rotation applied) to PDF user space.
    pub fn display_to_user(&self, page: usize, x: f32, y: f32) -> Result<(f64, f64)> {
        self.page_info(page)?;
        let t = self.raw_pdf().pages()[page]
            .initial_transform(true)
            .to_kurbo();
        let p = t.inverse() * Point::new(f64::from(x), f64::from(y));
        if p.x.is_finite() && p.y.is_finite() {
            Ok((p.x, p.y))
        } else {
            Err(Error::InvalidPdf("page has no usable geometry".into()))
        }
    }

    /// The user-space corners of a displayed rectangle.
    pub fn display_quad(&self, page: usize, r: Rect) -> Result<Quad> {
        let mut out = [0.0; 8];
        for (i, (x, y)) in [
            (r.x, r.y),
            (r.x + r.w, r.y),
            (r.x, r.y + r.h),
            (r.x + r.w, r.y + r.h),
        ]
        .into_iter()
        .enumerate()
        {
            let (ux, uy) = self.display_to_user(page, x, y)?;
            out[i * 2] = ux;
            out[i * 2 + 1] = uy;
        }
        Ok(out)
    }

    /// The displayed bounds of user-space corners.
    pub fn quad_display(&self, page: usize, quad: &Quad) -> Result<Rect> {
        self.page_info(page)?;
        let t = self.raw_pdf().pages()[page]
            .initial_transform(true)
            .to_kurbo();
        let [x0, y0, x1, y1] = bounds(
            quad.as_chunks::<2>()
                .0
                .iter()
                .map(|&[x, y]| t * Point::new(x, y))
                .map(|p| (p.x, p.y)),
        );
        Ok(Rect {
            x: x0 as f32,
            y: y0 as f32,
            w: (x1 - x0) as f32,
            h: (y1 - y0) as f32,
        })
    }

    /// What adding comments to this document would mean.
    pub fn comment_notice(&self) -> EditNotice {
        let report = self.security_report();
        if report.encryption.encrypted {
            // Bit 6 allows comments. Revision 2 and later share its meaning.
            let allowed = report.encryption.binding().is_none_or(|p| p & 32 != 0);
            return if allowed {
                EditNotice::Protected
            } else {
                EditNotice::Restricted
            };
        }
        if self.has_unexposed_pages() {
            return EditNotice::Truncated;
        }
        if let Some(level) = certified_level(self) {
            return EditNotice::Certified(level);
        }
        if report.signatures.iter().any(|s| s.contents_len > 0) {
            return EditNotice::Signed;
        }
        EditNotice::Free
    }
}

fn certified_level(doc: &Document) -> Option<u8> {
    let xref = doc.raw_pdf().xref();
    let sig = xref
        .get::<HDict<'_>>(xref.root_id())?
        .get::<HDict<'_>>(b"Perms")?
        .get::<HDict<'_>>(b"DocMDP")?;
    let level = sig
        .get::<HArray<'_>>(b"Reference")
        .and_then(|refs| {
            refs.filter_iter::<HDict<'_>>().take(16).find(|r| {
                r.get::<HName<'_>>(b"TransformMethod")
                    .is_some_and(|n| n.as_ref() == b"DocMDP")
            })
        })
        .and_then(|r| r.get::<HDict<'_>>(b"TransformParams"))
        .and_then(|p| p.get::<i32>(b"P"));
    // The standard's default is 2.
    Some(match level {
        Some(1) => 1,
        Some(3) => 3,
        _ => 2,
    })
}

fn bounds(points: impl Iterator<Item = (f64, f64)>) -> [f64; 4] {
    points.fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |b, (x, y)| [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)],
    )
}

fn quads_bounds(quads: &[Quad]) -> [f64; 4] {
    bounds(
        quads
            .iter()
            .flat_map(|q| q.as_chunks::<2>().0.iter().map(|&[x, y]| (x, y))),
    )
}

/// Put corners in top left, top right, bottom left, bottom right order. Writers disagree:
/// some go around the box, starting at the bottom left as the standard's figure shows.
fn normalize_quad(q: Quad) -> Quad {
    let [ax, ay, bx, by, cx, cy, dx, dy] = q;
    let around = (bx - ax) * (dx - cx) + (by - ay) * (dy - cy) < 0.0;
    if around {
        [dx, dy, cx, cy, ax, ay, bx, by]
    } else {
        q
    }
}

fn color_array([r, g, b]: [u8; 3]) -> PdfVal {
    PdfVal::Array(
        [r, g, b]
            .into_iter()
            .map(|c| PdfVal::Real((f64::from(c) / 255.0 * 10_000.0).round() / 10_000.0))
            .collect(),
    )
}

fn read_color(dict: &HDict<'_>) -> Option<[u8; 3]> {
    read_color_at(dict, b"C")
}

fn read_color_at(dict: &HDict<'_>, key: &[u8]) -> Option<[u8; 3]> {
    let c: Vec<f64> = dict
        .get::<HArray<'_>>(key)?
        .iter::<f64>()
        .take(5)
        .map(|v| v.clamp(0.0, 1.0))
        .collect();
    let rgb = match c[..] {
        [g] => [g; 3],
        [r, g, b] => [r, g, b],
        [c, m, y, k] => [c, m, y].map(|v| (1.0 - v) * (1.0 - k)),
        _ => return None,
    };
    Some(rgb.map(|v| (v * 255.0).round() as u8))
}

fn read_text(dict: &HDict<'_>, key: &[u8], limits: Limits) -> String {
    dict.get::<HString<'_>>(key)
        .map(|s| decode_text(s.as_bytes(), limits.max_string_bytes))
        .unwrap_or_default()
}

fn decode_text(bytes: &[u8], most: usize) -> String {
    decode_pdf_string_bounded(bytes, most)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

/// How many bytes of what the comments say are still read. Many of them can share one long string,
/// so there is a limit for all of them together.
struct Room {
    page: usize,
    document: usize,
    /// Something did not fit. A comment that is too long on its own does not count.
    cut: bool,
}

impl Room {
    fn new(limits: Limits) -> Self {
        let most = limits.max_page_text_bytes.saturating_mul(16);
        Self {
            page: 0,
            document: most.clamp(MAX_CONTENTS_BYTES, exchange::MAX_BYTES),
            cut: false,
        }
    }

    fn next_page(&mut self, limits: Limits) {
        self.page = limits.max_page_text_bytes.max(MAX_CONTENTS_BYTES);
    }

    /// Take what is read of so many bytes.
    fn take(&mut self, bytes: usize) -> usize {
        let left = self.page.min(self.document);
        self.cut |= bytes > left;
        let used = bytes.min(left).min(MAX_CONTENTS_BYTES);
        self.page -= used;
        self.document -= used;
        used
    }
}

/// What a comment says, as far as there is room for it.
fn read_contents(dict: &HDict<'_>, room: &mut Room) -> String {
    let Some(s) = dict.get::<HString<'_>>(b"Contents") else {
        return String::new();
    };
    match room.take(s.as_bytes().len()) {
        0 => String::new(),
        used => decode_text(s.as_bytes(), used),
    }
}

fn read_quads(dict: &HDict<'_>, kind: MarkKind) -> Vec<Quad> {
    if !matches!(kind, MarkKind::Note | MarkKind::TextBox) {
        if let Some(points) = dict.get::<HArray<'_>>(b"QuadPoints") {
            let values: Vec<f64> = points.iter::<f64>().take(8 * 4096).collect();
            let quads: Vec<Quad> = values
                .as_chunks::<8>()
                .0
                .iter()
                .filter(|q| q.iter().all(|v| v.is_finite()))
                .map(|q| normalize_quad(*q))
                .collect();
            if !quads.is_empty() {
                return quads;
            }
        }
    }
    dict.get::<hayro_syntax::object::Rect>(b"Rect")
        .map(|r| {
            let (x0, x1) = (r.x0.min(r.x1), r.x0.max(r.x1));
            let (y0, y1) = (r.y0.min(r.y1), r.y0.max(r.y1));
            vec![[x0, y1, x1, y1, x0, y0, x1, y0]]
        })
        .unwrap_or_default()
}

fn read_existing(doc: &Document, page: usize) -> Vec<Existing> {
    read_page(doc, page, &mut Room::new(doc.limits())).0
}

/// What each annotation of a page names. A save keeps or drops all of them, so none is left out.
fn read_links(doc: &Document, page: usize) -> Vec<Link> {
    let xref = doc.raw_pdf().xref();
    let pages = doc.raw_pdf().pages();
    let annots = pages
        .get(page)
        .and_then(|p| p.raw().get::<HArray<'_>>(b"Annots"));
    let Some(annots) = annots else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (index, item) in annots.raw_iter().enumerate() {
        let (dict, object) = match item {
            MaybeRef::Ref(r) => (xref.get::<HDict<'_>>(r.into()), Some(r.obj_number)),
            MaybeRef::NotRef(HObject::Dict(d)) => (Some(d), None),
            MaybeRef::NotRef(_) => (None, None),
        };
        if let Some(dict) = dict {
            out.push(Link::read(index, object, &dict));
        }
    }
    out
}

/// The entries of a page that go when those at `deleted` do, themselves included.
pub(crate) fn with_followers(
    doc: &Document,
    page: usize,
    deleted: &BTreeSet<usize>,
) -> BTreeSet<usize> {
    taken_along(&read_links(doc, page), deleted)
}

/// What kind of comment an annotation is and where, unless it is hidden or nowhere.
fn read_place(dict: &HDict<'_>, kind: MarkKind, limits: Limits) -> Option<(MarkKind, Vec<Quad>)> {
    if dict.get::<i32>(b"F").unwrap_or(0) & 2 != 0 {
        return None;
    }
    let signed =
        kind == MarkKind::Other && read_text(dict, b"NM", limits).starts_with(SIGNATURE_NAME);
    let kind = if signed { MarkKind::Signature } else { kind };
    let kind = measure::recognize(dict).unwrap_or_else(|| drawing::recognize(dict, kind, limits));
    let quads = read_quads(dict, kind);
    (!quads.is_empty()).then_some((kind, quads))
}

/// Take the comments of a page from `room` as [`read_page`] does, without reading them.
fn measure_page(doc: &Document, page: usize, room: &mut Room) {
    let limits = doc.limits();
    room.next_page(limits);
    let xref = doc.raw_pdf().xref();
    let pages = doc.raw_pdf().pages();
    let annots = pages
        .get(page)
        .and_then(|p| p.raw().get::<HArray<'_>>(b"Annots"));
    let Some(annots) = annots else { return };
    for item in annots.raw_iter().take(limits.max_page_annotations) {
        let dict = match item {
            MaybeRef::Ref(r) => xref.get::<HDict<'_>>(r.into()),
            MaybeRef::NotRef(HObject::Dict(d)) => Some(d),
            MaybeRef::NotRef(_) => None,
        };
        let Some(dict) = dict.filter(|d| !d.contains_key(b"StateModel")) else {
            continue;
        };
        let kind = dict
            .get::<HName<'_>>(b"Subtype")
            .and_then(|n| MarkKind::from_subtype(n.as_ref()));
        if kind
            .and_then(|kind| read_place(&dict, kind, limits))
            .is_some()
        {
            let contents = dict.get::<HString<'_>>(b"Contents");
            room.take(contents.map_or(0, |s| s.as_bytes().len()));
        }
    }
}

/// The comments of a page, and the decisions about them. What they say is taken from `room`.
fn read_page(doc: &Document, page: usize, room: &mut Room) -> (Vec<Existing>, Vec<Decision>) {
    let limits = doc.limits();
    room.next_page(limits);
    let (mut out, mut decisions) = (Vec::new(), Vec::new());
    let Some(raw) = doc.raw_pdf().pages().get(page) else {
        return (out, decisions);
    };
    let Some(annots) = raw.raw().get::<HArray<'_>>(b"Annots") else {
        return (out, decisions);
    };
    let xref = doc.raw_pdf().xref();
    let mut strikes = HashMap::new();
    for (index, item) in annots
        .raw_iter()
        .take(limits.max_page_annotations)
        .enumerate()
    {
        let (dict, object) = match item {
            MaybeRef::Ref(r) => (xref.get::<HDict<'_>>(r.into()), Some(r.obj_number)),
            MaybeRef::NotRef(HObject::Dict(d)) => (Some(d), None),
            MaybeRef::NotRef(_) => (None, None),
        };
        let Some(dict) = dict else { continue };
        let Some(kind) = dict
            .get::<HName<'_>>(b"Subtype")
            .and_then(|n| MarkKind::from_subtype(n.as_ref()))
        else {
            continue;
        };
        // Review states ("Accepted", "Marked") hang off a comment. They are not comments.
        let flags = dict.get::<i32>(b"F").map_or(0, i64::from);
        if dict.contains_key(b"StateModel") {
            decisions.push(Decision::read(object, &dict, |key| {
                read_text(&dict, key, limits)
            }));
            continue;
        }
        let Some((kind, mut quads)) = read_place(&dict, kind, limits) else {
            continue;
        };
        let mut color = read_color(&dict);
        let mut typed = None;
        if matches!(
            kind,
            MarkKind::TextBox | MarkKind::Callout | MarkKind::Stamp
        ) {
            if let Some((size, ink, quad)) = typed::read(&dict, limits) {
                (typed, color, quads) = (Some(size), Some(ink), vec![quad]);
            } else if kind == MarkKind::Stamp {
                // It was written without a font, and only says how its words run.
                let degrees = dict.get::<i32>(b"Rotate").unwrap_or(0);
                quads = vec![typed::turned(quads_bounds(&quads), degrees)];
            }
        }
        if let (MarkKind::StrikeOut, Some(id)) = (kind, object) {
            strikes.insert(id, out.len());
        }
        out.push(Existing {
            index,
            answers: dict.get_ref(b"IRT").map(|r| r.obj_number),
            grouped: dict
                .get::<HName<'_>>(b"RT")
                .is_some_and(|n| n.as_ref() == b"Group"),
            kind,
            quads,
            color,
            text: read_contents(&dict, room),
            author: read_text(&dict, b"T", limits),
            date: read_text(&dict, b"M", limits),
            flags,
            typed,
        });
    }
    // The primary strike owns the group text. Leave unrelated grouped marks alone.
    let mut companions = BTreeSet::new();
    let mut pairs = Vec::new();
    for e in out
        .iter()
        .filter(|e| e.grouped && e.kind == MarkKind::Caret)
    {
        if let Some(&strike) = e.answers.as_ref().and_then(|id| strikes.get(id)) {
            companions.insert(e.index);
            pairs.push((strike, e.text.clone()));
        }
    }
    for (strike, proposal) in pairs {
        out[strike].kind = MarkKind::ReplaceText;
        if out[strike].text.is_empty() {
            out[strike].text = proposal;
        }
    }
    out.retain(|e| !companions.contains(&e.index));
    (out, decisions)
}

impl Existing {
    fn reply_to(&self) -> Option<u32> {
        self.answers.filter(|_| !self.grouped)
    }
}

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

fn num(out: &mut Vec<u8>, v: f64) {
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    out.extend_from_slice(if s.is_empty() || s == "-0" {
        b"0"
    } else {
        s.as_bytes()
    });
    out.push(b' ');
}

fn fill_color(out: &mut Vec<u8>, [r, g, b]: [u8; 3]) {
    for c in [r, g, b] {
        num(out, f64::from(c) / 255.0);
    }
    out.extend_from_slice(b"rg\n");
}

/// Fill the part of `q` between the given fractions across (u) and down (v).
fn patch(out: &mut Vec<u8>, q: &Quad, [u0, v0, u1, v1]: [f64; 4]) {
    let at = |u: f64, v: f64| {
        let top = (q[0] + (q[2] - q[0]) * u, q[1] + (q[3] - q[1]) * u);
        let low = (q[4] + (q[6] - q[4]) * u, q[5] + (q[7] - q[5]) * u);
        (top.0 + (low.0 - top.0) * v, top.1 + (low.1 - top.1) * v)
    };
    let corners = [at(u0, v0), at(u1, v0), at(u1, v1), at(u0, v1)];
    let [x0, y0, x1, y1] = bounds(corners.into_iter());
    let near = |a: f64, b: f64| (a - b).abs() < 0.01;
    // Upright boxes are written as rectangles, which every reader draws crisply.
    if corners
        .iter()
        .all(|&(x, y)| (near(x, x0) || near(x, x1)) && (near(y, y0) || near(y, y1)))
    {
        for v in [x0, y0, x1 - x0, y1 - y0] {
            num(out, v);
        }
        out.extend_from_slice(b"re f\n");
        return;
    }
    for (i, (x, y)) in corners.into_iter().enumerate() {
        num(out, x);
        num(out, y);
        out.extend_from_slice(if i == 0 { b"m " } else { b"l " });
    }
    out.extend_from_slice(b"h f\n");
}

fn quad_height(q: &Quad) -> f64 {
    ((q[4] - q[0]).powi(2) + (q[5] - q[1]).powi(2)).sqrt()
}

fn darker([r, g, b]: [u8; 3]) -> [u8; 3] {
    [r, g, b].map(|c| (u16::from(c) * 45 / 100) as u8)
}

/// The frame of a stamp whose words cannot be drawn here, for want of a font or a letter.
fn frame(out: &mut Vec<u8>, q: &Quad, color: [u8; 3]) {
    let [x0, y0, x1, y1] = quads_bounds(&[*q]);
    let line = ((x1 - x0).min(y1 - y0) * 0.06).clamp(0.5, 2.0);
    for c in color {
        num(out, f64::from(c) / 255.0);
    }
    out.extend_from_slice(b"RG\n");
    num(out, line);
    out.extend_from_slice(b"w\n");
    for v in [
        x0 + line / 2.0,
        y0 + line / 2.0,
        (x1 - x0 - line).max(0.0),
        (y1 - y0 - line).max(0.0),
    ] {
        num(out, v);
    }
    out.extend_from_slice(b"re S\n");
}

/// Drawing operators for a mark, in page user space.
fn appearance(kind: MarkKind, quads: &[Quad], color: [u8; 3]) -> Vec<u8> {
    let mut out = b"q\n/G0 gs\n".to_vec();
    fill_color(&mut out, color);
    for q in quads {
        let h = quad_height(q).max(0.1);
        let line = (h * 0.07).clamp(0.6, 3.0).min(h) / h;
        match kind {
            MarkKind::Underline => patch(&mut out, q, [0.0, 1.0 - line, 1.0, 1.0]),
            MarkKind::Stamp => frame(&mut out, q, color),
            MarkKind::Squiggly | MarkKind::Caret => proof::paint(&mut out, q, kind, color),
            MarkKind::StrikeOut | MarkKind::ReplaceText => {
                patch(
                    &mut out,
                    q,
                    [0.0, 0.56 - line / 2.0, 1.0, 0.56 + line / 2.0],
                );
            }
            MarkKind::Note | MarkKind::FileAttachment => {
                // A speech bubble on a 20 unit grid.
                let edge = darker(color);
                fill_color(&mut out, edge);
                patch(&mut out, q, [0.05, 0.05, 0.95, 0.76]);
                patch(&mut out, q, [0.2, 0.74, 0.36, 0.95]);
                fill_color(&mut out, color);
                patch(&mut out, q, [0.1, 0.1, 0.9, 0.71]);
                fill_color(&mut out, edge);
                for v in [0.24, 0.38, 0.52] {
                    let end = if v > 0.5 { 0.58 } else { 0.78 };
                    patch(&mut out, q, [0.22, v, end, v + 0.05]);
                }
            }
            _ => patch(&mut out, q, [0.0, 0.0, 1.0, 1.0]),
        }
    }
    out.extend_from_slice(b"Q");
    out
}

fn appearance_stream(
    kind: MarkKind,
    quads: &[Quad],
    color: [u8; 3],
    rect: [f64; 4],
    opacity: f64,
) -> PdfVal {
    let mut state = vec![
        (b"Type".to_vec(), PdfVal::name(b"ExtGState")),
        (b"ca".to_vec(), PdfVal::Real(opacity)),
        (b"CA".to_vec(), PdfVal::Real(opacity)),
    ];
    if kind == MarkKind::Highlight {
        // Without a /Group entry, so the blend reaches the page's text.
        state.push((b"BM".to_vec(), PdfVal::name(b"Multiply")));
    }
    PdfVal::Stream {
        dict: vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
            (
                b"BBox".to_vec(),
                PdfVal::rect(rect[0], rect[1], rect[2], rect[3]),
            ),
            (
                b"Resources".to_vec(),
                PdfVal::Dict(vec![(
                    b"ExtGState".to_vec(),
                    PdfVal::Dict(vec![(b"G0".to_vec(), PdfVal::Dict(state))]),
                )]),
            ),
        ],
        data: appearance(kind, quads, color),
    }
}

fn new_annotation(
    mark: &NewMark,
    name: String,
    page: (u32, u16),
    builder: &mut PdfBuilder,
) -> Result<PdfVal> {
    let rect = quads_bounds(&mark.quads);
    let ap = builder.try_add_object(appearance_stream(
        mark.kind,
        &mark.quads,
        mark.color,
        rect,
        1.0,
    ))?;
    let mut d = PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Annot")),
        (b"Subtype".to_vec(), PdfVal::name(mark.kind.subtype())),
        (
            b"Rect".to_vec(),
            PdfVal::rect(rect[0], rect[1], rect[2], rect[3]),
        ),
    ]);
    if mark.kind == MarkKind::FileAttachment {
        d.dict_set(b"Name", PdfVal::name(b"Paperclip"));
    } else if mark.kind == MarkKind::Note {
        d.dict_set(b"Name", PdfVal::name(b"Comment"));
        d.dict_set(b"Open", PdfVal::Bool(false));
    } else if mark.kind == MarkKind::Caret {
        d.dict_set(b"Sy", PdfVal::name(b"None"));
        d.dict_set(b"Subj", PdfVal::text_str("Insert Text"));
    } else if mark.kind == MarkKind::Stamp {
        let turn = mark.quads.first().map_or(0, typed::turn);
        d.dict_set(
            b"Name",
            PdfVal::name(typed::stamp_name(&mark.text).as_bytes()),
        );
        d.dict_set(b"Rotate", PdfVal::Int(turn.into()));
    } else {
        if mark.kind == MarkKind::ReplaceText {
            d.dict_set(b"Subj", PdfVal::text_str("Replace Text"));
        }
        d.dict_set(
            b"QuadPoints",
            PdfVal::Array(
                mark.quads
                    .iter()
                    .flatten()
                    .map(|&v| PdfVal::Real(v))
                    .collect(),
            ),
        );
    }
    d.dict_set(b"C", color_array(mark.color));
    d.dict_set(b"F", PdfVal::Int(4));
    d.dict_set(b"P", PdfVal::Ref(page.0, page.1));
    if !name.is_empty() {
        d.dict_set(b"NM", PdfVal::text_str(&name));
    }
    d.dict_set(b"Contents", PdfVal::text_str(&mark.text));
    if !mark.author.is_empty() {
        d.dict_set(b"T", PdfVal::text_str(&mark.author));
    }
    if !mark.date.is_empty() {
        d.dict_set(b"M", PdfVal::text_str(&mark.date));
        d.dict_set(b"CreationDate", PdfVal::text_str(&mark.date));
    }
    d.dict_set(
        b"AP",
        PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap))]),
    );
    Ok(d)
}

// ---------------------------------------------------------------------------
// Writing one source document's marks
// ---------------------------------------------------------------------------

/// The sides of a box a line of writing runs along, as the cosine and sine of its angle.
fn direction(quad: &Quad) -> (f64, f64) {
    let [ax, ay, bx, by, ..] = *quad;
    let long = (bx - ax).hypot(by - ay).max(f64::EPSILON);
    (((bx - ax) / long).round(), ((by - ay) / long).round())
}

/// The box `r` with its writing running like that of `old`.
fn along(old: &[Quad], r: [f64; 4]) -> Quad {
    let [x0, y0, x1, y1] = r;
    match old.first().map(direction) {
        Some((c, _)) if c < 0.0 => [x1, y0, x0, y0, x1, y1, x0, y1],
        Some((_, s)) if s > 0.0 => [x0, y0, x0, y1, x1, y0, x1, y1],
        Some((_, s)) if s < 0.0 => [x1, y1, x1, y0, x0, y1, x0, y0],
        _ => [x0, y1, x1, y1, x0, y0, x1, y0],
    }
}

/// A stamp that shows a signature. The page may be turned, so the picture is too.
fn signature_annotation(
    mark: &NewMark,
    art: &SignPicture,
    name: &str,
    page: (u32, u16),
    builder: &mut PdfBuilder,
) -> Result<PdfVal> {
    let rect = quads_bounds(&mark.quads);
    let drawing = art.draw(builder)?;
    let (cos, sin) = direction(&mark.quads[0]);
    let ap = builder.try_add_object(PdfVal::Stream {
        dict: vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
            (
                b"BBox".to_vec(),
                PdfVal::rect(0.0, 0.0, drawing.size.0, drawing.size.1),
            ),
            (
                b"Matrix".to_vec(),
                PdfVal::Array([cos, sin, -sin, cos, 0.0, 0.0].map(PdfVal::Real).to_vec()),
            ),
            (b"Resources".to_vec(), drawing.resources),
        ],
        data: drawing.content,
    })?;
    let mut d = PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Annot")),
        (b"Subtype".to_vec(), PdfVal::name(b"Stamp")),
        (
            b"Rect".to_vec(),
            PdfVal::rect(rect[0], rect[1], rect[2], rect[3]),
        ),
        (b"F".to_vec(), PdfVal::Int(4)),
        (b"P".to_vec(), PdfVal::Ref(page.0, page.1)),
        (b"NM".to_vec(), PdfVal::text_str(name)),
        (b"Name".to_vec(), PdfVal::name(b"Signature")),
        (b"Contents".to_vec(), PdfVal::text_str(&mark.text)),
        (
            b"AP".to_vec(),
            PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap))]),
        ),
    ]);
    if !mark.author.is_empty() {
        d.dict_set(b"T", PdfVal::text_str(&mark.author));
    }
    if !mark.date.is_empty() {
        d.dict_set(b"M", PdfVal::text_str(&mark.date));
        d.dict_set(b"CreationDate", PdfVal::text_str(&mark.date));
    }
    Ok(d)
}

/// Append the marks of `source` to its bytes as one revision.
pub(crate) fn apply_to_source(
    doc: &Document,
    base: &[u8],
    source: usize,
    marks: &Marks,
    design: Option<&crate::forms::design::Design>,
) -> Result<Vec<u8>> {
    let limits = doc.limits();
    let pdf = doc.raw_pdf();
    let info = inspect_pdf_base_xref(pdf, limits)?;
    let xref = pdf.xref();
    let mut builder = PdfBuilder::try_with_start_after(info.max_obj_id)?;
    let mut updates: BTreeMap<u32, PdfVal> = BTreeMap::new();
    let mut gens: HashMap<u32, u16> = info.obj_gens.clone();
    let mut writer = typed::Writer::default();
    let pages: BTreeSet<usize> = marks
        .added
        .iter()
        .filter(|a| a.source == source)
        .map(|a| a.page)
        .chain(marks.changed.keys().filter(|k| k.0 == source).map(|k| k.1))
        .collect();

    for page in pages {
        let raw = pdf
            .pages()
            .get(page)
            .ok_or(Error::PageOutOfBounds {
                page,
                count: doc.page_count(),
            })?
            .raw();
        let page_id = raw
            .obj_id()
            .ok_or_else(|| Error::InvalidPdf("page is not an indirect object".into()))?;
        let page_gen = match gens.get(&page_id.obj_number) {
            Some(g) => *g,
            None => checked_pdf_gen(page_id.gen_number)?,
        };
        gens.insert(page_id.obj_number, page_gen);
        let page_ref = (page_id.obj_number, page_gen);

        // Every entry stays in place, whatever it is. `None` marks a deleted one.
        let mut items: Vec<Option<PdfVal>> = Vec::new();
        if let Some(annots) = raw.get::<HArray<'_>>(b"Annots") {
            for item in annots.raw_iter() {
                items.push(Some(convert_maybe_ref_preserving(
                    item,
                    0,
                    limits.max_depth,
                )?));
            }
        }
        // The dictionary behind an entry, with its object number when it has one.
        let read = |val: &PdfVal| -> Result<Option<FoundDict>> {
            match val {
                PdfVal::Ref(n, g) => {
                    let id = ObjectIdentifier::new(*n, i32::from(*g));
                    match xref.get::<HDict<'_>>(id) {
                        Some(d) => Ok(Some((
                            convert_dict_preserving_refs(&d, limits.max_depth, &[])?,
                            Some((*n, *g)),
                        ))),
                        None => Ok(None),
                    }
                }
                PdfVal::Dict(_) => Ok(Some((val.clone(), None))),
                _ => Ok(None),
            }
        };

        let mut deleted: BTreeSet<usize> = BTreeSet::new();
        for (&(_, _, index), change) in marks
            .changed
            .range((source, page, 0)..=(source, page, usize::MAX))
        {
            let Some(Some(val)) = items.get(index).cloned() else {
                return Err(Error::InvalidPdf("comment is no longer in the page".into()));
            };
            let Some((mut dict, id)) = read(&val)? else {
                return Err(Error::InvalidPdf("comment cannot be read".into()));
            };
            if change.deleted {
                deleted.insert(index);
                continue;
            }
            if let Some(size) = change.typed {
                // All of its look is written anew.
                let mark = NewMark {
                    kind: typed::decoration(&dict),
                    quads: change.quad.into_iter().collect(),
                    color: change.color.unwrap_or_default(),
                    text: change.text.clone().unwrap_or_default(),
                    author: String::new(),
                    date: String::new(),
                };
                if mark.quads.is_empty() {
                    return Err(Error::InvalidPdf("typed text without a place".into()));
                }
                writer.show(&mut dict, &mark, size, &mut builder)?;
            } else if let Some(text) = &change.text {
                dict.dict_set(b"Contents", PdfVal::text_str(text));
                // The formatted twin would otherwise still show the old words.
                dict.dict_remove(b"RC");
            }
            let redrawn =
                if change.typed.is_none() && (change.quad.is_some() || change.color.is_some()) {
                    drawing::redraw(&mut dict, change, &mut builder)?
                } else {
                    false
                };
            if let Some(quad) = change.quad.filter(|_| change.typed.is_none() && !redrawn) {
                // The picture is fitted to its box, so the box is all that changes.
                let r = quads_bounds(&[quad]);
                dict.dict_set(b"Rect", PdfVal::rect(r[0], r[1], r[2], r[3]));
            }
            if let Some(color) = change.color.filter(|_| change.typed.is_none() && !redrawn) {
                let Some(old) = read_existing(doc, page)
                    .into_iter()
                    .find(|e| e.index == index)
                else {
                    return Err(Error::InvalidPdf("comment cannot be read".into()));
                };
                let opacity = dict
                    .dict_get(b"CA")
                    .and_then(PdfVal::as_f64)
                    .filter(|v| (0.0..=1.0).contains(v))
                    .unwrap_or(1.0);
                dict.dict_set(b"C", color_array(color));
                let rect = quads_bounds(&old.quads);
                let ap = builder.try_add_object(appearance_stream(
                    old.kind, &old.quads, color, rect, opacity,
                ))?;
                dict.dict_set(b"Rect", PdfVal::rect(rect[0], rect[1], rect[2], rect[3]));
                dict.dict_set(
                    b"AP",
                    PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap))]),
                );
                dict.dict_remove(b"AS");
            }
            if !change.date.is_empty() {
                dict.dict_set(b"M", PdfVal::text_str(&change.date));
            }
            match id {
                Some((n, g)) => {
                    gens.entry(n).or_insert(g);
                    updates.insert(n, dict);
                }
                None => items[index] = Some(dict),
            }
        }

        // A deleted comment takes its pop-up window and its replies with it.
        let links = read_links(doc, page);
        for index in taken_along(&links, &deleted) {
            if let Some(PdfVal::Ref(n, _)) = items.get_mut(index).and_then(Option::take) {
                updates.remove(&n);
            }
        }

        let (comments, decisions) = read_page(doc, page, &mut Room::new(limits));
        let threads = Threads::new(&comments, &decisions, &links);
        let mut written: HashMap<u64, u32> = HashMap::new();
        for added in marks
            .added
            .iter()
            .filter(|a| a.source == source && a.page == page)
        {
            let to = threads::target(added, &mut items, &written, &threads, &mut builder)?;
            if let Some(to) = to {
                let dict = threads::annotation(added, to, page_ref, &mut builder)?;
                let id = builder.try_add_object(dict)?;
                // A decision can be about a reply that is new itself.
                written.insert(added.id, id);
                items.push(Some(PdfVal::obj_ref(id)));
                continue;
            }
            let name = match &added.name {
                Some(name) => name.clone(),
                None => format!("wathaeq-{}-{}", added.mark.date, added.id),
            };
            let mut dict = if let Some(measurement) = &added.measurement {
                measurement.annotation(&added.mark, &name, page_ref, &mut builder, &mut writer)?
            } else {
                match (&added.drawing, added.typed, &added.art) {
                    (Some(drawing), _, _) => {
                        let mut d = PdfVal::Dict(Vec::new());
                        d.dict_set(b"Type", PdfVal::name(b"Annot"));
                        d.dict_set(b"F", PdfVal::Int(4));
                        d.dict_set(b"P", PdfVal::Ref(page_ref.0, page_ref.1));
                        d.dict_set(b"NM", PdfVal::text_str(&format!("{}{name}", drawing::NAME)));
                        d.dict_set(b"T", PdfVal::text_str(&added.mark.author));
                        d.dict_set(b"M", PdfVal::text_str(&added.mark.date));
                        d.dict_set(b"CreationDate", PdfVal::text_str(&added.mark.date));
                        d.dict_set(b"Contents", PdfVal::text_str(&added.mark.text));
                        drawing.show(
                            &mut d,
                            added.mark.kind,
                            added.mark.color,
                            quads_bounds(&added.mark.quads),
                            &mut builder,
                        )?;
                        d
                    }
                    (_, Some(size), _) => {
                        writer.annotation(&added.mark, size, added.id, page_ref, &mut builder)?
                    }
                    (_, _, Some(art)) => {
                        let name = format!("{SIGNATURE_NAME}{}-{}", added.mark.date, added.id);
                        signature_annotation(&added.mark, art, &name, page_ref, &mut builder)?
                    }
                    // Its words are not drawn. The name tells that it is a stamp of this app.
                    _ if added.mark.kind == MarkKind::Stamp => {
                        let name = format!("{}{name}", typed::NAME);
                        new_annotation(&added.mark, name, page_ref, &mut builder)?
                    }
                    _ => new_annotation(&added.mark, name.clone(), page_ref, &mut builder)?,
                }
            };
            if let (Some(name), Some(_)) = (&added.name, added.typed) {
                let name = format!("{}{name}", typed::NAME);
                dict.dict_set(b"NM", PdfVal::text_str(&name));
            }
            if let Some(file) = &added.file {
                dict.dict_set(b"FS", file.write(&mut builder)?);
            }
            let id = builder.try_add_object(dict)?;
            written.insert(added.id, id);
            items.push(Some(PdfVal::obj_ref(id)));
            if added.mark.kind == MarkKind::ReplaceText {
                let caret =
                    proof::companion(&added.mark, id, (doc, page), &name, page_ref, &mut builder)?;
                items.push(Some(PdfVal::obj_ref(builder.try_add_object(caret)?)));
            }
        }

        let mut dict = convert_dict_preserving_refs(raw, limits.max_depth, &[b"Annots"])?;
        let items: Vec<PdfVal> = items.into_iter().flatten().collect();
        if !items.is_empty() {
            dict.dict_set(b"Annots", PdfVal::Array(items));
        }
        updates.insert(page_ref.0, dict);
    }
    writer.finish(&mut builder)?;
    crate::forms::write_entries(
        doc,
        source,
        &marks.entries,
        &mut builder,
        &mut updates,
        &mut gens,
    )?;
    if let Some(d) = design {
        d.write(doc, &mut builder, &mut updates, &mut gens)?;
    }
    if source == 0 && !marks.files.is_empty() {
        attachments::write_tree(doc, marks, &mut builder, &mut updates)?;
    }
    for (&id, val) in builder.objects() {
        updates.insert(id, val.clone());
    }

    if updates.is_empty() {
        return Ok(base.to_vec());
    }
    let root = xref.root_id();
    let root_gen = match gens.get(&root.obj_number) {
        Some(g) => *g,
        None => checked_pdf_gen(root.gen_number)?,
    };
    let info_ref = info
        .info_ref
        .map(|r| Ok::<_, Error>((r.obj_number, checked_pdf_gen(r.gen_number)?)))
        .transpose()?;
    IncrementalWriter {
        base_bytes: base,
        obj_gens: &gens,
        root_ref: (root.obj_number, root_gen),
        info_ref,
        prev_max_id: info.max_obj_id,
        prev_xref_offset: info.startxref_offset,
        base_uses_xref_stream: info.uses_xref_stream,
        ids: info.ids.as_ref(),
    }
    .write_exact(&updates)
}

/// One more revision can be appended and still be opened by this app.
pub(crate) fn appendable(doc: &Document) -> bool {
    let limits = doc.limits();
    inspect_pdf_base_xref(doc.raw_pdf(), limits)
        .is_ok_and(|info| info.revisions.len() + 1 < limits.max_xref_prev_depth)
        && doc
            .raw_pdf()
            .pages()
            .iter()
            .all(|p| p.raw().obj_id().is_some())
}

// ---------------------------------------------------------------------------
// Session operations
// ---------------------------------------------------------------------------

impl EditSession {
    /// The source page that holds the annotations of the page at `index`.
    pub(crate) fn mark_target(&self, index: usize) -> Result<Option<(usize, usize)>> {
        let slot = self
            .current
            .pages
            .get(index)
            .ok_or(Error::PageOutOfBounds {
                page: index,
                count: self.current.pages.len(),
            })?;
        Ok(match slot.origin {
            PageOrigin::SourcePage {
                source_idx,
                page_idx,
            } => Some((source_idx, page_idx)),
            PageOrigin::Replaced { annot_source, .. } => annot_source,
            PageOrigin::Blank { .. } | PageOrigin::Image { .. } => None,
        })
    }

    /// Every comment in the edited document in page order, and whether the list was cut short: there
    /// are more comments, or they say more, than is read.
    pub fn marks(&self) -> (Vec<Mark>, bool) {
        let mut out = Vec::new();
        let mut documents = HashMap::new();
        let mut room = Room::new(self.limits);
        for page in 0..self.current.pages.len() {
            if out.len() >= MAX_LISTED_MARKS {
                out.truncate(MAX_LISTED_MARKS);
                return (out, true);
            }
            self.page_marks_into(page, &mut out, &mut documents, &mut room);
        }
        (out, room.cut)
    }

    /// Whether the comments say more than [`Self::marks`] reads of them.
    fn contents_capped(&self) -> bool {
        let mut documents = HashMap::new();
        let mut room = Room::new(self.limits);
        (0..self.current.pages.len()).any(|page| {
            if let Some((doc, _, page)) = self.marked_page(page, &mut documents) {
                measure_page(doc, page, &mut room);
            }
            room.cut
        })
    }

    /// The document and the page that hold the annotations of the page at `page`, with the number
    /// of that document.
    fn marked_page<'d>(
        &self,
        page: usize,
        documents: &'d mut HashMap<usize, Arc<Document>>,
    ) -> Option<(&'d Document, usize, usize)> {
        let (source, page) = self.mark_target(page).ok()??;
        let doc: &Document = match documents.entry(source) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(self.form_source(source).ok()?)
            }
        };
        Some((doc, source, page))
    }

    fn page_marks_into(
        &self,
        page: usize,
        out: &mut Vec<Mark>,
        documents: &mut HashMap<usize, Arc<Document>>,
        room: &mut Room,
    ) {
        let Some((doc, source, source_page)) = self.marked_page(page, documents) else {
            return;
        };
        let marks = &self.current.marks;
        let (comments, decisions) = read_page(doc, source_page, room);
        let links = read_links(doc, source_page);
        let threads = Threads::new(&comments, &decisions, &links);
        let mut list = Vec::new();
        for e in &comments {
            let change = marks.changed.get(&(source, source_page, e.index));
            if change.is_some_and(|c| c.deleted) {
                continue;
            }
            let locked = e.flags & (64 | 128) != 0;
            list.push(Mark {
                id: MarkId {
                    source,
                    page: source_page,
                    mark: MarkRef::Existing(e.index),
                },
                page,
                kind: e.kind,
                quads: change
                    .and_then(|c| c.quad)
                    .map_or_else(|| e.quads.clone(), |q| vec![q]),
                color: change.and_then(|c| c.color).or(e.color),
                text: change
                    .and_then(|c| c.text.clone())
                    .unwrap_or_else(|| e.text.clone()),
                author: e.author.clone(),
                date: change.map_or_else(|| e.date.clone(), |c| c.date.clone()),
                can_recolor: !locked
                    && e.kind != MarkKind::ReplaceText
                    && (e.kind.drawn_here() || e.kind.drawing() || e.typed.is_some()),
                // The words of a text box are drawn on the page by the app that made it.
                can_edit_text: !locked
                    && !e.kind.dimension()
                    && e.flags & 512 == 0
                    && (!matches!(
                        e.kind,
                        MarkKind::TextBox | MarkKind::Stamp | MarkKind::Callout
                    ) || e.typed.is_some()),
                can_delete: !locked,
                can_move: !locked
                    && (matches!(e.kind, MarkKind::Signature | MarkKind::FileAttachment)
                        || e.kind.drawing()
                        || e.typed.is_some()),
                size: change.and_then(|c| c.typed).or(e.typed),
                answers: None,
                state: ReviewState::None,
                state_by: String::new(),
            });
        }
        list.extend(
            marks
                .added
                .iter()
                .filter(|a| a.source == source && a.page == source_page && a.state.is_none())
                .map(|a| Mark {
                    id: MarkId {
                        source,
                        page: source_page,
                        mark: MarkRef::New(a.id),
                    },
                    page,
                    kind: a.mark.kind,
                    quads: a.mark.quads.clone(),
                    color: Some(a.mark.color),
                    text: a.mark.text.clone(),
                    author: a.mark.author.clone(),
                    date: a.mark.date.clone(),
                    can_recolor: a.mark.kind.drawn_here()
                        || a.mark.kind.drawing()
                        || a.typed.is_some(),
                    can_edit_text: !a.mark.kind.dimension()
                        && (a.mark.kind != MarkKind::Stamp || a.typed.is_some()),
                    can_delete: true,
                    can_move: a.file.is_some()
                        || a.mark.kind.drawing()
                        || a.art.is_some()
                        || a.typed.is_some(),
                    size: a.typed,
                    answers: None,
                    state: ReviewState::None,
                    state_by: String::new(),
                }),
        );
        out.extend(threads.arrange(marks, (source, source_page), list));
    }

    /// The strictest notice among the documents that make up the current pages.
    pub fn comment_notice(&self) -> EditNotice {
        let mut found = EditNotice::Free;
        for idx in self.active_source_indices() {
            let n = self.sources[idx].comment_notice();
            // Signatures of inserted documents never carry over, so only the base counts.
            if n.is_refusal() || idx == 0 {
                found = n;
            }
            if n.is_refusal() {
                break;
            }
        }
        found
    }

    /// Whether a damaged file was rebuilt so that comments could be added.
    pub fn was_repaired(&self) -> bool {
        self.repaired
    }

    pub(crate) fn ensure_markable(&mut self, source: usize) -> Result<()> {
        let doc = Arc::clone(&self.sources[source]);
        ensure_not_truncated(&doc, "add comments")?;
        if doc.security_report().encryption.encrypted {
            return Err(Error::EncryptionUnsupported(
                "comments cannot be added to a protected PDF".into(),
            ));
        }
        if appendable(&doc) {
            return Ok(());
        }
        if doc
            .security_report()
            .signatures
            .iter()
            .any(|s| s.contents_len > 0)
        {
            return Err(Error::InvalidPdf(
                "this signed PDF cannot be extended without rewriting it".into(),
            ));
        }
        // Nothing can be appended to this file. Work on a rebuilt copy of it instead.
        // Entries of /Annots keep their order; check that none went missing.
        let bytes = EditSession::from_document(Arc::clone(&doc), Vec::new()).build_compact()?;
        let rebuilt = Arc::new(Document::open(bytes.clone(), self.limits)?);
        let count = |d: &Document, p: usize| {
            d.raw_pdf().pages()[p]
                .raw()
                .get::<HArray<'_>>(b"Annots")
                .map_or(0, |a| a.raw_iter().count())
        };
        if rebuilt.page_count() != doc.page_count()
            || (0..doc.page_count()).any(|p| count(&rebuilt, p) != count(&doc, p))
        {
            return Err(Error::InvalidPdf(
                "this PDF is damaged and cannot be changed safely".into(),
            ));
        }
        if source == 0 {
            self.base_bytes = Arc::new(bytes);
        }
        self.sources[source] = rebuilt;
        self.repaired = true;
        Ok(())
    }

    /// Give a blank, image or replaced page a source document of its own.
    fn isolate_page(&self, index: usize) -> Result<Arc<Document>> {
        let mut alone = self.with_marks(Arc::default());
        let slot = alone.current.pages[index].clone();
        alone.current.pages = vec![slot];
        alone.current.page_labels = crate::pages::PageLabelsPatch::Remove;
        alone.current.overlays.clear();
        alone.current.overlay_slot_targets.clear();
        alone.current.added_bookmarks.clear();
        alone.current.bookmarks = None;
        alone.current.structural_edit = true;
        Ok(Arc::new(Document::open(
            alone.build_compact()?,
            self.limits,
        )?))
    }

    /// Add one mark to the page at `index` as an undoable edit.
    pub fn add_mark(&mut self, index: usize, mark: NewMark) -> Result<MarkId> {
        if !mark.kind.drawn_here() {
            return Err(Error::InvalidPdf("nothing to mark".into()));
        }
        tracing::debug!(page = index, kind = ?mark.kind, parts = mark.quads.len(), "adding markup");
        self.add_any(index, mark, None, None, None, None)
    }

    /// Add marks to several pages as one undoable edit. When one of them is refused, none is added.
    pub fn add_marks(&mut self, marks: Vec<(usize, NewMark)>) -> Result<Vec<MarkId>> {
        if marks.is_empty() {
            return Ok(Vec::new());
        }
        // Stage even source repairs and isolated pages away from both history stacks.
        let mut staged = self.with_marks(Arc::clone(&self.current.marks));
        let mut ids = Vec::with_capacity(marks.len());
        for (index, mark) in marks {
            ids.push(staged.add_mark(index, mark)?);
            staged.discard_history();
        }
        self.adopt(staged);
        Ok(ids)
    }

    /// Take over what was staged in a copy of this session, as one undo step.
    fn adopt(&mut self, staged: EditSession) {
        self.push_undo_checkpoint();
        self.sources = staged.sources;
        self.base_bytes = staged.base_bytes;
        self.current = staged.current;
        self.next_mark_id = staged.next_mark_id;
        self.repaired = staged.repaired;
    }

    /// Put a picture of a signature on the page at `index` as an undoable edit. `quad` is
    /// its box as the page is shown, so that it stands upright.
    pub fn add_signature(
        &mut self,
        index: usize,
        quad: Quad,
        art: Arc<SignPicture>,
        author: &str,
        date: &str,
    ) -> Result<MarkId> {
        let mark = NewMark {
            kind: MarkKind::Signature,
            quads: vec![quad],
            color: [0; 3],
            text: String::new(),
            author: author.into(),
            date: date.into(),
        };
        self.add_any(index, mark, Some(art), None, None, None)
    }

    /// Move or resize a signature or typed text. It keeps its direction, also when the page was turned
    /// since. Returns whether it changed.
    pub fn move_mark(&mut self, id: MarkId, quad: Quad, date: &str) -> Result<bool> {
        let Some(old) = self.find_mark(id) else {
            return Err(Error::InvalidPdf("that comment no longer exists".into()));
        };
        if !old.can_move || quad.iter().any(|v| !v.is_finite()) {
            return Err(Error::InvalidPdf("that comment cannot be moved".into()));
        }
        let (a, b) = (quads_bounds(&old.quads), quads_bounds(&[quad]));
        if a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.01) {
            return Ok(false);
        }
        if let (Some(size), Some(color)) = (old.size, old.color) {
            return self.change_text(id, quad, &old.text, size, color, date);
        }
        self.ensure_markable(id.source)?;
        self.push_undo_checkpoint();
        let marks = Arc::make_mut(&mut self.current.marks);
        match id.mark {
            MarkRef::New(n) => {
                if let Some(a) = marks.added.iter_mut().find(|a| a.id == n) {
                    a.mark.quads = vec![along(&a.mark.quads, b)];
                    a.mark.date = date.to_string();
                }
            }
            MarkRef::Existing(n) => {
                let c = marks.changed.entry((id.source, id.page, n)).or_default();
                c.quad = Some(quad);
                c.date = date.to_string();
            }
        }
        Ok(true)
    }

    fn add_any(
        &mut self,
        index: usize,
        mark: NewMark,
        art: Option<Arc<SignPicture>>,
        typed: Option<f32>,
        drawing: Option<StoredDrawing>,
        measurement: Option<Measurement>,
    ) -> Result<MarkId> {
        let added = Added {
            id: 0,
            source: 0,
            page: 0,
            mark,
            art,
            typed,
            drawing,
            measurement,
            answers: None,
            state: None,
            file: None,
            name: None,
        };
        self.put(index, added, true)
    }

    /// Give `added` its number and its place in the page at `index`. Without a step to undo, it
    /// is for a staged copy of the session.
    fn put(&mut self, index: usize, mut added: Added, undoable: bool) -> Result<MarkId> {
        let mark = &mut added.mark;
        if mark.quads.is_empty() || mark.quads.iter().flatten().any(|v| !v.is_finite()) {
            return Err(Error::InvalidPdf("nothing to mark".into()));
        }
        mark.text = clean_text(&mark.text);
        self.ensure_base_editable("add comments")?;
        if self.sources[0].security_report().encryption.encrypted {
            self.ensure_markable(0)?;
        }
        let (source, page) = match self.mark_target(index)? {
            Some(target) => {
                self.ensure_markable(target.0)?;
                if undoable {
                    self.push_undo_checkpoint();
                }
                target
            }
            None => {
                let doc = self.isolate_page(index)?;
                if undoable {
                    self.push_undo_checkpoint();
                }
                self.sources.push(doc);
                let source = self.sources.len() - 1;
                let slot = &mut self.current.pages[index];
                slot.origin = PageOrigin::SourcePage {
                    source_idx: source,
                    page_idx: 0,
                };
                slot.rotation_delta = 0;
                slot.crop_override = None;
                (source, 0)
            }
        };
        let id = self.next_mark_id;
        self.next_mark_id += 1;
        (added.id, added.source, added.page) = (id, source, page);
        Arc::make_mut(&mut self.current.marks).added.push(added);
        Ok(MarkId {
            source,
            page,
            mark: MarkRef::New(id),
        })
    }

    fn find_mark(&self, id: MarkId) -> Option<Mark> {
        let index = (0..self.current.pages.len())
            .find(|&i| self.mark_target(i).ok().flatten() == Some((id.source, id.page)))?;
        let mut found = Vec::new();
        let mut room = Room::new(self.limits);
        self.page_marks_into(index, &mut found, &mut HashMap::new(), &mut room);
        found.into_iter().find(|m| m.id == id)
    }

    /// Change a mark's colour, text or both. Returns whether anything changed.
    pub fn edit_mark(
        &mut self,
        id: MarkId,
        color: Option<[u8; 3]>,
        text: Option<&str>,
        date: &str,
    ) -> Result<bool> {
        let Some(old) = self.find_mark(id) else {
            return Err(Error::InvalidPdf("that comment no longer exists".into()));
        };
        let color = color.filter(|c| old.color != Some(*c));
        // Typed text is refused when it is too long, never cut.
        let clean = if old.size.is_some() {
            typed_text
        } else {
            clean_text
        };
        let text = text.map(clean).filter(|t| *t != old.text);
        if color.is_none() && text.is_none() {
            return Ok(false);
        }
        if color.is_some() && !old.can_recolor || text.is_some() && !old.can_edit_text {
            return Err(Error::InvalidPdf("that comment is locked".into()));
        }
        if let (Some(size), Some(quad)) = (old.size, old.quads.first()) {
            let color = color.or(old.color).unwrap_or_default();
            let text = text.unwrap_or(old.text);
            return self.change_text(id, *quad, &text, size, color, date);
        }
        self.ensure_markable(id.source)?;
        self.push_undo_checkpoint();
        let marks = Arc::make_mut(&mut self.current.marks);
        match id.mark {
            MarkRef::New(n) => {
                if let Some(a) = marks.added.iter_mut().find(|a| a.id == n) {
                    if let Some(c) = color {
                        a.mark.color = c;
                    }
                    if let Some(t) = text {
                        a.mark.text = t;
                    }
                    a.mark.date = date.to_string();
                }
            }
            MarkRef::Existing(n) => {
                let c = marks.changed.entry((id.source, id.page, n)).or_default();
                c.color = color.or(c.color);
                c.text = text.or(c.text.take());
                c.date = date.to_string();
            }
        }
        Ok(true)
    }

    /// The replies to a comment, and the replies to those. They go when it is deleted.
    pub fn replies(&self, id: MarkId) -> Vec<MarkId> {
        let new = |to: MarkRef| {
            let added = &self.current.marks.added;
            let own = added.iter().filter(move |a| {
                (a.source, a.page) == (id.source, id.page)
                    && a.answers == Some(to)
                    && a.state.is_none()
            });
            own.map(|a| MarkRef::New(a.id))
        };
        let (MarkRef::Existing(index), Ok(document)) = (id.mark, self.form_source(id.source))
        else {
            return new(id.mark).map(|mark| MarkId { mark, ..id }).collect();
        };
        let doc = document.as_ref();
        let mut found = taken_along(&read_links(doc, id.page), &BTreeSet::from([index]));
        found.remove(&index);
        let listed = read_existing(doc, id.page);
        found.retain(|index| listed.iter().any(|e| e.index == *index));
        let marks = &self.current.marks;
        found
            .into_iter()
            .filter(|index| {
                let key = (id.source, id.page, *index);
                !marks.changed.get(&key).is_some_and(|c| c.deleted)
            })
            .map(MarkRef::Existing)
            .flat_map(|mark| new(mark).chain([mark]))
            .chain(new(id.mark))
            .map(|mark| MarkId { mark, ..id })
            .collect()
    }

    /// Delete a mark, with its pop-up window and replies.
    pub fn delete_mark(&mut self, id: MarkId) -> Result<()> {
        let Some(old) = self.find_mark(id) else {
            return Err(Error::InvalidPdf("that comment no longer exists".into()));
        };
        if !old.can_delete {
            return Err(Error::InvalidPdf("that comment is locked".into()));
        }
        self.delete_unlocked_mark(id)
    }

    // Some file comments are listed in the attachments pane but have no visible rectangle.
    fn delete_unlocked_mark(&mut self, id: MarkId) -> Result<()> {
        self.ensure_markable(id.source)?;
        let replies = self.replies(id);
        self.push_undo_checkpoint();
        let marks = Arc::make_mut(&mut self.current.marks);
        for id in replies.into_iter().chain([id]) {
            // What was decided about it goes too.
            marks.added.retain(|a| {
                (a.source, a.page) != (id.source, id.page) || a.answers != Some(id.mark)
            });
            match id.mark {
                MarkRef::New(n) => marks.added.retain(|a| a.id != n),
                MarkRef::Existing(n) => {
                    marks.changed.insert(
                        (id.source, id.page, n),
                        Change {
                            deleted: true,
                            ..Change::default()
                        },
                    );
                }
            }
        }
        Ok(())
    }

    /// Pages, labels and overlays are exactly those of the base file.
    pub fn pages_untouched(&self) -> bool {
        let c = &self.current;
        c.links.is_empty() && !c.structural_edit
            && c.overlays.is_empty()
            && c.added_bookmarks.is_empty()
            && c.bookmarks.is_none()
            && matches!(
                c.page_labels,
                crate::pages::PageLabelsPatch::Unchanged(_)
            )
            && c.pages.len() == self.sources[0].page_count()
            && c.pages.iter().enumerate().all(|(i, s)| {
                s.rotation_delta == 0
                    && s.crop_override.is_none()
                    && matches!(s.origin, PageOrigin::SourcePage { source_idx: 0, page_idx } if page_idx == i)
            })
    }

    /// This session with its marks written into the source documents.
    pub(crate) fn materialize_marks(&self) -> Result<EditSession> {
        let mut view = self.with_marks(Arc::default());
        for source in self.current.marks.sources() {
            if !self.active_source_indices().contains(&source) {
                continue;
            }
            let doc = self.form_source(source)?;
            let data = doc.raw_pdf().data();
            let base = if source == 0 && !self.current.marks.entries.designs.contains_key(&source) {
                self.base_bytes.as_slice()
            } else {
                data.as_ref()
            };
            let bytes = apply_to_source(&doc, base, source, &self.current.marks, None)?;
            let patched = Document::open(bytes.clone(), self.limits)?;
            if patched.page_count() != doc.page_count() {
                return Err(Error::InvalidPdf(
                    "this PDF is damaged and cannot be changed safely".into(),
                ));
            }
            view.sources[source] = Arc::new(patched);
            if source == 0 {
                view.base_bytes = Arc::new(bytes);
            }
        }
        Ok(view)
    }

    /// The edited document as it would be saved, for display. Unedited and marks-only
    /// documents skip the full rewrite.
    pub fn live_document(&self) -> Result<Arc<Document>> {
        if self.pages_untouched() {
            if self.current.marks.is_empty() {
                return Ok(Arc::clone(&self.sources[0]));
            }
            return Ok(Arc::clone(&self.materialize_marks()?.sources[0]));
        }
        let bytes = self.save_open(crate::writer::SaveOptions {
            mode: crate::writer::SaveMode::Compact,
            allow_decrypt: true,
        })?;
        Ok(Arc::new(Document::open(bytes, self.limits)?))
    }

    /// The saved file when marks are the only change: the original plus one revision.
    pub(crate) fn marks_only_bytes(&self, view: &EditSession) -> Option<Vec<u8>> {
        self.pages_untouched().then(|| view.base_bytes.to_vec())
    }
}

/// Text as other readers expect it: no control characters, bounded length.
fn clean_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .take(MAX_MARK_TEXT)
        .collect()
}
