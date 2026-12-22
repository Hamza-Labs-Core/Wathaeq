// SPDX-License-Identifier: MPL-2.0
//! Drawn and picture visual signatures (Fill & Sign) for Wathaeq (#19).
//!
//! Safety & honesty guarantees:
//! - Pure-Rust, `#![forbid(unsafe_code)]`, `wasm32`-clean core.
//! - **Clearly distinguished from cryptographic certificate signatures**: written strictly as
//!   `/Subtype /Stamp` annotations (NEVER `/FT /Sig`!) with explicit `/Subj` and `/Contents`
//!   identifying the mark as a visual drawing or image, NOT a certificate-backed digital signature.
//! - **Local-only storage**: saved signatures in [`VisualSignatureStore`] live strictly in a local
//!   directory on this computer and are never transmitted over the network.
//! - Bounded strokes, points, image dimensions, and store size against hostile inputs.

use crate::document::{Document, Rect};
use crate::error::{Error, Result};
use crate::image_io::decode_image;
use crate::limits::Limits;
use crate::security::decode_pdf_string_bounded;
use crate::writer::{PdfBuilder, PdfVal};
use hayro_syntax::object::{Array as HArray, Name as HName, Object as HObject, String as HString};
use hayro_syntax::page::{Page, Rotation};
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

/// Maximum visual signatures placed per document.
pub const MAX_VISUAL_SIGNATURES_PER_DOC: usize = 256;
/// Maximum strokes in a single drawn signature.
pub const MAX_INK_STROKES: usize = 256;
/// Maximum points per ink stroke.
pub const MAX_POINTS_PER_STROKE: usize = 4096;
/// Maximum encoded bytes for a picture signature image (2 MiB).
pub const MAX_SIGNATURE_IMAGE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum reusable signatures saved in local-only storage on this computer.
pub const MAX_LOCAL_STORED_SIGNATURES: usize = 16;

/// Explicit non-certificate English subject embedded on every visual signature stamp.
pub const VISUAL_SIG_SUBJ_EN: &str = "Visual Signature (Picture/Drawing — Not a Certificate Signature)";
/// Explicit non-certificate Arabic subject.
pub const VISUAL_SIG_SUBJ_AR: &str = "توقيع مرئي (صورة/رسم — ليس توقيعاً بشهادة رقمية)";
/// Explicit local-only disclosure (English).
pub const VISUAL_SIG_LOCAL_NOTICE_EN: &str =
    "Drawn or picture signature — an image only, NOT a cryptographic certificate signature. Saved on this computer only.";
/// Explicit local-only disclosure (Arabic).
pub const VISUAL_SIG_LOCAL_NOTICE_AR: &str =
    "توقيع بالرسم أو الصورة — صورة مرئية فقط وليس توقيعاً بشهادة رقمية. يُحفظ على هذا الجهاز فقط.";

/// A single ink polyline normalized into `[0.0, 1.0] x [0.0, 1.0]` (top-left origin).
#[derive(Debug, Clone, PartialEq)]
pub struct InkStroke {
    /// Ordered `(x, y)` coordinates in `[0.0, 1.0]`.
    pub points: Vec<(f32, f32)>,
}

/// Source artwork for a visual (non-certificate) signature.
#[derive(Debug, Clone, PartialEq)]
pub enum VisualSignatureSource {
    /// Handwritten ink strokes drawn with mouse, pen, or touch.
    Drawn {
        /// One or more normalized ink strokes.
        strokes: Vec<InkStroke>,
        /// RGB ink color (`0.0..=1.0`, default dark navy `[0.08, 0.16, 0.42]`).
        ink_color: [f32; 3],
        /// Stroke thickness in PDF points (`0.5..=8.0`).
        stroke_width_pt: f32,
    },
    /// Picture signature (PNG with transparency, JPEG, WebP, or TIFF).
    Image {
        /// Encoded image bytes validated by [`crate::image_io::decode_image`].
        bytes: Vec<u8>,
    },
}

impl VisualSignatureSource {
    /// Validate bounds and image decodeability before storing or placing.
    pub fn validate(&self, limits: Limits) -> Result<()> {
        match self {
            Self::Drawn {
                strokes,
                ink_color,
                stroke_width_pt,
            } => {
                if strokes.is_empty() {
                    return Err(Error::InvalidPdf(
                        "drawn signature must contain at least one stroke".to_string(),
                    ));
                }
                if strokes.len() > MAX_INK_STROKES {
                    return Err(Error::BudgetExceeded(format!(
                        "drawn signature exceeds {MAX_INK_STROKES} strokes"
                    )));
                }
                if !stroke_width_pt.is_finite() || *stroke_width_pt < 0.25 || *stroke_width_pt > 12.0
                {
                    return Err(Error::InvalidPdf(
                        "stroke width must be between 0.25 and 12.0 pt".to_string(),
                    ));
                }
                for c in ink_color {
                    if !c.is_finite() {
                        return Err(Error::InvalidPdf("non-finite ink color".to_string()));
                    }
                }
                let mut has_point = false;
                for st in strokes {
                    if st.points.len() > MAX_POINTS_PER_STROKE {
                        return Err(Error::BudgetExceeded(format!(
                            "stroke exceeds {MAX_POINTS_PER_STROKE} points"
                        )));
                    }
                    for &(x, y) in &st.points {
                        if !x.is_finite() || !y.is_finite() {
                            return Err(Error::InvalidPdf("non-finite stroke point".to_string()));
                        }
                        has_point = true;
                    }
                }
                if !has_point {
                    return Err(Error::InvalidPdf(
                        "drawn signature contains no points".to_string(),
                    ));
                }
                Ok(())
            }
            Self::Image { bytes } => {
                if bytes.is_empty() {
                    return Err(Error::InvalidPdf("signature image is empty".to_string()));
                }
                if bytes.len() > MAX_SIGNATURE_IMAGE_BYTES {
                    return Err(Error::BudgetExceeded(format!(
                        "signature image exceeds {MAX_SIGNATURE_IMAGE_BYTES} bytes"
                    )));
                }
                let _decoded = decode_image(bytes, limits)?;
                Ok(())
            }
        }
    }

    /// True if this source is a drawn ink signature; false if it is a picture signature.
    pub const fn is_drawn(&self) -> bool {
        matches!(self, Self::Drawn { .. })
    }
}

/// A placed visual (non-certificate) signature record on a PDF page.
#[derive(Debug, Clone, PartialEq)]
pub struct VisualSignatureRecord {
    /// Stable `/NM` annotation identifier (prefixed `wathaeq-vsig-`).
    pub id: String,
    /// 0-based page index where placed.
    pub page: usize,
    /// Placement rectangle in rendered top-left page points.
    pub rect: Rect,
    /// Human-readable label (e.g. signer's display name or `"Drawn signature"`).
    pub label: String,
    /// True if drawn ink, false if picture image.
    pub is_drawn: bool,
    /// Artwork payload (`Some` for session additions; `None` for already-baked base stamps).
    pub source: Option<VisualSignatureSource>,
}

/// Read all Wathaeq visual signature stamps (`/Subtype /Stamp` with `/NM` starting with
/// `wathaeq-vsig-` or `/Name /WathaeqVisualSignature`) already present in `doc`.
pub fn read_visual_signatures(doc: &Document) -> Vec<VisualSignatureRecord> {
    let mut out = Vec::new();
    let raw = doc.raw_pdf();
    for (pidx, page) in raw.pages().iter().enumerate() {
        let Some(annots) = page.raw().get::<HArray<'_>>(b"Annots") else {
            continue;
        };
        for obj in annots.iter::<HObject<'_>>().take(MAX_VISUAL_SIGNATURES_PER_DOC * 2) {
            if out.len() >= MAX_VISUAL_SIGNATURES_PER_DOC {
                break;
            }
            let HObject::Dict(dict) = obj else { continue };
            if dict.get::<HName<'_>>(b"Subtype").as_deref() != Some(b"Stamp") {
                continue;
            }
            let nm = dict
                .get::<HString<'_>>(b"NM")
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), 256))
                .unwrap_or_default();
            let stamp_name = dict
                .get::<HName<'_>>(b"Name")
                .map(|n| n.as_ref().to_vec())
                .unwrap_or_default();
            if !nm.starts_with("wathaeq-vsig-")
                && stamp_name.as_slice() != b"WathaeqVisualSignature"
                && stamp_name.as_slice() != b"WathaeqVisualSignatureImage"
            {
                continue;
            }
            let Some(rect_arr) = dict.get::<HArray<'_>>(b"Rect") else {
                continue;
            };
            let nums: Vec<f64> = rect_arr
                .iter::<HObject<'_>>()
                .filter_map(|o| match o {
                    HObject::Number(n) if n.as_f64().is_finite() => Some(n.as_f64()),
                    _ => None,
                })
                .collect();
            if nums.len() < 4 {
                continue;
            }
            let rect = pdf_rect_to_display(page, [nums[0], nums[1], nums[2], nums[3]]);
            let label = dict
                .get::<HString<'_>>(b"T")
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), 256))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Visual signature".to_string());
            let is_drawn = stamp_name.as_slice() != b"WathaeqVisualSignatureImage";
            out.push(VisualSignatureRecord {
                id: if nm.is_empty() {
                    format!("wathaeq-vsig-p{pidx}-{}", out.len())
                } else {
                    nm
                },
                page: pidx,
                rect,
                label,
                is_drawn,
                source: None,
            });
        }
    }
    out
}

fn pdf_rect_to_display(page: &Page<'_>, r: [f64; 4]) -> Rect {
    let crop = page.intersected_crop_box();
    let (base_w, base_h) = page.base_dimensions();
    let x0 = (r[0].min(r[2]) - crop.x0) as f32;
    let x1 = (r[0].max(r[2]) - crop.x0) as f32;
    let y0_top = (base_h as f64 - (r[1].max(r[3]) - crop.y0)) as f32;
    let y1_top = (base_h as f64 - (r[1].min(r[3]) - crop.y0)) as f32;
    let unrot = Rect {
        x: x0.max(0.0),
        y: y0_top.max(0.0),
        w: (x1 - x0).max(1.0),
        h: (y1_top - y0_top).max(1.0),
    };
    match page.rotation() {
        Rotation::None => unrot,
        Rotation::Horizontal => Rect {
            x: (base_h - (unrot.y + unrot.h)).max(0.0),
            y: unrot.x.max(0.0),
            w: unrot.h,
            h: unrot.w,
        },
        Rotation::Flipped => Rect {
            x: (base_w - (unrot.x + unrot.w)).max(0.0),
            y: (base_h - (unrot.y + unrot.h)).max(0.0),
            w: unrot.w,
            h: unrot.h,
        },
        Rotation::FlippedHorizontal => Rect {
            x: unrot.y.max(0.0),
            y: (base_w - (unrot.x + unrot.w)).max(0.0),
            w: unrot.h,
            h: unrot.w,
        },
    }
}

fn display_rect_to_pdf(page: &Page<'_>, r: Rect) -> [f64; 4] {
    let crop = page.intersected_crop_box();
    let (base_w, base_h) = page.base_dimensions();
    let unrot = match page.rotation() {
        Rotation::None => r,
        Rotation::Horizontal => Rect {
            x: r.y,
            y: (base_h - (r.x + r.w)).max(0.0),
            w: r.h,
            h: r.w,
        },
        Rotation::Flipped => Rect {
            x: (base_w - (r.x + r.w)).max(0.0),
            y: (base_h - (r.y + r.h)).max(0.0),
            w: r.w,
            h: r.h,
        },
        Rotation::FlippedHorizontal => Rect {
            x: (base_w - (r.y + r.h)).max(0.0),
            y: r.x,
            w: r.h,
            h: r.w,
        },
    };
    let x0 = crop.x0 + f64::from(unrot.x);
    let x1 = crop.x0 + f64::from(unrot.x + unrot.w.max(12.0));
    let y1 = crop.y0 + (f64::from(base_h) - f64::from(unrot.y));
    let y0 = crop.y0 + (f64::from(base_h) - f64::from(unrot.y + unrot.h.max(12.0)));
    [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)]
}

/// Emit smooth Catmull-Rom cubic Bézier ink curves for a drawn signature inside `[0, 0, w, h]`.
fn build_drawn_appearance_stream(
    strokes: &[InkStroke],
    ink_color: [f32; 3],
    stroke_width_pt: f32,
    width: f64,
    height: f64,
) -> Vec<u8> {
    let mut ops = String::new();
    let r = ink_color[0].clamp(0.0, 1.0);
    let g = ink_color[1].clamp(0.0, 1.0);
    let b = ink_color[2].clamp(0.0, 1.0);
    let pad = (stroke_width_pt as f64).max(2.0);
    let inner_w = (width - pad * 2.0).max(4.0);
    let inner_h = (height - pad * 2.0).max(4.0);

    ops.push_str(&format!(
        "q\n{r:.4} {g:.4} {b:.4} RG\n{r:.4} {g:.4} {b:.4} rg\n{stroke_width_pt:.2} w\n1 J\n1 j\n"
    ));

    let map_pt = |(nx, ny): (f32, f32)| -> (f64, f64) {
        let px = pad + f64::from(nx.clamp(0.0, 1.0)) * inner_w;
        // Flip top-left normalized Y to PDF bottom-up Y.
        let py = pad + f64::from(1.0 - ny.clamp(0.0, 1.0)) * inner_h;
        (px, py)
    };

    for stroke in strokes {
        if stroke.points.is_empty() {
            continue;
        }
        if stroke.points.len() == 1 {
            let (x, y) = map_pt(stroke.points[0]);
            ops.push_str(&format!("{x:.2} {y:.2} m\n{:.2} {y:.2} l\nS\n", x + 0.5));
            continue;
        }
        let pts: Vec<(f64, f64)> = stroke.points.iter().copied().map(map_pt).collect();
        ops.push_str(&format!("{:.2} {:.2} m\n", pts[0].0, pts[0].1));
        if pts.len() == 2 {
            ops.push_str(&format!("{:.2} {:.2} l\nS\n", pts[1].0, pts[1].1));
            continue;
        }
        // Catmull-Rom to cubic Bézier for smooth calligraphic ink flow.
        for i in 0..pts.len() - 1 {
            let p0 = if i == 0 { pts[0] } else { pts[i - 1] };
            let p1 = pts[i];
            let p2 = pts[i + 1];
            let p3 = if i + 2 < pts.len() {
                pts[i + 2]
            } else {
                pts[pts.len() - 1]
            };
            let c1x = p1.0 + (p2.0 - p0.0) / 6.0;
            let c1y = p1.1 + (p2.1 - p0.1) / 6.0;
            let c2x = p2.0 - (p3.0 - p1.0) / 6.0;
            let c2y = p2.1 - (p3.1 - p1.1) / 6.0;
            ops.push_str(&format!(
                "{c1x:.2} {c1y:.2} {c2x:.2} {c2y:.2} {:.2} {:.2} c\n",
                p2.0, p2.1
            ));
        }
        ops.push_str("S\n");
    }
    ops.push_str("Q\n");
    ops.into_bytes()
}

/// Write placed visual signature `/Stamp` annotations onto a page in `builder`.
/// Strictly emits `/Subtype /Stamp` (NEVER `/FT /Sig`) with clear non-certificate metadata.
pub(crate) fn write_page_visual_signatures(
    builder: &mut PdfBuilder,
    page: &Page<'_>,
    page_ref: PdfVal,
    sigs: &[&VisualSignatureRecord],
    limits: Limits,
) -> Result<Vec<u32>> {
    let mut new_ids = Vec::with_capacity(sigs.len());
    for sig in sigs {
        let Some(ref source) = sig.source else {
            continue;
        };
        source.validate(limits)?;
        let pdf_rect = display_rect_to_pdf(page, sig.rect);
        let width = (pdf_rect[2] - pdf_rect[0]).abs().max(12.0);
        let height = (pdf_rect[3] - pdf_rect[1]).abs().max(12.0);

        let (ap_id, stamp_name) = match source {
            VisualSignatureSource::Drawn {
                strokes,
                ink_color,
                stroke_width_pt,
            } => {
                let raw_ops =
                    build_drawn_appearance_stream(strokes, *ink_color, *stroke_width_pt, width, height);
                let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw_ops, 6);
                let ap = builder.try_add_object(PdfVal::Stream {
                    dict: vec![
                        (b"Type".to_vec(), PdfVal::name(b"XObject")),
                        (b"Subtype".to_vec(), PdfVal::name(b"Form")),
                        (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, width, height)),
                        (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                        (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
                    ],
                    data: compressed,
                })?;
                (ap, b"WathaeqVisualSignature".as_slice())
            }
            VisualSignatureSource::Image { bytes } => {
                let decoded = decode_image(bytes, limits)?;
                let img_id = builder.embed_image_with_limits(&decoded, Some(limits))?;
                let iw = f64::from(decoded.width.max(1));
                let ih = f64::from(decoded.height.max(1));
                let scale = (width / iw).min(height / ih);
                let draw_w = iw * scale;
                let draw_h = ih * scale;
                let dx = (width - draw_w) * 0.5;
                let dy = (height - draw_h) * 0.5;
                let ops = format!("q\n{draw_w:.3} 0 0 {draw_h:.3} {dx:.3} {dy:.3} cm\n/Im0 Do\nQ\n");
                let ap = builder.try_add_object(PdfVal::Stream {
                    dict: vec![
                        (b"Type".to_vec(), PdfVal::name(b"XObject")),
                        (b"Subtype".to_vec(), PdfVal::name(b"Form")),
                        (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, width, height)),
                        (
                            b"Resources".to_vec(),
                            PdfVal::Dict(vec![(
                                b"XObject".to_vec(),
                                PdfVal::Dict(vec![(b"Im0".to_vec(), PdfVal::obj_ref(img_id))]),
                            )]),
                        ),
                    ],
                    data: ops.into_bytes(),
                })?;
                (ap, b"WathaeqVisualSignatureImage".as_slice())
            }
        };

        let contents = if sig.label.trim().is_empty() {
            format!("{VISUAL_SIG_SUBJ_EN} | {VISUAL_SIG_SUBJ_AR}")
        } else {
            format!("{} — {VISUAL_SIG_SUBJ_EN} | {VISUAL_SIG_SUBJ_AR}", sig.label)
        };
        let annot_dict = PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Annot")),
            (b"Subtype".to_vec(), PdfVal::name(b"Stamp")),
            (b"Name".to_vec(), PdfVal::name(stamp_name)),
            (
                b"Rect".to_vec(),
                PdfVal::rect(pdf_rect[0], pdf_rect[1], pdf_rect[2], pdf_rect[3]),
            ),
            (b"P".to_vec(), page_ref.clone()),
            (b"F".to_vec(), PdfVal::Int(4)), // Print flag so visual signature prints cleanly
            (b"NM".to_vec(), PdfVal::text_str(&sig.id)),
            (b"T".to_vec(), PdfVal::text_str(&sig.label)),
            (b"Subj".to_vec(), PdfVal::text_str(VISUAL_SIG_SUBJ_EN)),
            (b"Contents".to_vec(), PdfVal::text_str(&contents)),
            (
                b"AP".to_vec(),
                PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap_id))]),
            ),
        ]);
        let annot_id = builder.try_add_object(annot_dict)?;
        new_ids.push(annot_id);
    }
    Ok(new_ids)
}

/// A reusable drawn or picture signature saved strictly locally on this computer.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredVisualSignature {
    /// Local unique key (ASCII filename stem, e.g. `"sig-1"`).
    pub id: String,
    /// User-chosen display name (Arabic or English).
    pub label: String,
    /// Drawn strokes or picture bytes.
    pub source: VisualSignatureSource,
}

/// Local-only on-disk store for reusable drawn and picture signatures.
/// Kept strictly on this computer (never uploaded or synced).
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone)]
pub struct VisualSignatureStore {
    dir: PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
impl VisualSignatureStore {
    /// Open or create a local-only signature store inside `dir`.
    pub fn in_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Default per-user local-only directory for Wathaeq visual signatures.
    pub fn default_local_dir() -> PathBuf {
        #[cfg(target_os = "windows")]
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("Wathaeq").join("visual-signatures");
        }
        #[cfg(target_os = "macos")]
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Wathaeq")
                .join("visual-signatures");
        }
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(xdg).join("wathaeq").join("visual-signatures");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("wathaeq")
                .join("visual-signatures");
        }
        std::env::temp_dir().join("wathaeq-visual-signatures")
    }

    /// Directory path on this computer where signatures are stored.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Save a drawn or picture signature locally on this computer via atomic write.
    pub fn save(&self, sig: &StoredVisualSignature, limits: Limits) -> Result<()> {
        sig.source.validate(limits)?;
        let safe_id = sanitize_local_id(&sig.id)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| {
            Error::InvalidPdf(format!(
                "could not create local signature store ({:?})",
                e.kind()
            ))
        })?;
        let existing = self.list(limits)?;
        if existing.len() >= MAX_LOCAL_STORED_SIGNATURES
            && !existing.iter().any(|s| s.id == safe_id)
        {
            return Err(Error::BudgetExceeded(format!(
                "local signature store limit ({MAX_LOCAL_STORED_SIGNATURES}) reached"
            )));
        }
        let encoded = encode_stored_signature(&safe_id, &sig.label, &sig.source);
        let path = self.dir.join(format!("{safe_id}.wvsig"));
        crate::writer::write_atomic(&path, &encoded).map_err(|e| {
            Error::InvalidPdf(format!(
                "could not save local signature ({:?})",
                e.kind()
            ))
        })?;
        Ok(())
    }

    /// List all valid visual signatures saved locally in this directory.
    pub fn list(&self, limits: Limits) -> Result<Vec<StoredVisualSignature>> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let entries = std::fs::read_dir(&self.dir).map_err(|e| {
            Error::InvalidPdf(format!(
                "could not read local signature store ({:?})",
                e.kind()
            ))
        })?;
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("wvsig"))
            .collect();
        paths.sort();
        for path in paths.into_iter().take(MAX_LOCAL_STORED_SIGNATURES) {
            let meta = match std::fs::metadata(&path) {
                Ok(m) if m.len() <= (MAX_SIGNATURE_IMAGE_BYTES as u64 + 65_536) => m,
                _ => continue,
            };
            let _ = meta;
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(sig) = decode_stored_signature(&bytes, limits) {
                    out.push(sig);
                }
            }
        }
        Ok(out)
    }

    /// Delete a saved local signature by ID. Returns `true` if a file was removed.
    pub fn delete(&self, id: &str) -> Result<bool> {
        let safe_id = sanitize_local_id(id)?;
        let path = self.dir.join(format!("{safe_id}.wvsig"));
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::InvalidPdf(format!(
                "could not delete local signature ({:?})",
                e.kind()
            ))),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn sanitize_local_id(id: &str) -> Result<String> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Error::InvalidPdf(
            "local signature id must be 1..=64 ASCII letters, digits, '-' or '_'".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

// Simple deterministic binary envelope `WVSIG1\0` (zero serde dependency needed in wathaeq-core).
#[cfg(not(target_arch = "wasm32"))]
fn encode_stored_signature(id: &str, label: &str, source: &VisualSignatureSource) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"WVSIG1\0");
    let push_bytes = |buf: &mut Vec<u8>, b: &[u8]| {
        buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
        buf.extend_from_slice(b);
    };
    push_bytes(&mut out, id.as_bytes());
    push_bytes(&mut out, label.as_bytes());
    match source {
        VisualSignatureSource::Drawn {
            strokes,
            ink_color,
            stroke_width_pt,
        } => {
            out.push(1u8);
            for c in ink_color {
                out.extend_from_slice(&c.to_le_bytes());
            }
            out.extend_from_slice(&stroke_width_pt.to_le_bytes());
            out.extend_from_slice(&(strokes.len() as u32).to_le_bytes());
            for st in strokes {
                out.extend_from_slice(&(st.points.len() as u32).to_le_bytes());
                for &(x, y) in &st.points {
                    out.extend_from_slice(&x.to_le_bytes());
                    out.extend_from_slice(&y.to_le_bytes());
                }
            }
        }
        VisualSignatureSource::Image { bytes } => {
            out.push(2u8);
            push_bytes(&mut out, bytes);
        }
    }
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_stored_signature(data: &[u8], limits: Limits) -> Result<StoredVisualSignature> {
    if !data.starts_with(b"WVSIG1\0") {
        return Err(Error::InvalidPdf("invalid local signature header".to_string()));
    }
    let mut pos = 7usize;
    let take = |pos: &mut usize, n: usize| -> Result<&[u8]> {
        let end = pos
            .checked_add(n)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| Error::InvalidPdf("truncated local signature".to_string()))?;
        let slice = &data[*pos..end];
        *pos = end;
        Ok(slice)
    };
    let read_u32 = |pos: &mut usize| -> Result<u32> {
        let b = take(pos, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let read_f32 = |pos: &mut usize| -> Result<f32> {
        let b = take(pos, 4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let id_len = read_u32(&mut pos)? as usize;
    if id_len > 64 {
        return Err(Error::InvalidPdf("invalid stored signature id length".to_string()));
    }
    let id = std::str::from_utf8(take(&mut pos, id_len)?)
        .map_err(|_| Error::InvalidPdf("non-UTF8 stored signature id".to_string()))?
        .to_string();
    let label_len = read_u32(&mut pos)? as usize;
    if label_len > 1024 {
        return Err(Error::InvalidPdf("invalid stored signature label".to_string()));
    }
    let label = std::str::from_utf8(take(&mut pos, label_len)?)
        .map_err(|_| Error::InvalidPdf("non-UTF8 stored signature label".to_string()))?
        .to_string();
    let kind = take(&mut pos, 1)?[0];
    let source = match kind {
        1 => {
            let ink_color = [
                read_f32(&mut pos)?,
                read_f32(&mut pos)?,
                read_f32(&mut pos)?,
            ];
            let stroke_width_pt = read_f32(&mut pos)?;
            let scount = read_u32(&mut pos)? as usize;
            if scount > MAX_INK_STROKES {
                return Err(Error::BudgetExceeded("too many stored strokes".to_string()));
            }
            let mut strokes = Vec::with_capacity(scount);
            for _ in 0..scount {
                let pcount = read_u32(&mut pos)? as usize;
                if pcount > MAX_POINTS_PER_STROKE {
                    return Err(Error::BudgetExceeded("too many stored points".to_string()));
                }
                let mut points = Vec::with_capacity(pcount);
                for _ in 0..pcount {
                    points.push((read_f32(&mut pos)?, read_f32(&mut pos)?));
                }
                strokes.push(InkStroke { points });
            }
            VisualSignatureSource::Drawn {
                strokes,
                ink_color,
                stroke_width_pt,
            }
        }
        2 => {
            let blen = read_u32(&mut pos)? as usize;
            if blen > MAX_SIGNATURE_IMAGE_BYTES {
                return Err(Error::BudgetExceeded("stored signature image too large".to_string()));
            }
            let bytes = take(&mut pos, blen)?.to_vec();
            VisualSignatureSource::Image { bytes }
        }
        _ => return Err(Error::InvalidPdf("unknown stored signature kind".to_string())),
    };
    source.validate(limits)?;
    Ok(StoredVisualSignature { id, label, source })
}
