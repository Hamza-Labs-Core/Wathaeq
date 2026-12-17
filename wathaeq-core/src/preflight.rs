// SPDX-License-Identifier: MPL-2.0
//! Unified, bounded streaming-decompression and recursive page/document pre-flight engine.
//!
//! Runs BEFORE `hayro` or `hayro-interpret` ever decodes streams or interprets operators:
//! - Pre-open bounded verification of XRef streams (`/Type /XRef`) and Object Streams
//!   (`/Type /ObjStm`) before `Pdf::new_with_password`.
//! - Exact `hayro-syntax 0.10.0` decoder parity:
//!   - `FlateDecode` via `miniz_oxide` with 32 KiB zero-window retry on failed inflate and
//!     PNG (10..=15) / TIFF (2) predictor unfiltering, strictly bounded by `max_stream_bytes`,
//!     `max_total_decompressed_bytes`, and `max_stream_expansion_ratio`.
//!   - `LzwDecode` with exact `/Filter` + `/DecodeParms` positional alignment (preserving unknown
//!     filter slots) and PNG/TIFF predictor unfiltering.
//!   - `Ascii85Decode` matching `hayro-syntax` `z`-in-partial-group flushing.
//!   - `RunLengthDecode` and `AsciiHexDecode`.
//!   - Real header dimension parsing for `JPXDecode` (JP2 `ihdr`/`jp2c` SIZ) and `JBIG2Decode`
//!     (Page Information segment type 48 + `/JBIG2Globals` bounded decode).
//!   - Fail-closed semantics: any filtered stream that fails to decode cleanly or exceeds budget
//!     records a blocking violation instead of being silently treated as empty.
//! - Complete reachable page resource accounting using inherited `Page::resources()`:
//!   - Multi-stream `/Contents`, Form XObjects (active-set cycle check, unconditional memoization
//!     keyed by `(obj_id, resources_identity)`, subtree-height revisit check, per-use op AND
//!     decoded-byte charging), Image XObjects + `/SMask`/`/Mask` recursion with cycle/depth/memo,
//!     inline images (`BI`/`ID`), `/ExtGState` (`/SMask`, `/TR`/`/TR2`/`/BG`/`/UCR`, `/Font`),
//!     tiling & shading `/Pattern`s, `/ColorSpace` (`/ICCBased`, `/Indexed`, `/Separation`,
//!     `/DeviceN`), `/Shading` (types 4-7) & `/Function` (types 0/3/4), embedded fonts
//!     (`/FontFile*`, `/ToUnicode`, `/Encoding`, `/DescendantFonts`), Type3 `/CharProcs` charged
//!     per glyph invocation across `Tj`/`TJ`/`'`/`"`, and visible `/Annots` `/AP` `/N` with
//!     blocking violation if `max_page_annotations` is exceeded.

use crate::error::{Error, Result};
use crate::limits::Limits;
use hayro_syntax::content::ops::TypedInstruction;
use hayro_syntax::content::TypedIter;
use hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::page::{Page, Resources};
use hayro_syntax::Filter;
use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
use miniz_oxide::inflate::core::{decompress, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

/// Floor below which small compressed streams are not rejected for high expansion ratios.
const EXPANSION_RATIO_FLOOR_BYTES: usize = 64 * 1024;
/// Fixed 32 KiB window / ring buffer size for FlateDecode.
const WINDOW_SIZE: usize = 32 * 1024;

/// Safety budget violation detected during page pre-flight inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreflightViolation {
    /// A stream exceeded `max_stream_bytes`, `max_total_decompressed_bytes`,
    /// `max_stream_expansion_ratio`, or failed filtered decoding cleanly.
    DecodeBudget,
    /// A reachable image (XObject, mask, inline image, JPX, or JBIG2) exceeded `max_image_pixels`
    /// or had unverifiable codec dimensions.
    ImageTooLarge,
    /// Reachable content-stream operators or annotations exceeded `max_ops_per_page` / `max_page_annotations`.
    OpBudget,
    /// Recursive Form/Pattern/SMask/Image-Mask/Type3 nesting exceeded `max_xobject_depth` or contained a cycle.
    XObjectDepth,
}

/// Summary returned by [`preflight_page`].
#[derive(Debug, Clone, Default)]
pub struct PreflightReport {
    /// Distinct budget violations encountered while scanning reachable page content.
    pub violations: Vec<PreflightViolation>,
    /// Total reachable content-stream operators counted (up to `max_ops_per_page + 1`).
    pub total_ops: usize,
    /// Total decoded stream bytes charged across stream invocations on this page.
    pub total_decoded_bytes: usize,
}

impl PreflightReport {
    fn record(&mut self, violation: PreflightViolation) {
        if !self.violations.contains(&violation) {
            self.violations.push(violation);
        }
    }

    /// True if any violation that should prevent rendering occurred.
    pub fn has_render_violation(&self) -> bool {
        !self.violations.is_empty()
    }

    /// True if any violation that should prevent text extraction occurred.
    /// (Oversized images alone do not affect text extraction because `TextExtractorDevice`
    /// never decodes image pixel buffers.)
    pub fn has_text_violation(&self) -> bool {
        self.violations.iter().any(|v| {
            matches!(
                v,
                PreflightViolation::DecodeBudget
                    | PreflightViolation::OpBudget
                    | PreflightViolation::XObjectDepth
            )
        })
    }
}

/// Safe identity key for a `Resources` bundle in the immutable PDF buffer (works for indirect,
/// direct inline, and `/Pages`-inherited resource dictionaries).
type ResourcesKey = ((usize, usize), (usize, usize), (usize, usize));

fn resources_key(res: &Resources<'_>) -> ResourcesKey {
    let id = |d: &Dict<'_>| (d.data().as_ptr() as usize, d.data().len());
    (id(&res.x_objects), id(&res.fonts), id(&res.patterns))
}

fn dict_identity(d: &Dict<'_>) -> (usize, usize) {
    (d.data().as_ptr() as usize, d.data().len())
}

#[derive(Debug, Clone)]
struct FormSummary {
    ops: usize,
    decoded_bytes: usize,
    subtree_height: usize,
    violations: Vec<PreflightViolation>,
}

#[derive(Debug, Clone)]
struct ImageSummary {
    decoded_bytes: usize,
    subtree_height: usize,
    violations: Vec<PreflightViolation>,
}

#[derive(Debug, Clone)]
struct Type3Summary {
    max_charproc_ops: usize,
    max_charproc_bytes: usize,
    max_subtree_height: usize,
    violations: Vec<PreflightViolation>,
}

struct PreflightCtx<'c> {
    limits: Limits,
    cancel: Option<&'c AtomicBool>,
    report: PreflightReport,
    active_forms: HashSet<ObjectIdentifier>,
    form_memo: HashMap<(ObjectIdentifier, ResourcesKey), FormSummary>,
    active_images: HashSet<ObjectIdentifier>,
    image_memo: HashMap<ObjectIdentifier, ImageSummary>,
    type3_memo: HashMap<(usize, usize), Type3Summary>,
    checked_fonts: HashSet<(usize, usize)>,
    checked_streams: HashMap<ObjectIdentifier, (usize, Option<PreflightViolation>)>,
    active_functions: HashSet<(usize, usize)>,
}

impl<'c> PreflightCtx<'c> {
    fn check_cancel(&self) -> Result<()> {
        if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    fn remaining_total_bytes(&self) -> usize {
        self.limits
            .max_total_decompressed_bytes
            .saturating_sub(self.report.total_decoded_bytes)
    }

    /// Charge `bytes` decoded for a stream invocation against the page's cumulative decode budget.
    fn charge_decoded_bytes(&mut self, bytes: usize) -> bool {
        self.report.total_decoded_bytes =
            self.report.total_decoded_bytes.saturating_add(bytes);
        if self.report.total_decoded_bytes > self.limits.max_total_decompressed_bytes {
            self.report.record(PreflightViolation::DecodeBudget);
            return false;
        }
        true
    }

    /// Verify an auxiliary non-content stream (ICC profile, Indexed lookup, Shading, Function,
    /// FontFile, ToUnicode, CMap, JBIG2Globals) once per indirect object and charge its size.
    fn verify_aux_stream(&mut self, stream: &Stream<'_>) -> Result<()> {
        self.check_cancel()?;
        let id = stream.obj_id();
        if id.obj_number != 0 {
            if let Some(&(decoded_len, violation)) = self.checked_streams.get(&id) {
                if let Some(v) = violation {
                    self.report.record(v);
                }
                self.charge_decoded_bytes(decoded_len);
                return Ok(());
            }
        }
        let res = decode_stream_bounded(
            stream,
            self.limits,
            self.remaining_total_bytes(),
            self.cancel,
            false,
        );
        match res {
            Ok((_, decoded_len)) => {
                if id.obj_number != 0 {
                    self.checked_streams.insert(id, (decoded_len, None));
                }
                self.charge_decoded_bytes(decoded_len);
            }
            Err(StreamDecodeErr::Cancelled) => return Err(Error::Cancelled),
            Err(StreamDecodeErr::ImageTooLarge) => {
                if id.obj_number != 0 {
                    self.checked_streams
                        .insert(id, (0, Some(PreflightViolation::ImageTooLarge)));
                }
                self.report.record(PreflightViolation::ImageTooLarge);
            }
            Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
                if id.obj_number != 0 {
                    self.checked_streams
                        .insert(id, (0, Some(PreflightViolation::DecodeBudget)));
                }
                self.report.record(PreflightViolation::DecodeBudget);
            }
        }
        Ok(())
    }
}

/// Inspect a PDF page's reachable content streams and resources under `limits`, enforcing
/// bounded streaming decompression, operator counts (including Form XObject & Type3 glyph
/// invocations), recursion depth (with cycle detection and subtree-height memoization), and
/// image pixel caps (including real JPX/JBIG2 header dimensions).
#[tracing::instrument(level = "debug", skip(page, cancel))]
pub fn preflight_page(
    page: &Page<'_>,
    limits: Limits,
    cancel: Option<&AtomicBool>,
) -> Result<PreflightReport> {
    let limits = limits.clamped();
    let mut ctx = PreflightCtx {
        limits,
        cancel,
        report: PreflightReport::default(),
        active_forms: HashSet::new(),
        form_memo: HashMap::new(),
        active_images: HashSet::new(),
        image_memo: HashMap::new(),
        type3_memo: HashMap::new(),
        checked_fonts: HashSet::new(),
        checked_streams: HashMap::new(),
        active_functions: HashSet::new(),
    };
    ctx.check_cancel()?;

    // 1. Decode `/Contents` (single stream OR array of streams) through our strictly bounded
    //    hayro-parity streaming decoder BEFORE `hayro` ever calls `page.page_stream()`.
    let page_bytes = decode_page_contents(page, &mut ctx)?;

    // 2. Inspect page operators using `page.resources()` (resolves inherited `/Resources`).
    let resources = page.resources();
    if !page_bytes.is_empty() {
        let _ = inspect_content_bytes(&page_bytes, resources, 0, &mut ctx)?;
    }

    // 3. Inspect visible annotation appearance streams (`/Annots` -> `/AP` -> `/N`).
    inspect_page_annotations(page, resources, &mut ctx)?;

    Ok(ctx.report)
}

fn decode_page_contents(page: &Page<'_>, ctx: &mut PreflightCtx<'_>) -> Result<Vec<u8>> {
    let raw = page.raw();
    if let Some(stream) = raw.get::<Stream<'_>>(b"Contents") {
        match decode_stream_bounded(
            &stream,
            ctx.limits,
            ctx.remaining_total_bytes(),
            ctx.cancel,
            true,
        ) {
            Ok((Some(bytes), decoded_len)) => {
                if !ctx.charge_decoded_bytes(decoded_len) {
                    return Ok(Vec::new());
                }
                return Ok(bytes);
            }
            Ok((None, decoded_len)) => {
                ctx.charge_decoded_bytes(decoded_len);
                return Ok(Vec::new());
            }
            Err(StreamDecodeErr::Cancelled) => return Err(Error::Cancelled),
            Err(StreamDecodeErr::ImageTooLarge) => {
                ctx.report.record(PreflightViolation::ImageTooLarge);
                return Ok(Vec::new());
            }
            Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
                ctx.report.record(PreflightViolation::DecodeBudget);
                return Ok(Vec::new());
            }
        }
    }

    let Some(array) = raw.get::<Array<'_>>(b"Contents") else {
        return Ok(Vec::new());
    };

    let mut combined = Vec::new();
    let mut combined_raw_len = 0usize;
    for stream in array.filter_iter::<Stream<'_>>() {
        ctx.check_cancel()?;
        let raw_len = stream.raw_data().len();
        combined_raw_len = combined_raw_len.saturating_add(raw_len);
        let remaining_page = ctx.limits.max_stream_bytes.saturating_sub(combined.len());
        let cap = remaining_page.min(ctx.remaining_total_bytes());
        match decode_stream_bounded(&stream, ctx.limits, cap, ctx.cancel, true) {
            Ok((Some(bytes), decoded_len)) => {
                if !ctx.charge_decoded_bytes(decoded_len) {
                    return Ok(Vec::new());
                }
                if combined.len().saturating_add(bytes.len()).saturating_add(1)
                    > ctx.limits.max_stream_bytes
                {
                    ctx.report.record(PreflightViolation::DecodeBudget);
                    return Ok(Vec::new());
                }
                combined.extend_from_slice(&bytes);
                combined.push(b' ');
            }
            Ok((None, decoded_len)) => {
                if !ctx.charge_decoded_bytes(decoded_len) {
                    return Ok(Vec::new());
                }
            }
            Err(StreamDecodeErr::Cancelled) => return Err(Error::Cancelled),
            Err(StreamDecodeErr::ImageTooLarge) => {
                ctx.report.record(PreflightViolation::ImageTooLarge);
                return Ok(Vec::new());
            }
            Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
                ctx.report.record(PreflightViolation::DecodeBudget);
                return Ok(Vec::new());
            }
        }
    }

    // Enforce combined expansion ratio across multi-stream `/Contents`.
    let raw_denom = combined_raw_len.max(1);
    if combined.len() > EXPANSION_RATIO_FLOOR_BYTES
        && combined.len() > raw_denom.saturating_mul(ctx.limits.max_stream_expansion_ratio)
    {
        ctx.report.record(PreflightViolation::DecodeBudget);
        return Ok(Vec::new());
    }

    Ok(combined)
}

fn inspect_page_annotations<'a>(
    page: &Page<'a>,
    resources: &Resources<'a>,
    ctx: &mut PreflightCtx<'_>,
) -> Result<()> {
    const ANNOTATION_HIDDEN: u32 = 1 << 1;
    const ANNOTATION_NO_VIEW: u32 = 1 << 5;

    let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
        return Ok(());
    };
    let mut count = 0usize;
    for annot in annots.filter_iter::<Dict<'_>>() {
        ctx.check_cancel()?;
        count += 1;
        if count > ctx.limits.max_page_annotations {
            // Blocking violation: do not silently stop inspecting while Hayro renders the rest.
            ctx.report.record(PreflightViolation::OpBudget);
            return Ok(());
        }
        let flags = annot.get::<u32>(b"F").unwrap_or(0);
        if flags & (ANNOTATION_HIDDEN | ANNOTATION_NO_VIEW) != 0 {
            continue;
        }
        let ap_stream = annot.get::<Dict<'_>>(b"AP").and_then(|ap| {
            match ap.get::<Object<'_>>(b"N")? {
                Object::Stream(s) => Some(s),
                Object::Dict(states) => annot
                    .get::<Name<'_>>(b"AS")
                    .and_then(|st| states.get::<Stream<'_>>(st))
                    .or_else(|| states.get::<Stream<'_>>(b"Off")),
                _ => None,
            }
        });
        if let Some(stream) = ap_stream {
            let _ = inspect_form_stream(&stream, resources, 1, ctx)?;
        }
    }
    Ok(())
}

/// Inspect a content stream's operators, returning `(ops_in_this_stream_and_children, decoded_bytes, max_subtree_height)`.
fn inspect_content_bytes<'a>(
    bytes: &[u8],
    resources: &Resources<'a>,
    depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize, usize)> {
    let mut ops_here = 0usize;
    let mut bytes_here = 0usize;
    let mut max_child_height = 0usize;
    let mut active_type3: Option<Type3Summary> = None;
    let mut font_stack: Vec<Option<Type3Summary>> = Vec::new();
    let mut iter = TypedIter::new(bytes);

    while let Some(op) = iter.next() {
        ops_here = ops_here.saturating_add(1);
        ctx.report.total_ops = ctx.report.total_ops.saturating_add(1);
        if ctx.report.total_ops.is_multiple_of(1024) {
            ctx.check_cancel()?;
        }
        if ctx.report.total_ops > ctx.limits.max_ops_per_page {
            ctx.report.record(PreflightViolation::OpBudget);
            return Ok((ops_here, bytes_here, max_child_height));
        }

        match op {
            TypedInstruction::SaveState(_) => {
                if font_stack.len() < ctx.limits.max_depth {
                    font_stack.push(active_type3.clone());
                }
            }
            TypedInstruction::RestoreState(_) => {
                if let Some(prev) = font_stack.pop() {
                    active_type3 = prev;
                }
            }
            TypedInstruction::XObject(x) => {
                if let Some(x_ref) = resources.x_objects.get_ref(x.0.as_ref()) {
                    let x_id: ObjectIdentifier = x_ref.into();
                    if ctx.active_forms.contains(&x_id) || ctx.active_images.contains(&x_id) {
                        ctx.report.record(PreflightViolation::XObjectDepth);
                        continue;
                    }
                }
                if let Some(stream) = resources.get_x_object(x.0) {
                    let subtype = stream.dict().get::<Name<'_>>(b"Subtype");
                    match subtype.as_ref().map(|n| n.as_str()) {
                        Some("Image") => {
                            let (img_bytes, img_height) =
                                inspect_image_stream(&stream, depth + 1, ctx)?;
                            bytes_here = bytes_here.saturating_add(img_bytes);
                            max_child_height = max_child_height.max(img_height + 1);
                        }
                        Some("Form") => {
                            let (child_ops, child_bytes, child_height) =
                                inspect_form_stream(&stream, resources, depth + 1, ctx)?;
                            ops_here = ops_here.saturating_add(child_ops);
                            bytes_here = bytes_here.saturating_add(child_bytes);
                            max_child_height = max_child_height.max(child_height + 1);
                            if ctx.report.total_ops > ctx.limits.max_ops_per_page
                                || ctx.report.total_decoded_bytes
                                    > ctx.limits.max_total_decompressed_bytes
                            {
                                return Ok((ops_here, bytes_here, max_child_height));
                            }
                        }
                        _ => {}
                    }
                }
            }
            TypedInstruction::InlineImage(inline) => {
                let img_bytes = inspect_inline_image(inline.0, resources, depth + 1, ctx)?;
                bytes_here = bytes_here.saturating_add(img_bytes);
            }
            TypedInstruction::SetGraphicsState(gs) => {
                if let Some(gs_dict) = resources.get_ext_g_state(gs.0) {
                    // 1. Soft mask group (`/SMask /G`) and its optional `/TR` transfer function.
                    if let Some(smask_dict) = gs_dict.get::<Dict<'_>>(b"SMask") {
                        if let Some(group_stream) = smask_dict.get::<Stream<'_>>(b"G") {
                            let (child_ops, child_bytes, child_height) =
                                inspect_form_stream(&group_stream, resources, depth + 1, ctx)?;
                            ops_here = ops_here.saturating_add(child_ops);
                            bytes_here = bytes_here.saturating_add(child_bytes);
                            max_child_height = max_child_height.max(child_height + 1);
                        }
                        if let Some(tr_obj) = smask_dict.get::<Object<'_>>(b"TR") {
                            inspect_function_or_array(&tr_obj, 0, ctx)?;
                        }
                    }
                    // 2. Transfer / black-generation / undercolor-removal functions.
                    for fn_key in [b"TR".as_slice(), b"TR2", b"BG", b"BG2", b"UCR", b"UCR2"] {
                        if let Some(fn_obj) = gs_dict.get::<Object<'_>>(fn_key) {
                            inspect_function_or_array(&fn_obj, 0, ctx)?;
                        }
                    }
                    // 3. `/ExtGState /Font [font_dict size]` font selection (including Type3).
                    if let Some(font_arr) = gs_dict.get::<Array<'_>>(b"Font") {
                        if let Some(font_dict) = font_arr.iter::<Object<'_>>().next().and_then(|o| o.into_dict()) {
                            active_type3 =
                                inspect_font_dict(&font_dict, resources, depth + 1, ctx)?;
                        }
                    }
                }
            }
            TypedInstruction::ColorSpaceStroke(cs) => {
                if let Some(cs_obj) = resources.get_color_space(cs.0) {
                    inspect_color_space(&cs_obj, 0, ctx)?;
                }
            }
            TypedInstruction::ColorSpaceNonStroke(cs) => {
                if let Some(cs_obj) = resources.get_color_space(cs.0) {
                    inspect_color_space(&cs_obj, 0, ctx)?;
                }
            }
            TypedInstruction::NonStrokeColorNamed(n) => {
                if let Some(pat_name) = n.1 {
                    let (child_ops, child_bytes, child_height) =
                        inspect_pattern(pat_name, resources, depth + 1, ctx)?;
                    ops_here = ops_here.saturating_add(child_ops);
                    bytes_here = bytes_here.saturating_add(child_bytes);
                    if child_height > 0 {
                        max_child_height = max_child_height.max(child_height);
                    }
                }
            }
            TypedInstruction::StrokeColorNamed(n) => {
                if let Some(pat_name) = n.1 {
                    let (child_ops, child_bytes, child_height) =
                        inspect_pattern(pat_name, resources, depth + 1, ctx)?;
                    ops_here = ops_here.saturating_add(child_ops);
                    bytes_here = bytes_here.saturating_add(child_bytes);
                    if child_height > 0 {
                        max_child_height = max_child_height.max(child_height);
                    }
                }
            }
            TypedInstruction::Shading(s) => {
                if let Some(sh_obj) = resources.get_shading(s.0) {
                    inspect_shading_object(&sh_obj, ctx)?;
                }
            }
            TypedInstruction::TextFont(tf) => {
                if let Some(font_dict) = resources.get_font(tf.0) {
                    active_type3 = inspect_font_dict(&font_dict, resources, depth + 1, ctx)?;
                } else {
                    active_type3 = None;
                }
            }
            TypedInstruction::ShowText(s) => {
                if let Some(ref t3) = active_type3 {
                    charge_type3_glyphs(
                        s.0.as_bytes().len(),
                        t3,
                        depth,
                        &mut ops_here,
                        &mut bytes_here,
                        &mut max_child_height,
                        ctx,
                    );
                }
            }
            TypedInstruction::ShowTexts(s) => {
                if let Some(ref t3) = active_type3 {
                    let mut glyph_count = 0usize;
                    for obj in s.0.iter::<Object<'_>>() {
                        if let Object::String(st) = obj {
                            glyph_count = glyph_count.saturating_add(st.as_bytes().len());
                        }
                    }
                    charge_type3_glyphs(
                        glyph_count,
                        t3,
                        depth,
                        &mut ops_here,
                        &mut bytes_here,
                        &mut max_child_height,
                        ctx,
                    );
                }
            }
            TypedInstruction::NextLineAndShowText(n) => {
                if let Some(ref t3) = active_type3 {
                    charge_type3_glyphs(
                        n.0.as_bytes().len(),
                        t3,
                        depth,
                        &mut ops_here,
                        &mut bytes_here,
                        &mut max_child_height,
                        ctx,
                    );
                }
            }
            TypedInstruction::ShowTextWithParameters(t) => {
                if let Some(ref t3) = active_type3 {
                    charge_type3_glyphs(
                        t.2.as_bytes().len(),
                        t3,
                        depth,
                        &mut ops_here,
                        &mut bytes_here,
                        &mut max_child_height,
                        ctx,
                    );
                }
            }
            _ => {}
        }

        if ctx.report.total_ops > ctx.limits.max_ops_per_page
            || ctx.report.total_decoded_bytes > ctx.limits.max_total_decompressed_bytes
        {
            return Ok((ops_here, bytes_here, max_child_height));
        }
    }

    Ok((ops_here, bytes_here, max_child_height))
}

fn charge_type3_glyphs(
    glyph_count: usize,
    t3: &Type3Summary,
    depth: usize,
    ops_here: &mut usize,
    bytes_here: &mut usize,
    max_child_height: &mut usize,
    ctx: &mut PreflightCtx<'_>,
) {
    if glyph_count == 0 {
        return;
    }
    for &v in &t3.violations {
        ctx.report.record(v);
    }
    let child_h = t3.max_subtree_height.saturating_add(1);
    *max_child_height = (*max_child_height).max(child_h);
    if depth.saturating_add(child_h) > ctx.limits.max_xobject_depth {
        ctx.report.record(PreflightViolation::XObjectDepth);
    }
    let op_cost = glyph_count.saturating_mul(t3.max_charproc_ops);
    let byte_cost = glyph_count.saturating_mul(t3.max_charproc_bytes);
    *ops_here = ops_here.saturating_add(op_cost);
    *bytes_here = bytes_here.saturating_add(byte_cost);
    ctx.report.total_ops = ctx.report.total_ops.saturating_add(op_cost);
    if ctx.report.total_ops > ctx.limits.max_ops_per_page {
        ctx.report.record(PreflightViolation::OpBudget);
    }
    ctx.charge_decoded_bytes(byte_cost);
}

fn inspect_color_space(cs: &Object<'_>, depth: usize, ctx: &mut PreflightCtx<'_>) -> Result<()> {
    ctx.check_cancel()?;
    if depth >= ctx.limits.max_depth {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok(());
    }
    let Object::Array(arr) = cs else {
        return Ok(());
    };
    let items: Vec<Object<'_>> = arr.iter::<Object<'_>>().collect();
    let Some(Object::Name(kind)) = items.first() else {
        return Ok(());
    };
    match kind.as_str() {
        "ICCBased" => {
            if let Some(Object::Stream(icc)) = items.get(1) {
                ctx.verify_aux_stream(icc)?;
                if let Some(alt) = icc.dict().get::<Object<'_>>(b"Alternate") {
                    inspect_color_space(&alt, depth + 1, ctx)?;
                }
            }
        }
        "Indexed" | "I" => {
            if let Some(base) = items.get(1) {
                inspect_color_space(base, depth + 1, ctx)?;
            }
            if let Some(Object::Stream(lookup)) = items.get(3) {
                ctx.verify_aux_stream(lookup)?;
            }
        }
        "Separation" | "DeviceN" => {
            if let Some(alt) = items.get(2) {
                inspect_color_space(alt, depth + 1, ctx)?;
            }
            if let Some(tint_fn) = items.get(3) {
                inspect_function_or_array(tint_fn, depth + 1, ctx)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn inspect_shading_object(obj: &Object<'_>, ctx: &mut PreflightCtx<'_>) -> Result<()> {
    ctx.check_cancel()?;
    match obj {
        Object::Stream(stream) => {
            ctx.verify_aux_stream(stream)?;
            let dict = stream.dict();
            if let Some(cs) = dict.get::<Object<'_>>(b"ColorSpace") {
                inspect_color_space(&cs, 0, ctx)?;
            }
            if let Some(f) = dict.get::<Object<'_>>(b"Function") {
                inspect_function_or_array(&f, 0, ctx)?;
            }
        }
        Object::Dict(dict) => {
            if let Some(cs) = dict.get::<Object<'_>>(b"ColorSpace") {
                inspect_color_space(&cs, 0, ctx)?;
            }
            if let Some(f) = dict.get::<Object<'_>>(b"Function") {
                inspect_function_or_array(&f, 0, ctx)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn inspect_function_or_array(obj: &Object<'_>, depth: usize, ctx: &mut PreflightCtx<'_>) -> Result<()> {
    ctx.check_cancel()?;
    if depth >= ctx.limits.max_depth {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok(());
    }
    match obj {
        Object::Stream(stream) => {
            // Type 0 (sampled) or Type 4 (PostScript calculator) function stream.
            ctx.verify_aux_stream(stream)?;
        }
        Object::Dict(dict) => {
            let key = dict_identity(dict);
            if !ctx.active_functions.insert(key) {
                ctx.report.record(PreflightViolation::XObjectDepth);
                return Ok(());
            }
            // Type 3 (stitching) function holds `/Functions` array of sub-functions.
            if let Some(subs) = dict.get::<Array<'_>>(b"Functions") {
                for sub in subs.iter::<Object<'_>>() {
                    inspect_function_or_array(&sub, depth + 1, ctx)?;
                }
            }
            ctx.active_functions.remove(&key);
        }
        Object::Array(arr) => {
            for item in arr.iter::<Object<'_>>() {
                inspect_function_or_array(&item, depth + 1, ctx)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn inspect_font_dict<'a>(
    font_dict: &Dict<'a>,
    parent_resources: &Resources<'a>,
    next_depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<Option<Type3Summary>> {
    ctx.check_cancel()?;
    let key = dict_identity(font_dict);

    // 1. Inspect embedded font programs, `/ToUnicode`, `/Encoding` CMap, and `/DescendantFonts` once.
    if ctx.checked_fonts.insert(key) {
        if let Some(to_uni) = font_dict.get::<Stream<'_>>(b"ToUnicode") {
            ctx.verify_aux_stream(&to_uni)?;
        }
        if let Some(enc) = font_dict.get::<Stream<'_>>(b"Encoding") {
            ctx.verify_aux_stream(&enc)?;
        }
        if let Some(desc) = font_dict.get::<Dict<'_>>(b"FontDescriptor") {
            for prog_key in [
                b"FontFile".as_slice(),
                b"FontFile2",
                b"FontFile3",
                b"CIDSet",
            ] {
                if let Some(prog) = desc.get::<Stream<'_>>(prog_key) {
                    ctx.verify_aux_stream(&prog)?;
                }
            }
        }
        if let Some(descendants) = font_dict.get::<Array<'_>>(b"DescendantFonts") {
            for d in descendants.filter_iter::<Dict<'_>>() {
                let _ = inspect_font_dict(&d, parent_resources, next_depth, ctx)?;
            }
        }
    }

    // 2. For Type3 fonts, build/return a `Type3Summary` so every glyph shown in `Tj`/`TJ`
    //    is charged against `max_ops_per_page`, `max_total_decompressed_bytes`, and `max_xobject_depth`.
    if font_dict
        .get::<Name<'_>>(b"Subtype")
        .is_some_and(|s| s.as_str() == "Type3")
    {
        if let Some(summary) = ctx.type3_memo.get(&key).cloned() {
            return Ok(Some(summary));
        }
        let summary = inspect_type3_font(font_dict, parent_resources, next_depth, ctx)?;
        ctx.type3_memo.insert(key, summary.clone());
        return Ok(Some(summary));
    }

    Ok(None)
}

fn inspect_pattern<'a>(
    pat_name: &Name<'_>,
    resources: &Resources<'a>,
    next_depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize, usize)> {
    match resources.get_pattern(pat_name) {
        Some(Object::Stream(pat_stream)) => {
            let (ops, bytes, h) = inspect_form_stream(&pat_stream, resources, next_depth, ctx)?;
            Ok((ops, bytes, h + 1))
        }
        Some(Object::Dict(pat_dict)) => {
            // Shading pattern (`/PatternType 2`) referencing a `/Shading` stream/dict.
            if let Some(sh) = pat_dict.get::<Object<'_>>(b"Shading") {
                inspect_shading_object(&sh, ctx)?;
            }
            Ok((0, 0, 0))
        }
        _ => Ok((0, 0, 0)),
    }
}

fn inspect_type3_font<'a>(
    font_dict: &Dict<'a>,
    parent_resources: &Resources<'a>,
    next_depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<Type3Summary> {
    let mut summary = Type3Summary {
        max_charproc_ops: 0,
        max_charproc_bytes: 0,
        max_subtree_height: 0,
        violations: Vec::new(),
    };
    let Some(char_procs) = font_dict.get::<Dict<'a>>(b"CharProcs") else {
        return Ok(summary);
    };
    let own_res = font_dict.get::<Dict<'a>>(b"Resources").map(Resources::new);
    let effective_res = own_res.as_ref().unwrap_or(parent_resources);
    let violations_before = ctx.report.violations.len();

    for (name, _) in char_procs.entries() {
        ctx.check_cancel()?;
        if ctx.report.total_ops > ctx.limits.max_ops_per_page {
            break;
        }
        if let Some(glyph_stream) = char_procs.get::<Stream<'a>>(name.as_ref()) {
            let (ops, bytes, h) =
                inspect_form_stream(&glyph_stream, effective_res, next_depth, ctx)?;
            summary.max_charproc_ops = summary.max_charproc_ops.max(ops);
            summary.max_charproc_bytes = summary.max_charproc_bytes.max(bytes);
            summary.max_subtree_height = summary.max_subtree_height.max(h);
        }
    }
    summary.violations = ctx.report.violations[violations_before..].to_vec();
    Ok(summary)
}

/// Inspect a Form XObject, Tiling Pattern, SMask group, or Type3 glyph stream at `depth` (>= 1).
/// Uses an active-set cycle guard AND unconditional `(obj_id, resources_key)` memoization so:
/// - Cycles are flagged immediately as `XObjectDepth`.
/// - Revisiting a memoized Form at a deeper call path checks `depth + summary.subtree_height > max_xobject_depth`.
/// - Calling a Form N times charges BOTH `summary.ops` AND `summary.decoded_bytes` per invocation.
fn inspect_form_stream<'a>(
    stream: &Stream<'a>,
    parent_resources: &Resources<'a>,
    depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize, usize)> {
    ctx.check_cancel()?;
    if depth > ctx.limits.max_xobject_depth {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok((0, 0, 0));
    }

    let id = stream.obj_id();
    let is_indirect = id.obj_number != 0;
    if is_indirect && !ctx.active_forms.insert(id) {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok((0, 0, 0));
    }

    let dict = stream.dict();
    let own_res = dict.get::<Dict<'a>>(b"Resources").map(Resources::new);
    let effective_res = own_res.as_ref().unwrap_or(parent_resources);
    let memo_key = is_indirect.then(|| (id, resources_key(effective_res)));

    if let Some(key) = memo_key {
        if let Some(summary) = ctx.form_memo.get(&key).cloned() {
            if is_indirect {
                ctx.active_forms.remove(&id);
            }
            for v in summary.violations {
                ctx.report.record(v);
            }
            if depth.saturating_add(summary.subtree_height) > ctx.limits.max_xobject_depth {
                ctx.report.record(PreflightViolation::XObjectDepth);
            }
            ctx.report.total_ops = ctx.report.total_ops.saturating_add(summary.ops);
            if ctx.report.total_ops > ctx.limits.max_ops_per_page {
                ctx.report.record(PreflightViolation::OpBudget);
            }
            ctx.charge_decoded_bytes(summary.decoded_bytes);
            return Ok((summary.ops, summary.decoded_bytes, summary.subtree_height));
        }
    }

    let violations_before = ctx.report.violations.len();
    let (decoded, self_decoded_len) = match decode_stream_bounded(
        stream,
        ctx.limits,
        ctx.remaining_total_bytes(),
        ctx.cancel,
        true,
    ) {
        Ok((Some(bytes), decoded_len)) => {
            if !ctx.charge_decoded_bytes(decoded_len) {
                if is_indirect {
                    ctx.active_forms.remove(&id);
                }
                return Ok((0, decoded_len, 0));
            }
            (bytes, decoded_len)
        }
        Ok((None, decoded_len)) => {
            ctx.charge_decoded_bytes(decoded_len);
            (Vec::new(), decoded_len)
        }
        Err(StreamDecodeErr::Cancelled) => {
            if is_indirect {
                ctx.active_forms.remove(&id);
            }
            return Err(Error::Cancelled);
        }
        Err(StreamDecodeErr::ImageTooLarge) => {
            ctx.report.record(PreflightViolation::ImageTooLarge);
            if is_indirect {
                ctx.active_forms.remove(&id);
            }
            return Ok((0, 0, 0));
        }
        Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
            ctx.report.record(PreflightViolation::DecodeBudget);
            if is_indirect {
                ctx.active_forms.remove(&id);
            }
            return Ok((0, 0, 0));
        }
    };

    let (ops, child_bytes, subtree_height) =
        inspect_content_bytes(&decoded, effective_res, depth, ctx)?;
    let total_bytes = self_decoded_len.saturating_add(child_bytes);

    if is_indirect {
        ctx.active_forms.remove(&id);
    }

    if let Some(key) = memo_key {
        if ctx.report.total_ops <= ctx.limits.max_ops_per_page
            && ctx.report.total_decoded_bytes <= ctx.limits.max_total_decompressed_bytes
        {
            let new_violations = ctx.report.violations[violations_before..].to_vec();
            ctx.form_memo.insert(
                key,
                FormSummary {
                    ops,
                    decoded_bytes: total_bytes,
                    subtree_height,
                    violations: new_violations,
                },
            );
        }
    }

    Ok((ops, total_bytes, subtree_height))
}

/// Inspect an Image XObject and its `/SMask` / `/Mask` image chains with active-set cycle
/// detection, depth enforcement, subtree-height memoization, `/ColorSpace`, and `/JBIG2Globals`.
fn inspect_image_stream(
    stream: &Stream<'_>,
    depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize)> {
    ctx.check_cancel()?;
    if depth > ctx.limits.max_xobject_depth {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok((0, 0));
    }

    let id = stream.obj_id();
    let is_indirect = id.obj_number != 0;
    if is_indirect && !ctx.active_images.insert(id) {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok((0, 0));
    }

    if is_indirect {
        if let Some(summary) = ctx.image_memo.get(&id).cloned() {
            ctx.active_images.remove(&id);
            for v in summary.violations {
                ctx.report.record(v);
            }
            if depth.saturating_add(summary.subtree_height) > ctx.limits.max_xobject_depth {
                ctx.report.record(PreflightViolation::XObjectDepth);
            }
            ctx.charge_decoded_bytes(summary.decoded_bytes);
            return Ok((summary.decoded_bytes, summary.subtree_height));
        }
    }

    let violations_before = ctx.report.violations.len();
    let dict = stream.dict();
    let iw = dict.get::<i64>(b"Width").unwrap_or(0).max(0) as u64;
    let ih = dict.get::<i64>(b"Height").unwrap_or(0).max(0) as u64;
    if iw.saturating_mul(ih) > ctx.limits.max_image_pixels as u64 {
        ctx.report.record(PreflightViolation::ImageTooLarge);
        if is_indirect {
            ctx.active_images.remove(&id);
            ctx.image_memo.insert(
                id,
                ImageSummary {
                    decoded_bytes: 0,
                    subtree_height: 0,
                    violations: vec![PreflightViolation::ImageTooLarge],
                },
            );
        }
        return Ok((0, 0));
    }

    // Inspect image `/ColorSpace` (ICC profile, Indexed lookup stream, etc.).
    if let Some(cs) = dict.get::<Object<'_>>(b"ColorSpace") {
        inspect_color_space(&cs, 0, ctx)?;
    }

    // Verify stream decompression budgets + JPX/JBIG2 real header dimensions + JBIG2Globals.
    let self_bytes = match decode_stream_bounded(
        stream,
        ctx.limits,
        ctx.remaining_total_bytes(),
        ctx.cancel,
        false,
    ) {
        Ok((_, decoded_len)) => {
            ctx.charge_decoded_bytes(decoded_len);
            decoded_len
        }
        Err(StreamDecodeErr::Cancelled) => {
            if is_indirect {
                ctx.active_images.remove(&id);
            }
            return Err(Error::Cancelled);
        }
        Err(StreamDecodeErr::ImageTooLarge) => {
            ctx.report.record(PreflightViolation::ImageTooLarge);
            0
        }
        Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
            ctx.report.record(PreflightViolation::DecodeBudget);
            0
        }
    };

    // Inspect optional soft mask (`/SMask`) and explicit image mask (`/Mask`) streams with depth+1.
    // Check `get_ref` against `active_images` BEFORE resolving via `dict.get::<Stream>` because
    // `hayro-syntax`'s `IndirectObject::read` silently returns `None` on indirect parent-chain cycles.
    let mut child_bytes = 0usize;
    let mut max_child_height = 0usize;
    for mask_key in [b"SMask".as_slice(), b"Mask"] {
        if let Some(mask_ref) = dict.get_ref(mask_key) {
            let mask_id: ObjectIdentifier = mask_ref.into();
            if ctx.active_images.contains(&mask_id) {
                ctx.report.record(PreflightViolation::XObjectDepth);
                continue;
            }
        }
        if let Some(mask_stream) = dict.get::<Stream<'_>>(mask_key) {
            let (mb, mh) = inspect_image_stream(&mask_stream, depth + 1, ctx)?;
            child_bytes = child_bytes.saturating_add(mb);
            max_child_height = max_child_height.max(mh + 1);
        }
    }

    let total_bytes = self_bytes.saturating_add(child_bytes);
    if is_indirect {
        ctx.active_images.remove(&id);
        let new_violations = ctx.report.violations[violations_before..].to_vec();
        ctx.image_memo.insert(
            id,
            ImageSummary {
                decoded_bytes: total_bytes,
                subtree_height: max_child_height,
                violations: new_violations,
            },
        );
    }
    Ok((total_bytes, max_child_height))
}

fn inspect_inline_image(
    stream: &Stream<'_>,
    resources: &Resources<'_>,
    _depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<usize> {
    ctx.check_cancel()?;
    let dict = stream.dict();
    let iw = dict
        .get::<i64>(b"W")
        .or_else(|| dict.get::<i64>(b"Width"))
        .unwrap_or(0)
        .max(0) as u64;
    let ih = dict
        .get::<i64>(b"H")
        .or_else(|| dict.get::<i64>(b"Height"))
        .unwrap_or(0)
        .max(0) as u64;
    if iw.saturating_mul(ih) > ctx.limits.max_image_pixels as u64 {
        ctx.report.record(PreflightViolation::ImageTooLarge);
        return Ok(0);
    }
    if let Some(cs_obj) = dict
        .get::<Object<'_>>(b"CS")
        .or_else(|| dict.get::<Object<'_>>(b"ColorSpace"))
    {
        if let Object::Name(ref n) = cs_obj {
            if let Some(resolved) = resources.get_color_space(n) {
                inspect_color_space(&resolved, 0, ctx)?;
            }
        } else {
            inspect_color_space(&cs_obj, 0, ctx)?;
        }
    }
    match decode_stream_bounded(
        stream,
        ctx.limits,
        ctx.remaining_total_bytes(),
        ctx.cancel,
        false,
    ) {
        Ok((_, decoded_len)) => {
            ctx.charge_decoded_bytes(decoded_len);
            Ok(decoded_len)
        }
        Err(StreamDecodeErr::Cancelled) => Err(Error::Cancelled),
        Err(StreamDecodeErr::ImageTooLarge) => {
            ctx.report.record(PreflightViolation::ImageTooLarge);
            Ok(0)
        }
        Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
            ctx.report.record(PreflightViolation::DecodeBudget);
            Ok(0)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamDecodeErr {
    BudgetExceeded,
    ImageTooLarge,
    Cancelled,
    Malformed,
}

fn filter_from_name(name: &Name<'_>) -> Option<Filter> {
    match name.as_ref() {
        b"ASCIIHexDecode" | b"AHx" => Some(Filter::AsciiHexDecode),
        b"ASCII85Decode" | b"A85" => Some(Filter::Ascii85Decode),
        b"LZWDecode" | b"LZW" => Some(Filter::LzwDecode),
        b"FlateDecode" | b"Fl" => Some(Filter::FlateDecode),
        b"RunLengthDecode" | b"RL" => Some(Filter::RunLengthDecode),
        b"CCITTFaxDecode" | b"CCF" => Some(Filter::CcittFaxDecode),
        b"JBIG2Decode" => Some(Filter::Jbig2Decode),
        b"DCTDecode" | b"DCT" => Some(Filter::DctDecode),
        b"JPXDecode" => Some(Filter::JpxDecode),
        b"Crypt" => Some(Filter::Crypt),
        _ => None,
    }
}

/// Extract `(Filter, DecodeParms)` pairs using the exact positional zip logic of
/// `hayro-syntax/src/object/stream.rs:59-107` (advancing `/DecodeParms` for every listed filter
/// entry, even unknown ones, before filtering out unknown names).
fn extract_filters_and_params<'a>(dict: &Dict<'a>) -> Vec<(Filter, Dict<'a>)> {
    let mut out = Vec::new();
    if let Some(filter) = dict
        .get::<Name<'_>>(b"F")
        .or_else(|| dict.get::<Name<'_>>(b"Filter"))
        .and_then(|n| filter_from_name(&n))
    {
        let params = dict
            .get::<Dict<'a>>(b"DP")
            .or_else(|| dict.get::<Dict<'a>>(b"DecodeParms"))
            .unwrap_or_default();
        out.push((filter, params));
    } else if let Some(filters) = dict
        .get::<Array<'a>>(b"F")
        .or_else(|| dict.get::<Array<'a>>(b"Filter"))
    {
        let mut params_iter = dict
            .get::<Array<'a>>(b"DP")
            .or_else(|| dict.get::<Array<'a>>(b"DecodeParms"))
            .map(|a| a.iter::<Object<'a>>());

        for name in filters.iter::<Name<'_>>() {
            let params = params_iter
                .as_mut()
                .and_then(|p| p.next())
                .and_then(|p| p.into_dict())
                .unwrap_or_default();
            if let Some(filter) = filter_from_name(&name) {
                out.push((filter, params));
            }
        }
    }
    out
}

fn decode_stream_bounded(
    stream: &Stream<'_>,
    limits: Limits,
    remaining_total: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    let raw = stream.raw_data();
    decode_raw_bytes_bounded(
        raw.as_ref(),
        stream.dict(),
        limits,
        remaining_total,
        cancel,
        keep_output,
    )
}

/// Strictly bounded streaming decoder with exact `hayro-syntax 0.10.0` filter parity.
///
/// Reusable both pre-open (raw XRef / ObjStm streams before `Pdf::new_with_password`) and
/// post-open (page streams, Form XObjects, images, fonts, ICC profiles, shadings, functions).
pub(crate) fn decode_raw_bytes_bounded(
    raw: &[u8],
    dict: &Dict<'_>,
    limits: Limits,
    remaining_total: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(StreamDecodeErr::Cancelled);
    }
    // External streams (`/F` as string or dict) are blocked and never decoded.
    if matches!(
        dict.get::<Object<'_>>(b"F"),
        Some(Object::String(_) | Object::Dict(_))
    ) {
        return Ok((keep_output.then(Vec::new), 0));
    }

    let raw_len = raw.len();
    let ratio_cap = raw_len
        .max(1)
        .saturating_mul(limits.max_stream_expansion_ratio)
        .max(EXPANSION_RATIO_FLOOR_BYTES);
    let hard_cap = limits.max_stream_bytes.min(remaining_total).min(ratio_cap);

    let filters_and_params = extract_filters_and_params(dict);
    let active: Vec<(Filter, Dict<'_>)> = filters_and_params
        .into_iter()
        .enumerate()
        .filter(|(i, (f, _))| !(*i == 0 && *f == Filter::Crypt))
        .map(|(_, fp)| fp)
        .collect();

    if active.is_empty() {
        if raw_len > hard_cap {
            return Err(StreamDecodeErr::BudgetExceeded);
        }
        return Ok((keep_output.then(|| raw.to_vec()), raw_len));
    }

    let mut current: Option<Vec<u8>> = None;
    for (idx, (filter, params)) in active.iter().enumerate() {
        let is_last = idx + 1 == active.len();
        let has_predictor = params.get::<u32>(b"Predictor").unwrap_or(1) != 1;
        let need_buf = keep_output || !is_last || has_predictor;
        let input: &[u8] = current.as_deref().unwrap_or(raw);

        match filter {
            Filter::FlateDecode => {
                let (buf, len) = inflate_hayro_parity(input, hard_cap, cancel, need_buf)?;
                let (buf, len) = if has_predictor {
                    let data = buf.ok_or(StreamDecodeErr::Malformed)?;
                    let unpredicted =
                        apply_predictor_bounded(data, params).ok_or(StreamDecodeErr::Malformed)?;
                    let l = unpredicted.len();
                    (if keep_output || !is_last { Some(unpredicted) } else { None }, l)
                } else {
                    (buf, len)
                };
                if is_last {
                    return Ok((if keep_output { buf } else { None }, len));
                }
                current = buf;
            }
            Filter::LzwDecode => {
                let early_change = params
                    .get::<u8>(b"EarlyChange")
                    .map(|v| v != 0)
                    .unwrap_or(true);
                let (buf, len) =
                    lzw_decode_bounded(input, early_change, hard_cap, cancel, need_buf)?;
                let (buf, len) = if has_predictor {
                    let data = buf.ok_or(StreamDecodeErr::Malformed)?;
                    let unpredicted =
                        apply_predictor_bounded(data, params).ok_or(StreamDecodeErr::Malformed)?;
                    let l = unpredicted.len();
                    (if keep_output || !is_last { Some(unpredicted) } else { None }, l)
                } else {
                    (buf, len)
                };
                if is_last {
                    return Ok((if keep_output { buf } else { None }, len));
                }
                current = buf;
            }
            Filter::RunLengthDecode => {
                let (buf, len) = rle_decode_bounded(input, hard_cap, cancel, need_buf)?;
                if is_last {
                    return Ok((if keep_output { buf } else { None }, len));
                }
                current = buf;
            }
            Filter::AsciiHexDecode => {
                let (buf, len) = ascii_hex_bounded(input, hard_cap, cancel, need_buf)?;
                if is_last {
                    return Ok((if keep_output { buf } else { None }, len));
                }
                current = buf;
            }
            Filter::Ascii85Decode => {
                let (buf, len) = ascii85_bounded(input, hard_cap, cancel, need_buf)?;
                if is_last {
                    return Ok((if keep_output { buf } else { None }, len));
                }
                current = buf;
            }
            Filter::JpxDecode => {
                if input.len() > hard_cap {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                let (w, h) =
                    parse_jpx_dimensions(input).ok_or(StreamDecodeErr::ImageTooLarge)?;
                if (w as u64).saturating_mul(h as u64) > limits.max_image_pixels as u64 {
                    return Err(StreamDecodeErr::ImageTooLarge);
                }
                return Ok((None, input.len()));
            }
            Filter::Jbig2Decode => {
                if input.len() > hard_cap {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                if let Some(globals) = params.get::<Stream<'_>>(b"JBIG2Globals") {
                    let g_raw = globals.raw_data();
                    let _ = decode_raw_bytes_bounded(
                        g_raw.as_ref(),
                        globals.dict(),
                        limits,
                        remaining_total.saturating_sub(input.len()),
                        cancel,
                        false,
                    )?;
                }
                let (w, h) =
                    parse_jbig2_dimensions(input).ok_or(StreamDecodeErr::ImageTooLarge)?;
                if (w as u64).saturating_mul(h as u64) > limits.max_image_pixels as u64 {
                    return Err(StreamDecodeErr::ImageTooLarge);
                }
                return Ok((None, input.len()));
            }
            Filter::DctDecode | Filter::CcittFaxDecode => {
                if input.len() > hard_cap {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                return Ok((None, input.len()));
            }
            Filter::Crypt => {}
        }
    }

    let len = current.as_ref().map(|v| v.len()).unwrap_or(raw_len);
    Ok((if keep_output { current } else { None }, len))
}

fn zlib_body(data: &[u8]) -> Option<&[u8]> {
    let [cmf, flg, body @ ..] = data else {
        return None;
    };
    ((cmf & 0x0f) == 0x08
        && (u16::from(*cmf) << 8 | u16::from(*flg)).is_multiple_of(31)
        && (flg & 0x20) == 0)
        .then_some(body)
}

/// Match `hayro-syntax/src/filter/lzw_flate.rs:7-11`: first attempt normal inflate; if that fails
/// with a non-Done status (e.g., back-reference before start of output), retry with a 32 KiB
/// zeroed prefix window while strictly enforcing `cap` on produced bytes.
fn inflate_hayro_parity(
    input: &[u8],
    cap: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    let data = zlib_body(input).unwrap_or(input);
    match inflate_bounded_once(data, false, cap, cancel, keep_output) {
        Ok(res) => Ok(res),
        Err(StreamDecodeErr::Malformed) => {
            inflate_bounded_once(data, true, cap, cancel, keep_output)
        }
        Err(err) => Err(err),
    }
}

fn inflate_bounded_once(
    mut data: &[u8],
    zero_window: bool,
    cap: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    let mut decompressor = Box::<DecompressorOxide>::default();

    if !keep_output && !zero_window {
        let mut ring = vec![0u8; WINDOW_SIZE];
        let mut out_pos = 0usize;
        let mut total = 0usize;
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(StreamDecodeErr::Cancelled);
            }
            let (status, consumed, produced) =
                decompress(&mut decompressor, data, &mut ring, out_pos, 0);
            total = total.saturating_add(produced);
            if total > cap {
                return Err(StreamDecodeErr::BudgetExceeded);
            }
            out_pos = (out_pos + produced) & (WINDOW_SIZE - 1);
            data = data.get(consumed..).unwrap_or_default();
            match status {
                TINFLStatus::HasMoreOutput => {
                    if consumed == 0 && produced == 0 {
                        return Err(StreamDecodeErr::Malformed);
                    }
                }
                TINFLStatus::Done | TINFLStatus::FailedCannotMakeProgress => {
                    return Ok((None, total));
                }
                _ => return Err(StreamDecodeErr::Malformed),
            }
        }
    }

    let start = if zero_window { WINDOW_SIZE } else { 0 };
    let max_buf = start.saturating_add(cap).saturating_add(1);
    let initial = start
        .saturating_add(data.len().clamp(512, WINDOW_SIZE))
        .min(max_buf)
        .max(start + 1);
    let mut out = vec![0u8; start];
    let mut written = start;

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StreamDecodeErr::Cancelled);
        }
        let next_len = if out.len() <= start {
            initial
        } else {
            out.len().saturating_mul(2).min(max_buf)
        };
        if next_len > out.len() {
            out.resize(next_len, 0);
        }
        let (status, consumed, produced) = decompress(
            &mut decompressor,
            data,
            &mut out,
            written,
            TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        );
        written = written.saturating_add(produced);
        let decoded_len = written.saturating_sub(start);
        data = data.get(consumed..).unwrap_or_default();
        if decoded_len > cap {
            return Err(StreamDecodeErr::BudgetExceeded);
        }
        match status {
            TINFLStatus::HasMoreOutput => {
                if out.len() >= max_buf {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                if consumed == 0 && produced == 0 {
                    return Err(StreamDecodeErr::Malformed);
                }
            }
            TINFLStatus::Done | TINFLStatus::FailedCannotMakeProgress => {
                out.truncate(written);
                if start > 0 {
                    out.drain(..start);
                }
                return Ok((if keep_output { Some(out) } else { None }, decoded_len));
            }
            _ => return Err(StreamDecodeErr::Malformed),
        }
    }
}

/// Apply PNG (10..=15) and TIFF (2) predictors matching `hayro-syntax/src/filter/predictor.rs`.
fn apply_predictor_bounded(data: Vec<u8>, params: &Dict<'_>) -> Option<Vec<u8>> {
    let predictor = params.get::<u32>(b"Predictor").unwrap_or(1);
    if predictor == 1 {
        return Some(data);
    }
    let colors = params.get::<usize>(b"Colors").unwrap_or(1);
    let bpc = params.get::<usize>(b"BitsPerComponent").unwrap_or(8);
    let columns = params.get::<usize>(b"Columns").unwrap_or(1);
    if !matches!(bpc, 1 | 2 | 4 | 8 | 16) {
        return None;
    }
    let bits_per_pixel = colors.checked_mul(bpc)?;
    let row_len = columns.checked_mul(bits_per_pixel)?.div_ceil(8);
    if row_len == 0 {
        return None;
    }
    match predictor {
        2 => Some(unpredict_tiff(data, colors, bpc, columns, row_len)),
        10..=15 => Some(unpredict_png(data, bits_per_pixel.div_ceil(8), row_len)),
        _ => None,
    }
}

fn unpredict_tiff(
    mut data: Vec<u8>,
    colors: usize,
    bpc: usize,
    columns: usize,
    row_len: usize,
) -> Vec<u8> {
    for row in data.chunks_mut(row_len) {
        match bpc {
            8 => unfilter_png_row(1, colors, &[], row),
            16 => {
                let dist = 2 * colors;
                if row.len() > dist {
                    for i in (dist..row.len() - 1).step_by(2) {
                        let left = u16::from_be_bytes([row[i - dist], row[i - dist + 1]]);
                        let val = u16::from_be_bytes([row[i], row[i + 1]]).wrapping_add(left);
                        row[i..i + 2].copy_from_slice(&val.to_be_bytes());
                    }
                }
            }
            _ => {
                let per_byte = 8 / bpc;
                let mask = (1u8 << bpc) - 1;
                let shift = |k: usize| 8 - bpc * (k % per_byte + 1);
                let num_comp = columns.saturating_mul(colors).min(row.len().saturating_mul(per_byte));
                for k in colors..num_comp {
                    let left = row[(k - colors) / per_byte] >> shift(k - colors);
                    let byte = &mut row[k / per_byte];
                    let val = (*byte >> shift(k)).wrapping_add(left) & mask;
                    *byte = (*byte & !(mask << shift(k))) | (val << shift(k));
                }
            }
        }
    }
    data
}

fn unpredict_png(mut data: Vec<u8>, bpp: usize, row_len: usize) -> Vec<u8> {
    let mut src = 0usize;
    let mut dst = 0usize;
    while src < data.len() {
        let filter = data[src];
        let len = row_len.min(data.len() - src - 1);
        data.copy_within(src + 1..src + 1 + len, dst);
        let (done, rest) = data.split_at_mut(dst);
        let prev = &done[done.len().saturating_sub(row_len)..];
        unfilter_png_row(filter, bpp, prev, &mut rest[..len]);
        src = src.saturating_add(row_len).saturating_add(1);
        dst += len;
    }
    data.truncate(dst);
    data
}

fn unfilter_png_row(filter: u8, bpp: usize, prev: &[u8], row: &mut [u8]) {
    let bpp = bpp.max(1);
    match filter {
        0 => {}
        1 => {
            for i in bpp..row.len() {
                row[i] = row[i].wrapping_add(row[i - bpp]);
            }
        }
        2 => {
            for (r, &p) in row.iter_mut().zip(prev.iter()) {
                *r = r.wrapping_add(p);
            }
        }
        3 => {
            for i in 0..row.len() {
                let a = if i >= bpp { row[i - bpp] as u16 } else { 0 };
                let b = prev.get(i).copied().unwrap_or(0) as u16;
                row[i] = row[i].wrapping_add(((a + b) / 2) as u8);
            }
        }
        4 => {
            for i in 0..row.len() {
                let a = if i >= bpp { row[i - bpp] } else { 0 };
                let b = prev.get(i).copied().unwrap_or(0);
                let c = if i >= bpp {
                    prev.get(i - bpp).copied().unwrap_or(0)
                } else {
                    0
                };
                row[i] = row[i].wrapping_add(paeth_predictor(a, b, c));
            }
        }
        _ => {}
    }
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let (ai, bi, ci) = (a as i32, b as i32, c as i32);
    let p = ai + bi - ci;
    let pa = (p - ai).abs();
    let pb = (p - bi).abs();
    let pc = (p - ci).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Parse real `(width, height)` from a JPEG 2000 codestream (`FF 4F FF 51` SIZ marker) or JP2
/// container (`ihdr` box / `jp2c` codestream box). Returns `None` if dimensions cannot be verified.
fn parse_jpx_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    // Case 1: Raw JPEG 2000 codestream starting with SOC (0xFF4F) + SIZ (0xFF51).
    if data.starts_with(&[0xFF, 0x4F]) {
        return parse_j2k_codestream_siz(data);
    }
    // Case 2: JP2 / JPX ISO-BMFF box container (`00 00 00 0C 6A 50 20 20`).
    let mut pos = 0usize;
    let mut ihdr_dims: Option<(u32, u32)> = None;
    let mut boxes = 0usize;
    while pos + 8 <= data.len() && boxes < 256 {
        boxes += 1;
        let lbox = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let tbox = &data[pos + 4..pos + 8];
        let (hdr_len, box_end) = if lbox == 0 {
            (8usize, data.len())
        } else if lbox == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let xl = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().ok()?);
            let xl_usize = usize::try_from(xl).ok()?;
            if xl_usize < 16 {
                break;
            }
            (16usize, pos.checked_add(xl_usize)?.min(data.len()))
        } else if lbox >= 8 {
            (8usize, pos.checked_add(lbox)?.min(data.len()))
        } else {
            break;
        };
        let payload = data.get(pos + hdr_len..box_end)?;
        if tbox == b"jp2h" {
            // Walk sub-boxes inside `jp2h` for `ihdr`.
            let mut sub = 0usize;
            while sub + 8 <= payload.len() {
                let sl = u32::from_be_bytes([
                    payload[sub],
                    payload[sub + 1],
                    payload[sub + 2],
                    payload[sub + 3],
                ]) as usize;
                let st = &payload[sub + 4..sub + 8];
                let s_end = if sl == 0 {
                    payload.len()
                } else if sl >= 8 {
                    sub.checked_add(sl)?.min(payload.len())
                } else {
                    break;
                };
                if st == b"ihdr" && s_end >= sub + 16 {
                    let h = u32::from_be_bytes(payload[sub + 8..sub + 12].try_into().ok()?);
                    let w = u32::from_be_bytes(payload[sub + 12..sub + 16].try_into().ok()?);
                    ihdr_dims = Some((w, h));
                }
                if s_end <= sub {
                    break;
                }
                sub = s_end;
            }
        } else if tbox == b"jp2c" {
            if let Some((cw, ch)) = parse_j2k_codestream_siz(payload) {
                return Some(match ihdr_dims {
                    Some((iw, ih)) => (cw.max(iw), ch.max(ih)),
                    None => (cw, ch),
                });
            }
        }
        if box_end <= pos {
            break;
        }
        pos = box_end;
    }
    ihdr_dims
}

fn parse_j2k_codestream_siz(data: &[u8]) -> Option<(u32, u32)> {
    // SOC (FF 4F) followed by SIZ (FF 51), Lsiz (2 bytes), Rsiz (2 bytes),
    // Xsiz (4), Ysiz (4), XOsiz (4), YOsiz (4).
    if data.len() < 24 || data[0] != 0xFF || data[1] != 0x4F || data[2] != 0xFF || data[3] != 0x51 {
        return None;
    }
    let xsiz = u32::from_be_bytes(data[8..12].try_into().ok()?);
    let ysiz = u32::from_be_bytes(data[12..16].try_into().ok()?);
    let xosiz = u32::from_be_bytes(data[16..20].try_into().ok()?);
    let yosiz = u32::from_be_bytes(data[20..24].try_into().ok()?);
    let w = xsiz.checked_sub(xosiz)?;
    let h = ysiz.checked_sub(yosiz)?;
    (w > 0 && h > 0).then_some((w, h))
}

/// Parse real `(width, height)` from embedded JBIG2 segment headers (ITU-T T.88 §7.2 / §7.4.8).
/// Looks for Page Information segment (type 48); fails closed (`None`) if height is unbounded
/// (`0xFFFF_FFFF` without a bounding End-of-Stripe) or if headers cannot be parsed.
fn parse_jbig2_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut pos = 0usize;
    let mut segs = 0usize;
    let mut page_w: Option<u32> = None;
    let mut page_h: Option<u32> = None;
    let mut max_stripe_y: u32 = 0;

    while pos + 6 <= data.len() && segs < 1024 {
        segs += 1;
        // 4-byte segment number + 1-byte flags.
        let flags = data[pos + 4];
        let seg_type = flags & 0x3F;
        let page_assoc_large = (flags & 0x40) != 0;
        let seg_num = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?);
        pos += 5;

        // Referred-to segment count & retention flags (T.88 §7.2.4).
        let ref_byte = *data.get(pos)?;
        let short_count = (ref_byte >> 5) as usize;
        let (ref_count, ref_hdr_bytes) = if short_count <= 4 {
            (short_count, 1usize)
        } else if short_count == 7 {
            let long_count = u32::from_be_bytes(data.get(pos..pos + 4)?.try_into().ok()?) & 0x1FFF_FFFF;
            let retention_bytes = (long_count as usize + 1).div_ceil(8);
            (long_count as usize, 4 + retention_bytes)
        } else {
            return None;
        };
        pos = pos.checked_add(ref_hdr_bytes)?;

        // Size of each referred-to segment number depends on current `seg_num`.
        let ref_size = if seg_num <= 256 {
            1usize
        } else if seg_num <= 65536 {
            2usize
        } else {
            4usize
        };
        pos = pos.checked_add(ref_count.checked_mul(ref_size)?)?;

        // Page association field (1 or 4 bytes).
        pos = pos.checked_add(if page_assoc_large { 4 } else { 1 })?;

        // 4-byte segment data length.
        let data_len_u32 = u32::from_be_bytes(data.get(pos..pos + 4)?.try_into().ok()?);
        pos += 4;
        if data_len_u32 == 0xFFFF_FFFF {
            // Unbounded immediate generic region length -> fail closed.
            return None;
        }
        let data_len = data_len_u32 as usize;
        let seg_data = data.get(pos..pos.checked_add(data_len)?)?;

        if seg_type == 48 && seg_data.len() >= 8 {
            // Page Information segment (T.88 §7.4.8): width (u32 BE), height (u32 BE).
            let w = u32::from_be_bytes(seg_data[0..4].try_into().ok()?);
            let h = u32::from_be_bytes(seg_data[4..8].try_into().ok()?);
            page_w = Some(w);
            page_h = Some(h);
        } else if seg_type == 50 && seg_data.len() >= 4 {
            // End-of-Stripe segment: max Y coordinate.
            let y = u32::from_be_bytes(seg_data[0..4].try_into().ok()?);
            max_stripe_y = max_stripe_y.max(y.saturating_add(1));
        }

        pos = pos.checked_add(data_len)?;
        if seg_type == 51 {
            // End-of-File segment.
            break;
        }
    }

    let w = page_w?;
    let h = match page_h? {
        0xFFFF_FFFF => {
            if max_stripe_y > 0 {
                max_stripe_y
            } else {
                return None;
            }
        }
        h => h,
    };
    (w > 0 && h > 0).then_some((w, h))
}

fn lzw_decode_bounded(
    data: &[u8],
    early_change: bool,
    cap: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    const CLEAR: usize = 256;
    const EOD: usize = 257;
    const MAX_ENTRIES: usize = 4096;

    let mut table: Vec<Vec<u8>> = (0u8..=255).map(|b| vec![b]).collect();
    table.push(Vec::new());
    table.push(Vec::new());

    let mut out = Vec::new();
    let mut total = 0usize;
    let mut prev: Option<usize> = None;
    let mut bit_pos = 0usize;
    let total_bits = data.len().saturating_mul(8);
    let mut codes = 0usize;

    let code_bits = |len: usize| -> usize {
        let adj = len + usize::from(early_change);
        if adj >= 2048 {
            12
        } else if adj >= 1024 {
            11
        } else if adj >= 512 {
            10
        } else {
            9
        }
    };

    loop {
        codes += 1;
        if codes.is_multiple_of(1024) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StreamDecodeErr::Cancelled);
        }
        let width = code_bits(table.len());
        if bit_pos + width > total_bits {
            break;
        }
        let mut code = 0usize;
        for _ in 0..width {
            let byte = data[bit_pos / 8];
            let bit = (byte >> (7 - (bit_pos % 8))) & 1;
            code = (code << 1) | (bit as usize);
            bit_pos += 1;
        }
        match code {
            CLEAR => {
                table.truncate(258);
                prev = None;
            }
            EOD => break,
            c => {
                if c > table.len() {
                    return Err(StreamDecodeErr::Malformed);
                }
                let entry: Vec<u8> = if c < table.len() {
                    let e = table[c].clone();
                    if let Some(p) = prev {
                        if table.len() < MAX_ENTRIES && !e.is_empty() {
                            let mut next = table[p].clone();
                            next.push(e[0]);
                            table.push(next);
                        }
                    }
                    e
                } else if let Some(p) = prev {
                    if table[p].is_empty() {
                        return Err(StreamDecodeErr::Malformed);
                    }
                    let mut e = table[p].clone();
                    e.push(e[0]);
                    if table.len() < MAX_ENTRIES {
                        table.push(e.clone());
                    }
                    e
                } else {
                    return Err(StreamDecodeErr::Malformed);
                };
                total = total.saturating_add(entry.len());
                if total > cap {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                if keep_output {
                    out.extend_from_slice(&entry);
                }
                prev = Some(c);
            }
        }
    }

    Ok((if keep_output { Some(out) } else { None }, total))
}

fn rle_decode_bounded(
    data: &[u8],
    cap: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    let mut out = Vec::new();
    let mut total = 0usize;
    let mut i = 0usize;
    let mut steps = 0usize;

    while i < data.len() {
        steps += 1;
        if steps.is_multiple_of(1024) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StreamDecodeErr::Cancelled);
        }
        let len_byte = data[i];
        i += 1;
        if len_byte == 128 {
            break;
        } else if len_byte < 128 {
            let count = (len_byte as usize) + 1;
            let end = i.saturating_add(count).min(data.len());
            let slice = &data[i..end];
            total = total.saturating_add(slice.len());
            if total > cap {
                return Err(StreamDecodeErr::BudgetExceeded);
            }
            if keep_output {
                out.extend_from_slice(slice);
            }
            i = end;
        } else {
            let Some(&val) = data.get(i) else {
                break;
            };
            i += 1;
            let count = 257 - (len_byte as usize);
            total = total.saturating_add(count);
            if total > cap {
                return Err(StreamDecodeErr::BudgetExceeded);
            }
            if keep_output {
                out.resize(out.len() + count, val);
            }
        }
    }

    Ok((if keep_output { Some(out) } else { None }, total))
}

fn ascii_hex_bounded(
    data: &[u8],
    cap: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    let mut out = Vec::new();
    let mut total = 0usize;
    let mut hi: Option<u8> = None;

    for (idx, &b) in data.iter().enumerate() {
        if idx.is_multiple_of(4096) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StreamDecodeErr::Cancelled);
        }
        if b == b'>' {
            break;
        }
        if b.is_ascii_whitespace() {
            continue;
        }
        let nib = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return Err(StreamDecodeErr::Malformed),
        };
        if let Some(h) = hi.take() {
            total = total.saturating_add(1);
            if total > cap {
                return Err(StreamDecodeErr::BudgetExceeded);
            }
            if keep_output {
                out.push((h << 4) | nib);
            }
        } else {
            hi = Some(nib);
        }
    }
    if let Some(h) = hi {
        total = total.saturating_add(1);
        if total > cap {
            return Err(StreamDecodeErr::BudgetExceeded);
        }
        if keep_output {
            out.push(h << 4);
        }
    }
    Ok((if keep_output { Some(out) } else { None }, total))
}

/// ASCII85 bounded decoder matching `hayro-syntax/src/filter/ascii_85.rs` (`z` flushes any
/// pending partial group before emitting 4 zero bytes).
fn ascii85_bounded(
    data: &[u8],
    cap: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    const POW_85: [u32; 5] = [52_200_625, 614_125, 7_225, 85, 1];
    let mut out = Vec::new();
    let mut total = 0usize;
    let mut group: Vec<u8> = Vec::with_capacity(5);

    let flush_group = |group: &mut Vec<u8>,
                       out: &mut Vec<u8>,
                       total: &mut usize|
     -> std::result::Result<(), StreamDecodeErr> {
        let (digits, emit): ([u32; 5], usize) = match group.len() {
            0 => return Ok(()),
            1 => return Err(StreamDecodeErr::Malformed),
            2 => (
                [group[0], group[1], b'u', b'u', b'u'].map(|b| (b - b'!') as u32),
                1,
            ),
            3 => (
                [group[0], group[1], group[2], b'u', b'u'].map(|b| (b - b'!') as u32),
                2,
            ),
            4 => (
                [group[0], group[1], group[2], group[3], b'u'].map(|b| (b - b'!') as u32),
                3,
            ),
            5 => (
                [group[0], group[1], group[2], group[3], group[4]].map(|b| (b - b'!') as u32),
                4,
            ),
            _ => return Err(StreamDecodeErr::Malformed),
        };
        let value = digits[0]
            .checked_mul(POW_85[0])
            .and_then(|v| v.checked_add(digits[1].checked_mul(POW_85[1])?))
            .and_then(|v| v.checked_add(digits[2].checked_mul(POW_85[2])?))
            .and_then(|v| v.checked_add(digits[3].checked_mul(POW_85[3])?))
            .and_then(|v| v.checked_add(digits[4]))
            .ok_or(StreamDecodeErr::Malformed)?;
        *total = total.saturating_add(emit);
        if *total > cap {
            return Err(StreamDecodeErr::BudgetExceeded);
        }
        if keep_output {
            out.extend_from_slice(&value.to_be_bytes()[..emit]);
        }
        group.clear();
        Ok(())
    };

    for (idx, &b) in data.iter().enumerate() {
        if idx.is_multiple_of(4096) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StreamDecodeErr::Cancelled);
        }
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00) {
            continue;
        }
        match b {
            b'!'..=b'u' => {
                group.push(b);
                if group.len() == 5 {
                    flush_group(&mut group, &mut out, &mut total)?;
                }
            }
            b'z' => {
                flush_group(&mut group, &mut out, &mut total)?;
                total = total.saturating_add(4);
                if total > cap {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                if keep_output {
                    out.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
            b'~' => {
                flush_group(&mut group, &mut out, &mut total)?;
                return Ok((if keep_output { Some(out) } else { None }, total));
            }
            _ => return Err(StreamDecodeErr::Malformed),
        }
    }

    flush_group(&mut group, &mut out, &mut total)?;
    Ok((if keep_output { Some(out) } else { None }, total))
}

#[cfg(test)]
mod preflight_unit_tests {
    use super::*;
    use crate::Document;
    use pdf_writer::{Name as WName, Pdf as WPdf, Rect as WRect, Ref as WRef};

    #[test]
    fn bounded_flate_bomb_rejected_in_single_and_multi_stream_contents() {
        let payload = vec![b' '; 200 * 1024];
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&payload, 6);
        assert!(compressed.len() < 1024, "expected tiny compressed bomb");

        // 1. Single-stream Flate bomb in /Contents.
        let mut pdf = WPdf::new();
        pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
        }
        {
            let mut s = pdf.stream(WRef::new(4), &compressed);
            s.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc = Document::open(pdf.finish(), Limits::attachment()).unwrap();
        let report = preflight_page(&doc.raw_pdf().pages()[0], doc.limits(), None).unwrap();
        assert!(
            report.violations.contains(&PreflightViolation::DecodeBudget),
            "single-stream Flate bomb must trigger DecodeBudget: {report:?}"
        );

        // 2. Multi-stream /Contents array exceeding combined expansion ratio.
        let half = vec![b' '; 40 * 1024];
        let half_z = miniz_oxide::deflate::compress_to_vec_zlib(&half, 6);
        let mut pdf2 = WPdf::new();
        pdf2.catalog(WRef::new(1)).pages(WRef::new(2));
        pdf2.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = pdf2.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.insert(WName(b"Contents"))
                .array()
                .item(WRef::new(4))
                .item(WRef::new(5));
        }
        for id in [WRef::new(4), WRef::new(5)] {
            let mut s = pdf2.stream(id, &half_z);
            s.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc2 = Document::open(pdf2.finish(), Limits::attachment()).unwrap();
        let report2 = preflight_page(&doc2.raw_pdf().pages()[0], doc2.limits(), None).unwrap();
        assert!(
            report2.violations.contains(&PreflightViolation::DecodeBudget),
            "multi-stream /Contents Flate bomb must trigger DecodeBudget: {report2:?}"
        );

        // 3. Text extraction also enforces preflight and returns truncated immediately.
        let pt = doc.page_text(0).unwrap();
        assert!(pt.truncated);
    }

    #[test]
    fn smask_cycle_annotation_overflow_icc_bomb_type3_and_jpx_header_are_caught() {
        // 1. 2-node Image /SMask cycle (A -> B -> A) must terminate cleanly with XObjectDepth.
        let mut cyc = WPdf::new();
        cyc.catalog(WRef::new(1)).pages(WRef::new(2));
        cyc.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = cyc.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"ImA"), WRef::new(5));
        }
        cyc.stream(WRef::new(4), b"/ImA Do");
        for (id, next_mask) in [(WRef::new(5), WRef::new(6)), (WRef::new(6), WRef::new(5))] {
            let mut img = cyc.stream(id, &[0u8; 4]);
            img.pair(WName(b"Type"), WName(b"XObject"));
            img.pair(WName(b"Subtype"), WName(b"Image"));
            img.pair(WName(b"Width"), 2i32);
            img.pair(WName(b"Height"), 2i32);
            img.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
            img.pair(WName(b"BitsPerComponent"), 8i32);
            img.pair(WName(b"SMask"), next_mask);
        }
        let doc_cyc = Document::open(cyc.finish(), Limits::attachment()).unwrap();
        let rep_cyc = preflight_page(&doc_cyc.raw_pdf().pages()[0], doc_cyc.limits(), None).unwrap();
        assert!(
            rep_cyc.violations.contains(&PreflightViolation::XObjectDepth),
            "2-node /SMask cycle must trigger XObjectDepth: {rep_cyc:?}"
        );

        // 2. Exceeding max_page_annotations triggers blocking OpBudget violation.
        let mut ann = WPdf::new();
        ann.catalog(WRef::new(1)).pages(WRef::new(2));
        ann.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = ann.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut arr = p.insert(WName(b"Annots")).array();
            for i in 0..5 {
                arr.item(WRef::new(10 + i));
            }
        }
        ann.stream(WRef::new(4), b"");
        for i in 0..5 {
            let mut d = ann.indirect(WRef::new(10 + i)).dict();
            d.pair(WName(b"Type"), WName(b"Annot"));
            d.pair(WName(b"Subtype"), WName(b"Text"));
        }
        let mut ann_lim = Limits::attachment();
        ann_lim.max_page_annotations = 3;
        let doc_ann = Document::open(ann.finish(), ann_lim).unwrap();
        let rep_ann = preflight_page(&doc_ann.raw_pdf().pages()[0], doc_ann.limits(), None).unwrap();
        assert!(rep_ann.violations.contains(&PreflightViolation::OpBudget));

        // 3. Flate bomb inside /ICCBased color space stream is caught via cs operator!
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b'A'; 200 * 1024], 6);
        let mut icc_pdf = WPdf::new();
        icc_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        icc_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = icc_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources()
                .color_spaces()
                .insert(WName(b"CS1"))
                .array()
                .item(WName(b"ICCBased"))
                .item(WRef::new(5));
        }
        icc_pdf.stream(WRef::new(4), b"/CS1 cs");
        {
            let mut s = icc_pdf.stream(WRef::new(5), &bomb);
            s.pair(WName(b"N"), 3i32);
            s.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc_icc = Document::open(icc_pdf.finish(), Limits::attachment()).unwrap();
        let rep_icc = preflight_page(&doc_icc.raw_pdf().pages()[0], doc_icc.limits(), None).unwrap();
        assert!(
            rep_icc.violations.contains(&PreflightViolation::DecodeBudget),
            "ICC profile Flate bomb must trigger DecodeBudget: {rep_icc:?}"
        );

        // 4. JPX image declaring /Width 1 /Height 1 whose real J2K SIZ header is 20000x20000 -> ImageTooLarge!
        let mut j2k = vec![0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x29, 0x00, 0x00];
        j2k.extend_from_slice(&20_000u32.to_be_bytes()); // Xsiz
        j2k.extend_from_slice(&20_000u32.to_be_bytes()); // Ysiz
        j2k.extend_from_slice(&0u32.to_be_bytes());      // XOsiz
        j2k.extend_from_slice(&0u32.to_be_bytes());      // YOsiz
        assert_eq!(parse_jpx_dimensions(&j2k), Some((20_000, 20_000)));

        let mut jpx_pdf = WPdf::new();
        jpx_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        jpx_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = jpx_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"ImJ"), WRef::new(5));
        }
        jpx_pdf.stream(WRef::new(4), b"/ImJ Do");
        {
            let mut img = jpx_pdf.stream(WRef::new(5), &j2k);
            img.pair(WName(b"Type"), WName(b"XObject"));
            img.pair(WName(b"Subtype"), WName(b"Image"));
            img.pair(WName(b"Width"), 1i32);
            img.pair(WName(b"Height"), 1i32);
            img.filter(pdf_writer::Filter::JpxDecode);
        }
        let doc_jpx = Document::open(jpx_pdf.finish(), Limits::attachment()).unwrap();
        let rep_jpx = preflight_page(&doc_jpx.raw_pdf().pages()[0], doc_jpx.limits(), None).unwrap();
        assert!(
            rep_jpx.violations.contains(&PreflightViolation::ImageTooLarge),
            "JPX real SIZ dimensions must override spoofed /Width 1 /Height 1: {rep_jpx:?}"
        );

        // 5. Type3 font glyph multiplication: CharProc has 10 ops, Tj shows 30 glyphs -> 300 ops > limit 100!
        let mut t3_pdf = WPdf::new();
        t3_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        t3_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = t3_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().fonts().pair(WName(b"T3"), WRef::new(5));
        }
        t3_pdf.stream(
            WRef::new(4),
            b"BT /T3 12 Tf (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa) Tj ET",
        );
        {
            let mut f = t3_pdf.indirect(WRef::new(5)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type3"));
            f.insert(WName(b"CharProcs"))
                .dict()
                .pair(WName(b"a"), WRef::new(6));
        }
        t3_pdf.stream(
            WRef::new(6),
            b"0 0 m 1 1 l 2 2 l 3 3 l 4 4 l 5 5 l 6 6 l 7 7 l 8 8 l S",
        );
        let mut t3_lim = Limits::attachment();
        t3_lim.max_ops_per_page = 100;
        let doc_t3 = Document::open(t3_pdf.finish(), t3_lim).unwrap();
        let rep_t3 = preflight_page(&doc_t3.raw_pdf().pages()[0], doc_t3.limits(), None).unwrap();
        assert!(
            rep_t3.violations.contains(&PreflightViolation::OpBudget),
            "Type3 glyph invocation multiplication must trigger OpBudget: {rep_t3:?}"
        );
    }

    #[test]
    fn ascii85_z_in_partial_group_and_png_predictor_match_hayro_semantics() {
        // ASCII85 `!!z` -> `!!` flushes `[0]` (1 byte), `z` emits 4 zero bytes.
        let (buf, len) = ascii85_bounded(b"!!z~>", 1024, None, true).unwrap();
        assert_eq!(len, 5);
        assert_eq!(buf.unwrap(), vec![0, 0, 0, 0, 0]);

        // PNG Sub predictor (Predictor 12, Columns 3, Colors 1, BPC 8): row `[1, 10, 5, 2]` -> `[10, 15, 17]`.
        let mut r = hayro_syntax::reader::Reader::new(b"<< /Predictor 12 /Columns 3 /Colors 1 /BitsPerComponent 8 >>");
        use hayro_syntax::reader::ReaderExt;
        let dict = r
            .read_with_context::<Dict<'_>>(&hayro_syntax::reader::ReaderContext::dummy())
            .unwrap();
        let out = apply_predictor_bounded(vec![1, 10, 5, 2], &dict).unwrap();
        assert_eq!(out, vec![10, 15, 17]);

        // Per-use Form XObject decoded-byte budget: 20 Do calls of a 10 KiB Form exceeds 100 KiB budget.
        let mut rep_pdf = WPdf::new();
        rep_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        rep_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = rep_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"F1"), WRef::new(5));
        }
        let mut calls = String::new();
        for _ in 0..20 {
            calls.push_str("/F1 Do\n");
        }
        rep_pdf.stream(WRef::new(4), calls.as_bytes());
        {
            let form_body = vec![b' '; 10 * 1024];
            let mut f = rep_pdf.stream(WRef::new(5), &form_body);
            f.pair(WName(b"Type"), WName(b"XObject"));
            f.pair(WName(b"Subtype"), WName(b"Form"));
            f.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
        }
        let mut tight_bytes = Limits::attachment();
        tight_bytes.max_total_decompressed_bytes = 100 * 1024;
        let doc_rep = Document::open(rep_pdf.finish(), tight_bytes).unwrap();
        let rep_rep =
            preflight_page(&doc_rep.raw_pdf().pages()[0], doc_rep.limits(), None).unwrap();
        assert!(
            rep_rep.violations.contains(&PreflightViolation::DecodeBudget),
            "repeated Form Do calls must charge decoded bytes per invocation: {rep_rep:?}"
        );

        // JBIG2 Page Information segment (type 48) reporting 20000x20000 overrides spoofed /Width 1.
        let mut jbig2 = Vec::new();
        jbig2.extend_from_slice(&0u32.to_be_bytes()); // segment 0
        jbig2.push(48);                               // flags: type 48 (Page Information), 1B page assoc
        jbig2.push(0);                                // 0 referred-to segments
        jbig2.push(1);                                // page association = 1
        jbig2.extend_from_slice(&19u32.to_be_bytes()); // data length = 19 bytes
        jbig2.extend_from_slice(&20_000u32.to_be_bytes()); // width
        jbig2.extend_from_slice(&20_000u32.to_be_bytes()); // height
        jbig2.extend_from_slice(&[0u8; 11]);
        assert_eq!(parse_jbig2_dimensions(&jbig2), Some((20_000, 20_000)));

        // /ExtGState /Font selecting Type3 + /ToUnicode Flate bomb caught.
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b' '; 200 * 1024], 6);
        let mut gs_pdf = WPdf::new();
        gs_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        gs_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = gs_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources()
                .ext_g_states()
                .pair(WName(b"GS1"), WRef::new(5));
        }
        gs_pdf.stream(WRef::new(4), b"/GS1 gs");
        {
            let mut gs = gs_pdf.indirect(WRef::new(5)).dict();
            gs.insert(WName(b"Font"))
                .array()
                .item(WRef::new(6))
                .item(12i32);
        }
        {
            let mut font = gs_pdf.indirect(WRef::new(6)).dict();
            font.pair(WName(b"Type"), WName(b"Font"));
            font.pair(WName(b"Subtype"), WName(b"Type1"));
            font.pair(WName(b"BaseFont"), WName(b"Helvetica"));
            font.pair(WName(b"ToUnicode"), WRef::new(7));
        }
        {
            let mut tu = gs_pdf.stream(WRef::new(7), &bomb);
            tu.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc_gs = Document::open(gs_pdf.finish(), Limits::attachment()).unwrap();
        let rep_gs = preflight_page(&doc_gs.raw_pdf().pages()[0], doc_gs.limits(), None).unwrap();
        assert!(
            rep_gs.violations.contains(&PreflightViolation::DecodeBudget),
            "/ExtGState /Font /ToUnicode Flate bomb must trigger DecodeBudget: {rep_gs:?}"
        );
    }
}
