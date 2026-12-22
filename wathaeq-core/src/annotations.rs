// SPDX-License-Identifier: MPL-2.0
//! Spec-compliant PDF annotations & markup for Wathaeq:
//! - Text markup (`/Highlight`, `/Underline`, `/StrikeOut`) with exact `/QuadPoints` and crisp
//!   `/AP /N` appearance streams (Multiply translucent fills for highlights; vector strokes for
//!   underlines and strikethroughs) supporting LTR, RTL Arabic, and mixed-direction lines.
//! - Sticky notes (`/Text`) with vector note-pin `/AP /N` appearances, UTF-16BE Arabic contents,
//!   author (`/T`), timestamps (`/M`), and threaded replies (`/IRT`).
//! - Bounded read/inspect of existing document annotations and Markdown comment-summary export.
//!
//! All saved colors are explicit document RGB values (`0.0..=1.0`) and never depend on viewer
//! light/dark display modes.

use crate::document::{Document, Rect};
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::security::decode_pdf_string_bounded;
use crate::writer::{PdfBuilder, PdfVal};
use hayro_syntax::object::{Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier, Rect as HRect, String as HString};
use hayro_syntax::page::{Page, Rotation};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

/// Maximum annotations created or imported per document to keep hostile/large PDFs bounded.
pub const MAX_ANNOTATIONS_PER_DOC: usize = 8192;

/// Maximum quads per single text-markup annotation.
pub const MAX_QUADS_PER_ANNOTATION: usize = 512;

/// Kind of user-created or inspected PDF markup / note annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotationKind {
    /// Translucent text highlight (`/Subtype /Highlight`).
    Highlight,
    /// Line under text (`/Subtype /Underline`).
    Underline,
    /// Line through text (`/Subtype /StrikeOut`).
    StrikeOut,
    /// Sticky note / comment pin (`/Subtype /Text`).
    StickyNote,
}

impl AnnotationKind {
    /// PDF `/Subtype` name bytes.
    pub const fn pdf_subtype(self) -> &'static [u8] {
        match self {
            Self::Highlight => b"Highlight",
            Self::Underline => b"Underline",
            Self::StrikeOut => b"StrikeOut",
            Self::StickyNote => b"Text",
        }
    }

    /// Parse a PDF `/Subtype` name into a supported `AnnotationKind`.
    pub fn from_pdf_subtype(name: &str) -> Option<Self> {
        match name {
            "Highlight" => Some(Self::Highlight),
            "Underline" => Some(Self::Underline),
            "StrikeOut" => Some(Self::StrikeOut),
            "Text" => Some(Self::StickyNote),
            _ => None,
        }
    }

    /// Default document RGB color (`0.0..=1.0`) for each annotation kind.
    pub const fn default_color(self) -> [f32; 3] {
        match self {
            Self::Highlight => [1.0, 0.90, 0.30],
            Self::Underline => [0.09, 0.46, 0.71],
            Self::StrikeOut => [0.82, 0.22, 0.20],
            Self::StickyNote => [0.98, 0.78, 0.20],
        }
    }
}

/// A PDF annotation (markup or sticky note/reply) in rendered top-left page coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotationRecord {
    /// Stable unique identifier (`/NM`).
    pub id: String,
    /// Zero-based page index.
    pub page: usize,
    /// Annotation kind (`Highlight`, `Underline`, `StrikeOut`, `StickyNote`).
    pub kind: AnnotationKind,
    /// Bounding rectangle in rendered top-left page points.
    pub rect: Rect,
    /// Per-segment markup rectangles in rendered top-left page points (for text markup).
    pub quads: Vec<Rect>,
    /// Document RGB color (`0.0..=1.0`), independent of viewer theme.
    pub color: [f32; 3],
    /// Opacity (`0.05..=1.0`, default `0.38` for highlight, `1.0` for others).
    pub opacity: f32,
    /// Note body or comment text (logical UTF-8, supports Arabic/English).
    pub contents: String,
    /// Quoted selected text snippet (for markup context in the comments list).
    pub quote: String,
    /// Author name (`/T`).
    pub author: String,
    /// PDF modification timestamp (`/M`, e.g. `"D:20261222100000Z"`).
    pub modified: String,
    /// Parent annotation `/NM` ID when this entry is a threaded reply (`/IRT`).
    pub in_reply_to: Option<String>,
    /// True if this annotation already exists in the base PDF (vs added in `EditSession`).
    pub from_base: bool,
}

impl AnnotationRecord {
    /// Create a text-markup annotation (Highlight, Underline, or StrikeOut) from selection rects.
    #[allow(clippy::too_many_arguments)]
    pub fn new_markup(
        id: impl Into<String>,
        page: usize,
        kind: AnnotationKind,
        quads: Vec<Rect>,
        color: [f32; 3],
        quote: impl Into<String>,
        contents: impl Into<String>,
        author: impl Into<String>,
    ) -> Result<Self> {
        if kind == AnnotationKind::StickyNote {
            return Err(Error::InvalidPdf(
                "use AnnotationRecord::new_note for sticky notes".to_string(),
            ));
        }
        if quads.is_empty() {
            return Err(Error::InvalidPdf(
                "text markup annotation requires at least one selection rectangle".to_string(),
            ));
        }
        if quads.len() > MAX_QUADS_PER_ANNOTATION {
            return Err(Error::BudgetExceeded(format!(
                "text markup exceeds maximum quad count ({MAX_QUADS_PER_ANNOTATION})"
            )));
        }
        let rect = union_rects(&quads).ok_or_else(|| {
            Error::InvalidPdf("text markup contains invalid rectangle coordinates".to_string())
        })?;
        Ok(Self {
            id: id.into(),
            page,
            kind,
            rect,
            quads,
            color: clamp_rgb(color),
            opacity: if kind == AnnotationKind::Highlight {
                0.38
            } else {
                1.0
            },
            contents: contents.into(),
            quote: quote.into(),
            author: author.into(),
            modified: current_pdf_timestamp(),
            in_reply_to: None,
            from_base: false,
        })
    }

    /// Create a sticky note (`/Subtype /Text`) at rendered top-left coordinates `(x, y)`.
    pub fn new_note(
        id: impl Into<String>,
        page: usize,
        x: f32,
        y: f32,
        color: [f32; 3],
        contents: impl Into<String>,
        author: impl Into<String>,
    ) -> Result<Self> {
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return Err(Error::InvalidPdf(
                "sticky note coordinates must be finite and non-negative".to_string(),
            ));
        }
        let rect = Rect {
            x,
            y,
            w: 22.0,
            h: 22.0,
        };
        Ok(Self {
            id: id.into(),
            page,
            kind: AnnotationKind::StickyNote,
            rect,
            quads: Vec::new(),
            color: clamp_rgb(color),
            opacity: 1.0,
            contents: contents.into(),
            quote: String::new(),
            author: author.into(),
            modified: current_pdf_timestamp(),
            in_reply_to: None,
            from_base: false,
        })
    }

    /// Create a threaded reply linked via `/IRT` to `parent`.
    pub fn new_reply(
        id: impl Into<String>,
        parent: &AnnotationRecord,
        contents: impl Into<String>,
        author: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            page: parent.page,
            kind: AnnotationKind::StickyNote,
            rect: parent.rect,
            quads: Vec::new(),
            color: parent.color,
            opacity: 1.0,
            contents: contents.into(),
            quote: String::new(),
            author: author.into(),
            modified: current_pdf_timestamp(),
            in_reply_to: Some(parent.id.clone()),
            from_base: false,
        }
    }
}

fn clamp_rgb(c: [f32; 3]) -> [f32; 3] {
    [
        if c[0].is_finite() { c[0].clamp(0.0, 1.0) } else { 1.0 },
        if c[1].is_finite() { c[1].clamp(0.0, 1.0) } else { 0.9 },
        if c[2].is_finite() { c[2].clamp(0.0, 1.0) } else { 0.3 },
    ]
}

fn union_rects(rects: &[Rect]) -> Option<Rect> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for r in rects {
        if !r.x.is_finite()
            || !r.y.is_finite()
            || !r.w.is_finite()
            || !r.h.is_finite()
            || r.w <= 0.0
            || r.h <= 0.0
        {
            return None;
        }
        min_x = min_x.min(r.x);
        min_y = min_y.min(r.y);
        max_x = max_x.max(r.x + r.w);
        max_y = max_y.max(r.y + r.h);
    }
    if !min_x.is_finite() || max_x <= min_x || max_y <= min_y {
        return None;
    }
    Some(Rect {
        x: min_x,
        y: min_y,
        w: max_x - min_x,
        h: max_y - min_y,
    })
}

fn current_pdf_timestamp() -> String {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let days = secs.div_euclid(86_400) + 719_468;
        let rem = secs.rem_euclid(86_400);
        let hour = rem / 3600;
        let min = (rem % 3600) / 60;
        let sec = rem % 60;
        let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
        let doe = (days - era * 146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let y = yoe as i64 + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = if m <= 2 { y + 1 } else { y };
        format!("D:{year:04}{m:02}{d:02}{hour:02}{min:02}{sec:02}Z")
    }
    #[cfg(target_arch = "wasm32")]
    {
        "D:20260101000000Z".to_string()
    }
}

/// Page geometry needed to convert between rendered top-left coordinates and PDF user space.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PageGeometry {
    pub crop_x0: f64,
    pub crop_y0: f64,
    pub crop_x1: f64,
    pub crop_y1: f64,
    pub rotation: Rotation,
}

impl PageGeometry {
    pub(crate) fn from_page(page: &Page<'_>) -> Self {
        let crop = page.intersected_crop_box();
        Self {
            crop_x0: crop.x0,
            crop_y0: crop.y0,
            crop_x1: crop.x1,
            crop_y1: crop.y1,
            rotation: page.rotation(),
        }
    }

    pub(crate) fn from_size(width: f32, height: f32, rot_deg: u16) -> Self {
        let rotation = match rot_deg % 360 {
            90 => Rotation::Horizontal,
            180 => Rotation::Flipped,
            270 => Rotation::FlippedHorizontal,
            _ => Rotation::None,
        };
        Self {
            crop_x0: 0.0,
            crop_y0: 0.0,
            crop_x1: f64::from(width.max(1.0)),
            crop_y1: f64::from(height.max(1.0)),
            rotation,
        }
    }

    pub(crate) fn top_left_to_pdf(self, r: Rect) -> [f64; 4] {
        let (l, b, right, top) = (self.crop_x0, self.crop_y0, self.crop_x1, self.crop_y1);
        let (x, y, w, h) = (
            f64::from(r.x),
            f64::from(r.y),
            f64::from(r.w).max(1.0),
            f64::from(r.h).max(1.0),
        );
        let [x0, y0, x1, y1] = match self.rotation {
            Rotation::None => [l + x, top - y - h, l + x + w, top - y],
            Rotation::Horizontal => [l + y, b + x, l + y + h, b + x + w],
            Rotation::Flipped => [right - x - w, b + y, right - x, b + y + h],
            Rotation::FlippedHorizontal => [right - y - h, top - x - w, right - y, top - x],
        };
        [
            x0.min(x1).clamp(l, right),
            y0.min(y1).clamp(b, top),
            x0.max(x1).clamp(l, right),
            y0.max(y1).clamp(b, top),
        ]
    }
}

/// Convert a bottom-left PDF user-space rectangle `[x0, y0, x1, y1]` into rendered top-left page points.
pub(crate) fn pdf_rect_to_top_left(page: &Page<'_>, pdf_rect: [f64; 4]) -> Rect {
    let crop = page.intersected_crop_box();
    let (l, b, right, top) = (crop.x0, crop.y0, crop.x1, crop.y1);
    let x0 = pdf_rect[0].min(pdf_rect[2]);
    let y0 = pdf_rect[1].min(pdf_rect[3]);
    let x1 = pdf_rect[0].max(pdf_rect[2]);
    let y1 = pdf_rect[1].max(pdf_rect[3]);
    match page.rotation() {
        Rotation::None => Rect {
            x: (x0 - l).max(0.0) as f32,
            y: (top - y1).max(0.0) as f32,
            w: (x1 - x0).max(1.0) as f32,
            h: (y1 - y0).max(1.0) as f32,
        },
        Rotation::Horizontal => Rect {
            x: (y0 - b).max(0.0) as f32,
            y: (x0 - l).max(0.0) as f32,
            w: (y1 - y0).max(1.0) as f32,
            h: (x1 - x0).max(1.0) as f32,
        },
        Rotation::Flipped => Rect {
            x: (right - x1).max(0.0) as f32,
            y: (y0 - b).max(0.0) as f32,
            w: (x1 - x0).max(1.0) as f32,
            h: (y1 - y0).max(1.0) as f32,
        },
        Rotation::FlippedHorizontal => Rect {
            x: (top - y1).max(0.0) as f32,
            y: (right - x1).max(0.0) as f32,
            w: (y1 - y0).max(1.0) as f32,
            h: (x1 - x0).max(1.0) as f32,
        },
    }
}

/// Inspect existing markup & sticky-note annotations across all exposed pages of `doc`
/// under `doc.limits()` (bounded, cycle-safe, read-only).
#[tracing::instrument(level = "debug", skip(doc))]
pub fn read_annotations(doc: &Document) -> Vec<AnnotationRecord> {
    let limits = doc.limits();
    let pdf = doc.raw_pdf();
    let xref = pdf.xref();
    let mut out = Vec::new();
    let mut obj_id_to_nm: HashMap<ObjectIdentifier, String> = HashMap::new();
    let mut pending_irt: Vec<(usize, ObjectIdentifier)> = Vec::new();
    let mut seen_annots: HashSet<ObjectIdentifier> = HashSet::new();

    for (page_idx, raw_page) in pdf.pages().iter().take(doc.page_count()).enumerate() {
        let Some(annots) = raw_page.raw().get::<HArray<'_>>(b"Annots") else {
            continue;
        };
        for (a_idx, elem) in annots.raw_iter().enumerate() {
            if out.len() >= MAX_ANNOTATIONS_PER_DOC.min(limits.max_objects) {
                break;
            }
            let (oid, dict) = match elem {
                MaybeRef::Ref(r) => {
                    let id: ObjectIdentifier = r.into();
                    if !seen_annots.insert(id) {
                        continue;
                    }
                    let Some(d) = xref.get::<HDict<'_>>(id) else {
                        continue;
                    };
                    (Some(id), d)
                }
                MaybeRef::NotRef(HObject::Dict(d)) => (None, d),
                _ => continue,
            };

            let Some(subtype) = dict.get::<HName<'_>>(b"Subtype") else {
                continue;
            };
            let Some(kind) = AnnotationKind::from_pdf_subtype(subtype.as_str()) else {
                continue;
            };

            let rect = match dict.get::<HRect>(b"Rect") {
                Some(r) => pdf_rect_to_top_left(raw_page, [r.x0, r.y0, r.x1, r.y1]),
                None => continue,
            };

            let id = dict
                .get::<HString<'_>>(b"NM")
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), 256))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("base-p{page_idx}-a{a_idx}"));

            if let Some(id_key) = oid {
                obj_id_to_nm.insert(id_key, id.clone());
            }

            let contents = dict
                .get::<HString<'_>>(b"Contents")
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), limits.max_string_bytes))
                .unwrap_or_default();
            let author = dict
                .get::<HString<'_>>(b"T")
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), 512))
                .unwrap_or_default();
            let modified = dict
                .get::<HString<'_>>(b"M")
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), 128))
                .unwrap_or_default();
            let quote = dict
                .get::<HString<'_>>(b"WathaeqQuote")
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), 1024))
                .unwrap_or_default();

            let color = read_pdf_rgb(&dict, kind.default_color());
            let opacity = dict
                .get::<f32>(b"CA")
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|v| v.clamp(0.05, 1.0))
                .unwrap_or(if kind == AnnotationKind::Highlight {
                    0.38
                } else {
                    1.0
                });

            let mut quads = Vec::new();
            if let Some(qp) = dict.get::<HArray<'_>>(b"QuadPoints") {
                let nums: Vec<f64> = qp.iter::<f64>().take(MAX_QUADS_PER_ANNOTATION * 8).collect();
                for chunk in nums.as_chunks::<8>().0 {
                    let xs = [chunk[0], chunk[2], chunk[4], chunk[6]];
                    let ys = [chunk[1], chunk[3], chunk[5], chunk[7]];
                    let (min_x, max_x) = (
                        xs.iter().copied().fold(f64::INFINITY, f64::min),
                        xs.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                    );
                    let (min_y, max_y) = (
                        ys.iter().copied().fold(f64::INFINITY, f64::min),
                        ys.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                    );
                    if min_x.is_finite() && max_x > min_x && min_y.is_finite() && max_y > min_y {
                        quads.push(pdf_rect_to_top_left(raw_page, [min_x, min_y, max_x, max_y]));
                    }
                }
            }
            if quads.is_empty() && kind != AnnotationKind::StickyNote {
                quads.push(rect);
            }

            let rec_idx = out.len();
            if let Some(irt_ref) = dict.get_ref(b"IRT") {
                pending_irt.push((rec_idx, irt_ref.into()));
            }

            out.push(AnnotationRecord {
                id,
                page: page_idx,
                kind,
                rect,
                quads,
                color,
                opacity,
                contents,
                quote,
                author,
                modified,
                in_reply_to: None,
                from_base: true,
            });
        }
    }

    for (rec_idx, parent_oid) in pending_irt {
        if let Some(parent_nm) = obj_id_to_nm.get(&parent_oid) {
            out[rec_idx].in_reply_to = Some(parent_nm.clone());
        }
    }

    out
}

fn read_pdf_rgb(dict: &HDict<'_>, fallback: [f32; 3]) -> [f32; 3] {
    let Some(c_arr) = dict.get::<HArray<'_>>(b"C") else {
        return fallback;
    };
    let vals: Vec<f32> = c_arr.iter::<f32>().take(4).collect();
    match vals.as_slice() {
        [r, g, b] if r.is_finite() && g.is_finite() && b.is_finite() => clamp_rgb([*r, *g, *b]),
        [gray] if gray.is_finite() => clamp_rgb([*gray, *gray, *gray]),
        _ => fallback,
    }
}

/// Build an ISO 32000-1 `/AP /N` Form XObject for `ann` (in PDF user-space coordinates)
/// so highlights, underlines, strikethroughs, and sticky notes render identically in
/// Acrobat, Poppler, pdf.js, Preview, Chrome, and Wathaeq.
fn build_annotation_appearance(
    builder: &mut PdfBuilder,
    ann: &AnnotationRecord,
    pdf_rect: [f64; 4],
    pdf_quads: &[[f64; 4]],
) -> Result<u32> {
    let [rx0, ry0, rx1, ry1] = pdf_rect;
    let w = (rx1 - rx0).max(1.0);
    let h = (ry1 - ry0).max(1.0);
    let [r, g, b] = clamp_rgb(ann.color);
    let mut resources = PdfVal::Dict(Vec::new());
    let mut ops = String::new();

    match ann.kind {
        AnnotationKind::Highlight => {
            let ca = ann.opacity.clamp(0.1, 0.85);
            let gs_id = builder.try_add_object(PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"ExtGState")),
                (b"ca".to_vec(), PdfVal::Real(f64::from(ca))),
                (b"CA".to_vec(), PdfVal::Real(f64::from(ca))),
                (b"BM".to_vec(), PdfVal::name(b"Multiply")),
            ]))?;
            resources.dict_set(
                b"ExtGState",
                PdfVal::Dict(vec![(b"GS0".to_vec(), PdfVal::obj_ref(gs_id))]),
            );
            writeln!(ops, "q\n/GS0 gs\n{r:.4} {g:.4} {b:.4} rg").unwrap();
            for &[qx0, qy0, qx1, qy1] in pdf_quads {
                let lx = qx0 - rx0;
                let ly = qy0 - ry0;
                let lw = (qx1 - qx0).max(1.0);
                let lh = (qy1 - qy0).max(1.0);
                writeln!(ops, "{lx:.3} {ly:.3} {lw:.3} {lh:.3} re f").unwrap();
            }
            ops.push_str("Q\n");
        }
        AnnotationKind::Underline => {
            writeln!(ops, "q\n{r:.4} {g:.4} {b:.4} RG\n1.25 w 1 J").unwrap();
            for &[qx0, qy0, qx1, qy1] in pdf_quads {
                let lx0 = qx0 - rx0;
                let lx1 = qx1 - rx0;
                let lh = (qy1 - qy0).max(1.0);
                let ly = (qy0 - ry0) + (lh * 0.12).min(2.0);
                writeln!(ops, "{lx0:.3} {ly:.3} m {lx1:.3} {ly:.3} l S").unwrap();
            }
            ops.push_str("Q\n");
        }
        AnnotationKind::StrikeOut => {
            writeln!(ops, "q\n{r:.4} {g:.4} {b:.4} RG\n1.25 w 1 J").unwrap();
            for &[qx0, qy0, qx1, qy1] in pdf_quads {
                let lx0 = qx0 - rx0;
                let lx1 = qx1 - rx0;
                let ly = ((qy0 + qy1) * 0.5) - ry0;
                writeln!(ops, "{lx0:.3} {ly:.3} m {lx1:.3} {ly:.3} l S").unwrap();
            }
            ops.push_str("Q\n");
        }
        AnnotationKind::StickyNote => {
            // Crisp rounded-square note pin with three horizontal comment lines inside.
            let dr = (r * 0.55).clamp(0.0, 1.0);
            let dg = (g * 0.55).clamp(0.0, 1.0);
            let db = (b * 0.55).clamp(0.0, 1.0);
            let pad = (w.min(h) * 0.08).max(1.0);
            let bw = (w - 2.0 * pad).max(4.0);
            let bh = (h - 2.0 * pad).max(4.0);
            writeln!(
                ops,
                "q\n{r:.4} {g:.4} {b:.4} rg\n{dr:.4} {dg:.4} {db:.4} RG\n1.0 w 1 J 1 j\n\
                 {pad:.2} {pad:.2} {bw:.2} {bh:.2} re B"
            )
            .unwrap();
            let lx0 = pad + bw * 0.22;
            let lx1 = pad + bw * 0.78;
            for frac in [0.68, 0.48, 0.28] {
                let ly = pad + bh * frac;
                writeln!(ops, "{lx0:.2} {ly:.2} m {lx1:.2} {ly:.2} l S").unwrap();
            }
            ops.push_str("Q\n");
        }
    }

    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(ops.as_bytes(), 6);
    builder.try_add_object(PdfVal::Stream {
        dict: vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
            (b"FormType".to_vec(), PdfVal::Int(1)),
            (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, w, h)),
            (b"Resources".to_vec(), resources),
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
        ],
        data: compressed,
    })
}

/// Emit `annotations` belonging to `page_idx` into `builder`, returning the newly allocated
/// indirect annotation object IDs to append to that page's `/Annots` array.
///
/// Resolves `/IRT` reply links against both previously created annotations (`nm_to_obj_id`)
/// and base document annotations on the same page.
pub(crate) fn write_page_annotations(
    builder: &mut PdfBuilder,
    geom: PageGeometry,
    page_obj_ref: PdfVal,
    annotations: &[&AnnotationRecord],
    nm_to_obj_id: &mut HashMap<String, u32>,
    limits: Limits,
) -> Result<Vec<u32>> {
    if annotations.is_empty() {
        return Ok(Vec::new());
    }
    let mut created_ids = Vec::with_capacity(annotations.len());

    // Preallocate IDs so replies can reference parents in any order.
    let mut staged: Vec<(u32, &AnnotationRecord)> = Vec::with_capacity(annotations.len());
    for &ann in annotations {
        let aid = builder.try_alloc_id()?;
        nm_to_obj_id.insert(ann.id.clone(), aid);
        staged.push((aid, ann));
    }

    for (aid, ann) in staged {
        if ann.contents.len() > limits.max_string_bytes {
            return Err(Error::BudgetExceeded(
                "annotation contents exceed max_string_bytes".to_string(),
            ));
        }
        let pdf_quads: Vec<[f64; 4]> = if ann.kind == AnnotationKind::StickyNote {
            Vec::new()
        } else if ann.quads.is_empty() {
            vec![geom.top_left_to_pdf(ann.rect)]
        } else {
            ann.quads
                .iter()
                .map(|&q| geom.top_left_to_pdf(q))
                .collect()
        };

        let pdf_rect = if !pdf_quads.is_empty() {
            let mut x0 = f64::INFINITY;
            let mut y0 = f64::INFINITY;
            let mut x1 = f64::NEG_INFINITY;
            let mut y1 = f64::NEG_INFINITY;
            for &[qx0, qy0, qx1, qy1] in &pdf_quads {
                x0 = x0.min(qx0);
                y0 = y0.min(qy0);
                x1 = x1.max(qx1);
                y1 = y1.max(qy1);
            }
            [x0, y0, x1, y1]
        } else {
            geom.top_left_to_pdf(ann.rect)
        };

        let ap_id = build_annotation_appearance(builder, ann, pdf_rect, &pdf_quads)?;
        let [r, g, b] = clamp_rgb(ann.color);

        let mut dict = vec![
            (b"Type".to_vec(), PdfVal::name(b"Annot")),
            (b"Subtype".to_vec(), PdfVal::name(ann.kind.pdf_subtype())),
            (
                b"Rect".to_vec(),
                PdfVal::rect(pdf_rect[0], pdf_rect[1], pdf_rect[2], pdf_rect[3]),
            ),
            (b"P".to_vec(), page_obj_ref.clone()),
            (b"F".to_vec(), PdfVal::Int(4)), // Print flag
            (
                b"C".to_vec(),
                PdfVal::Array(vec![
                    PdfVal::Real(f64::from(r)),
                    PdfVal::Real(f64::from(g)),
                    PdfVal::Real(f64::from(b)),
                ]),
            ),
            (
                b"CA".to_vec(),
                PdfVal::Real(f64::from(ann.opacity.clamp(0.05, 1.0))),
            ),
            (b"NM".to_vec(), PdfVal::text_str(&ann.id)),
            (
                b"AP".to_vec(),
                PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap_id))]),
            ),
        ];

        if !ann.contents.is_empty() {
            dict.push((b"Contents".to_vec(), PdfVal::text_str(&ann.contents)));
        }
        if !ann.quote.is_empty() {
            dict.push((b"WathaeqQuote".to_vec(), PdfVal::text_str(&ann.quote)));
        }
        if !ann.author.is_empty() {
            dict.push((b"T".to_vec(), PdfVal::text_str(&ann.author)));
        }
        if !ann.modified.is_empty() {
            dict.push((b"M".to_vec(), PdfVal::text_str(&ann.modified)));
        }

        if ann.kind == AnnotationKind::StickyNote {
            dict.push((b"Name".to_vec(), PdfVal::name(b"Comment")));
            dict.push((b"Open".to_vec(), PdfVal::Bool(false)));
            if let Some(parent_id) = ann.in_reply_to.as_ref().and_then(|nm| nm_to_obj_id.get(nm)) {
                dict.push((b"IRT".to_vec(), PdfVal::obj_ref(*parent_id)));
                dict.push((b"RT".to_vec(), PdfVal::name(b"R")));
            }
        } else {
            // ISO 32000-1 Table 179 QuadPoints: top-left, top-right, bottom-left, bottom-right.
            let mut qp = Vec::with_capacity(pdf_quads.len() * 8);
            for &[qx0, qy0, qx1, qy1] in &pdf_quads {
                qp.push(PdfVal::Real(qx0));
                qp.push(PdfVal::Real(qy1));
                qp.push(PdfVal::Real(qx1));
                qp.push(PdfVal::Real(qy1));
                qp.push(PdfVal::Real(qx0));
                qp.push(PdfVal::Real(qy0));
                qp.push(PdfVal::Real(qx1));
                qp.push(PdfVal::Real(qy0));
            }
            dict.push((b"QuadPoints".to_vec(), PdfVal::Array(qp)));
        }

        builder.set_object(aid, PdfVal::Dict(dict));
        created_ids.push(aid);
    }

    Ok(created_ids)
}

/// Export a clean Markdown summary of all annotations and threaded replies (supports Arabic & English).
pub fn export_comments_markdown(annotations: &[AnnotationRecord], rtl: bool) -> String {
    let mut out = String::new();
    if rtl {
        out.push_str("# ملخص التعليقات والملاحظات\n\n");
    } else {
        out.push_str("# Comments & Annotations Summary\n\n");
    }
    if annotations.is_empty() {
        out.push_str(if rtl {
            "_لا توجد تعليقات أو ملاحظات._\n"
        } else {
            "_No comments or annotations._\n"
        });
        return out;
    }

    let mut replies_by_parent: HashMap<&str, Vec<&AnnotationRecord>> = HashMap::new();
    let mut roots: Vec<&AnnotationRecord> = Vec::new();
    for ann in annotations {
        if let Some(ref parent) = ann.in_reply_to {
            replies_by_parent
                .entry(parent.as_str())
                .or_default()
                .push(ann);
        } else {
            roots.push(ann);
        }
    }

    for ann in roots {
        let kind_label = match (ann.kind, rtl) {
            (AnnotationKind::Highlight, true) => "تظليل",
            (AnnotationKind::Highlight, false) => "Highlight",
            (AnnotationKind::Underline, true) => "تسطير",
            (AnnotationKind::Underline, false) => "Underline",
            (AnnotationKind::StrikeOut, true) => "يتوسطه خط",
            (AnnotationKind::StrikeOut, false) => "Strikethrough",
            (AnnotationKind::StickyNote, true) => "ملاحظة",
            (AnnotationKind::StickyNote, false) => "Sticky Note",
        };
        let page_num = ann.page + 1;
        if rtl {
            let _ = write!(out, "- **صفحة {page_num} · {kind_label}**");
        } else {
            let _ = write!(out, "- **Page {page_num} · {kind_label}**");
        }
        if !ann.author.is_empty() {
            let _ = write!(out, " ({})", ann.author);
        }
        out.push('\n');
        if !ann.quote.is_empty() {
            let _ = writeln!(out, "  > {}", ann.quote.replace('\n', " "));
        }
        if !ann.contents.is_empty() {
            let _ = writeln!(out, "  {}", ann.contents.replace('\n', "\n  "));
        }
        if let Some(replies) = replies_by_parent.get(ann.id.as_str()) {
            for rep in replies {
                let who = if rep.author.is_empty() {
                    if rtl { "رد" } else { "Reply" }
                } else {
                    rep.author.as_str()
                };
                let _ = writeln!(out, "  - **{who}**: {}", rep.contents.replace('\n', " "));
            }
        }
        out.push('\n');
    }
    out
}
