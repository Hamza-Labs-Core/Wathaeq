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
/// It is the full size of a font's `/CIDToGIDMap` (two bytes for each of 65,536 letters). Common
/// PDF writers always store all of it, nearly all zeros, so it packs far beyond any ratio.
const EXPANSION_RATIO_FLOOR_BYTES: usize = 128 * 1024;

/// Shared by the bounded decoder and the signature image encoder.
pub(crate) fn expansion_limit(raw_len: usize, limits: Limits) -> usize {
    raw_len
        .max(1)
        .saturating_mul(limits.max_stream_expansion_ratio)
        .max(EXPANSION_RATIO_FLOOR_BYTES)
}

/// Fixed 32 KiB window / ring buffer size for FlateDecode.
const WINDOW_SIZE: usize = 32 * 1024;
/// Maximum additional `save_state()` pushes above `StateStack::new`'s initial root frame
/// (matches `hayro-interpret/src/interpret/stack.rs:75-85,121-129`, which initializes `frames`
/// with 1 root frame and overflows when `frames.len() > u16::MAX as usize`, i.e., after 65,535
/// saves; exceeding it fails closed with `XObjectDepth` rather than silently desynchronizing).
const MAX_GRAPHICS_STATE_STACK: usize = u16::MAX as usize;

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
    /// Pictures with an object of their own that cause violations.
    pub refused_images: Vec<ObjectIdentifier>,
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

/// Identity of a `Dict` slice in the immutable PDF buffer.
type DictId = (usize, usize);

/// Safe identity key for all 7 dictionaries in a `Resources` bundle in the immutable PDF buffer
/// (matches `hayro-syntax::page::Resources` and works for indirect, inline, and inherited dicts).
type ResourcesKey = [DictId; 7];

/// Identity key for a Type3 font paired with its effective resource context.
type Type3Key = (DictId, ResourcesKey);

/// Invocation context for a Form/Appearance/Mask/Pattern/CharProc stream, matching
/// `hayro-interpret`'s exact graphics-state reset and wrapper-frame push counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FormInvocationMode {
    /// `/XObject /Form` via `Do`: inherits caller stack + 1 frame (`form.rs:82`).
    FormXObject,
    /// `/Annots` `/AP` `/N`: fresh state (page restored), +2 wrapper frames (`mod.rs:157` + `form.rs:82`).
    Annotation,
    /// `/ExtGState /SMask /G`: fresh context, +1 Form frame (`form.rs:82`).
    SoftMask,
    /// Tiling `/Pattern`: fresh context, 0 extra frames before `interpret()`.
    TilingPattern,
    /// Type3 `/CharProcs`: fresh context, 0 extra frames before `interpret()`.
    Type3CharProc,
}

impl FormInvocationMode {
    fn resets_graphics_state(self) -> bool {
        !matches!(self, Self::FormXObject)
    }

    fn wrapper_frames(self) -> usize {
        match self {
            Self::FormXObject | Self::SoftMask => 1,
            Self::Annotation => 2,
            Self::TilingPattern | Self::Type3CharProc => 0,
        }
    }
}

/// Identity key for a memoized Form XObject invocation.
type FormMemoKey = (
    ObjectIdentifier,
    ResourcesKey,
    Option<DictId>,
    FormInvocationMode,
);

fn resources_key(res: &Resources<'_>) -> ResourcesKey {
    [
        dict_identity(&res.x_objects),
        dict_identity(&res.fonts),
        dict_identity(&res.patterns),
        dict_identity(&res.ext_g_states),
        dict_identity(&res.color_spaces),
        dict_identity(&res.shadings),
        dict_identity(&res.properties),
    ]
}

fn dict_identity(d: &Dict<'_>) -> DictId {
    (d.data().as_ptr() as usize, d.data().len())
}

fn array_identity(a: &Array<'_>) -> DictId {
    (a.data().as_ptr() as usize, a.data().len())
}

#[derive(Debug, Clone)]
struct FunctionSummary {
    subtree_height: usize,
    /// Saturating expanded construction count mirroring `hayro-interpret/src/function/type3.rs`,
    /// which recursively constructs every subfunction without memoization.
    expanded_visits: usize,
    /// Saturating expanded decoded-stream byte cost mirroring `hayro-interpret/src/function/type0.rs`,
    /// which decodes and materializes Type 0 sample streams on every construction.
    expanded_decoded_bytes: usize,
    violations: Vec<PreflightViolation>,
}

#[derive(Debug, Clone)]
struct FormSummary {
    ops: usize,
    decoded_bytes: usize,
    function_visits: usize,
    subtree_height: usize,
    max_stack_delta: usize,
    violations: Vec<PreflightViolation>,
}

#[derive(Debug, Clone)]
struct ImageSummary {
    decoded_bytes: usize,
    function_visits: usize,
    subtree_height: usize,
    violations: Vec<PreflightViolation>,
}

#[derive(Debug, Clone)]
struct Type3Summary {
    max_charproc_ops: usize,
    max_charproc_bytes: usize,
    max_charproc_function_visits: usize,
    max_subtree_height: usize,
    violations: Vec<PreflightViolation>,
}

#[derive(Debug, Clone)]
struct FontSummary {
    subtree_height: usize,
    violations: Vec<PreflightViolation>,
}

struct PreflightCtx<'c> {
    limits: Limits,
    cancel: Option<&'c AtomicBool>,
    report: PreflightReport,
    stack_depth: usize,
    one_time_font_bytes: usize,
    active_forms: HashSet<ObjectIdentifier>,
    form_memo: HashMap<FormMemoKey, FormSummary>,
    active_images: HashSet<ObjectIdentifier>,
    image_memo: HashMap<(ObjectIdentifier, ResourcesKey), ImageSummary>,
    active_type3_fonts: HashSet<Type3Key>,
    type3_memo: HashMap<Type3Key, Type3Summary>,
    active_fonts: HashSet<DictId>,
    font_memo: HashMap<DictId, FontSummary>,
    checked_streams: HashMap<ObjectIdentifier, (usize, Option<PreflightViolation>)>,
    active_functions: HashSet<(DictId, bool)>,
    function_memo: HashMap<(DictId, bool), FunctionSummary>,
    function_visits: usize,
    active_cmaps: HashSet<DictId>,
    active_cmap_ids: HashSet<ObjectIdentifier>,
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
        self.report.total_decoded_bytes = self.report.total_decoded_bytes.saturating_add(bytes);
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
            None,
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
    inspect_page(page, limits, cancel, false)
}

/// The same with the comments that are only for paper.
pub(crate) fn preflight_paper(page: &Page<'_>, limits: Limits) -> Result<PreflightReport> {
    inspect_page(page, limits, None, true)
}

fn inspect_page(
    page: &Page<'_>,
    limits: Limits,
    cancel: Option<&AtomicBool>,
    for_paper: bool,
) -> Result<PreflightReport> {
    let limits = limits.clamped();
    let mut ctx = PreflightCtx {
        limits,
        cancel,
        report: PreflightReport::default(),
        stack_depth: 0,
        one_time_font_bytes: 0,
        active_forms: HashSet::new(),
        form_memo: HashMap::new(),
        active_images: HashSet::new(),
        image_memo: HashMap::new(),
        active_type3_fonts: HashSet::new(),
        type3_memo: HashMap::new(),
        active_fonts: HashSet::new(),
        font_memo: HashMap::new(),
        checked_streams: HashMap::new(),
        active_functions: HashSet::new(),
        function_memo: HashMap::new(),
        function_visits: 0,
        active_cmaps: HashSet::new(),
        active_cmap_ids: HashSet::new(),
    };
    ctx.check_cancel()?;

    // 1. Decode `/Contents` (single stream OR array of streams) through our strictly bounded
    //    hayro-parity streaming decoder BEFORE `hayro` ever calls `page.page_stream()`.
    let page_bytes = decode_page_contents(page, &mut ctx)?;

    // 2. Inspect page operators using `page.resources()` (resolves inherited `/Resources`).
    let resources = page.resources();
    if !page_bytes.is_empty() {
        let _ = inspect_content_bytes(&page_bytes, resources, 0, None, &mut ctx)?;
    }

    // 3. Inspect visible annotation appearance streams (`/Annots` -> `/AP` -> `/N`).
    //    Per `hayro-interpret/src/interpret/mod.rs:187-190,671-673`, `interpret()` restores the
    //    page's graphics/text state before annotations execute, so annotations start clean.
    inspect_page_annotations(page, resources, for_paper, &mut ctx)?;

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
            None,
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
        match decode_stream_bounded(&stream, ctx.limits, cap, ctx.cancel, true, None) {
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
    for_paper: bool,
    ctx: &mut PreflightCtx<'_>,
) -> Result<()> {
    const ANNOTATION_HIDDEN: u32 = 1 << 1;
    const ANNOTATION_PRINT: u32 = 1 << 2;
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
        let printed = for_paper && flags & ANNOTATION_PRINT != 0;
        if flags & ANNOTATION_HIDDEN != 0 || flags & ANNOTATION_NO_VIEW != 0 && !printed {
            continue;
        }
        if let Some(stream) = crate::paper::look_of(&annot) {
            let _ = inspect_form_stream(
                &stream,
                resources,
                1,
                None,
                FormInvocationMode::Annotation,
                ctx,
            )?;
        }
    }
    Ok(())
}

/// Inspect a content stream's operators, returning `(ops, decoded_bytes, max_subtree_height, max_stack_delta)`.
///
/// Tracks the shared graphics-state stack (`ctx.stack_depth`) matching `hayro-interpret`'s
/// implicit `interpret()` save/restore frame and nested Form frames, and evaluates inherited
/// Type3 fonts lazily at text-showing operators in the current stream's `resources`.
fn inspect_content_bytes<'a>(
    bytes: &[u8],
    resources: &Resources<'a>,
    depth: usize,
    initial_type3: Option<Dict<'a>>,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize, usize, usize)> {
    let entry_stack = ctx.stack_depth;
    ctx.stack_depth = ctx.stack_depth.saturating_add(1);
    let mut max_stack_seen = ctx.stack_depth;
    if ctx.stack_depth > MAX_GRAPHICS_STATE_STACK {
        ctx.report.record(PreflightViolation::XObjectDepth);
        ctx.stack_depth = entry_stack;
        return Ok((0, 0, 0, max_stack_seen.saturating_sub(entry_stack)));
    }

    let mut ops_here = 0usize;
    let mut bytes_here = 0usize;
    let mut max_child_height = 0usize;
    let mut active_type3: Option<Dict<'a>> = initial_type3;
    let mut font_stack: Vec<Option<Dict<'a>>> = Vec::new();
    let mut iter = TypedIter::new(bytes);

    while let Some(op) = iter.next() {
        ops_here = ops_here.saturating_add(1);
        ctx.report.total_ops = ctx.report.total_ops.saturating_add(1);
        if ctx.report.total_ops.is_multiple_of(1024) {
            ctx.check_cancel()?;
        }
        if ctx.report.total_ops > ctx.limits.max_ops_per_page {
            ctx.report.record(PreflightViolation::OpBudget);
            break;
        }

        match op {
            TypedInstruction::SaveState(_) => {
                ctx.stack_depth = ctx.stack_depth.saturating_add(1);
                max_stack_seen = max_stack_seen.max(ctx.stack_depth);
                if ctx.stack_depth > MAX_GRAPHICS_STATE_STACK {
                    ctx.report.record(PreflightViolation::XObjectDepth);
                    break;
                }
                font_stack.push(active_type3.clone());
            }
            TypedInstruction::RestoreState(_) => {
                if let Some(prev) = font_stack.pop() {
                    ctx.stack_depth = ctx.stack_depth.saturating_sub(1);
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
                            // `hayro-interpret/src/x_object/image.rs:144` performs a temporary
                            // `context.save_state()` around drawing the image.
                            let peak = ctx.stack_depth.saturating_add(1);
                            max_stack_seen = max_stack_seen.max(peak);
                            if peak > MAX_GRAPHICS_STATE_STACK {
                                ctx.report.record(PreflightViolation::XObjectDepth);
                            }
                            let (img_bytes, img_height) =
                                inspect_image_stream(&stream, resources, depth + 1, ctx)?;
                            bytes_here = bytes_here.saturating_add(img_bytes);
                            max_child_height = max_child_height.max(img_height + 1);
                        }
                        Some("Form") => {
                            let (child_ops, child_bytes, child_height, child_stack) =
                                inspect_form_stream(
                                    &stream,
                                    resources,
                                    depth + 1,
                                    active_type3.clone(),
                                    FormInvocationMode::FormXObject,
                                    ctx,
                                )?;
                            ops_here = ops_here.saturating_add(child_ops);
                            bytes_here = bytes_here.saturating_add(child_bytes);
                            max_child_height = max_child_height.max(child_height + 1);
                            max_stack_seen =
                                max_stack_seen.max(ctx.stack_depth.saturating_add(child_stack));
                            if ctx.report.total_ops > ctx.limits.max_ops_per_page
                                || ctx.report.total_decoded_bytes
                                    > ctx.limits.max_total_decompressed_bytes
                            {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            TypedInstruction::InlineImage(inline) => {
                // Inline images execute through `ImageXObject::draw` (`image.rs:144`), pushing
                // one temporary graphics state frame.
                let peak = ctx.stack_depth.saturating_add(1);
                max_stack_seen = max_stack_seen.max(peak);
                if peak > MAX_GRAPHICS_STATE_STACK {
                    ctx.report.record(PreflightViolation::XObjectDepth);
                }
                let img_bytes = inspect_inline_image(inline.0, resources, depth + 1, ctx)?;
                bytes_here = bytes_here.saturating_add(img_bytes);
            }
            TypedInstruction::SetGraphicsState(gs) => {
                if let Some(gs_dict) = resources.get_ext_g_state(gs.0) {
                    // 1. Soft mask group (`/SMask /G`) and its optional `/TR` transfer function.
                    //    Hayro evaluates soft-mask groups in a fresh context (+1 Form frame).
                    if let Some(smask_dict) = gs_dict.get::<Dict<'_>>(b"SMask") {
                        if let Some(group_stream) = smask_dict.get::<Stream<'_>>(b"G") {
                            // `hayro-interpret/src/x_object/soft_mask.rs:92-109` constructs the
                            // transparency group's `/Group /CS` color space ONLY for `/Luminosity`
                            // masks (never for `/Alpha` masks).
                            let is_luminosity = smask_dict
                                .get::<Name<'_>>(b"S")
                                .is_some_and(|n| n.as_str() == "Luminosity");
                            if is_luminosity {
                                if let Some(group_cs) = group_stream
                                    .dict()
                                    .get::<Dict<'_>>(b"Group")
                                    .and_then(|g| g.get::<Object<'_>>(b"CS"))
                                {
                                    inspect_color_space(&group_cs, 0, ctx)?;
                                }
                            }
                            let (child_ops, child_bytes, child_height, _) = inspect_form_stream(
                                &group_stream,
                                resources,
                                depth + 1,
                                None,
                                FormInvocationMode::SoftMask,
                                ctx,
                            )?;
                            ops_here = ops_here.saturating_add(child_ops);
                            bytes_here = bytes_here.saturating_add(child_bytes);
                            max_child_height = max_child_height.max(child_height + 1);
                        }
                        if let Some(tr_obj) = smask_dict.get::<Object<'_>>(b"TR") {
                            let _ = inspect_function_or_array(&tr_obj, 0, ctx)?;
                        }
                    }
                    // 2. Transfer / black-generation / undercolor-removal functions.
                    for fn_key in [b"TR".as_slice(), b"TR2", b"BG", b"BG2", b"UCR", b"UCR2"] {
                        if let Some(fn_obj) = gs_dict.get::<Object<'_>>(fn_key) {
                            let _ = inspect_function_or_array(&fn_obj, 0, ctx)?;
                        }
                    }
                    // 3. `/ExtGState /Font [font_dict size]` font selection: match
                    //    `hayro-interpret/src/interpret/state.rs:351-360` by requiring a valid
                    //    numeric size before switching the active font.
                    if let Some(font_arr) = gs_dict.get::<Array<'_>>(b"Font") {
                        let mut font_iter = font_arr.iter::<Object<'_>>();
                        let font_dict = font_iter.next().and_then(|o| o.into_dict());
                        let has_valid_size =
                            font_iter.next().and_then(|o| o.into_number()).is_some();
                        if let (Some(font_dict), true) = (font_dict, has_valid_size) {
                            active_type3 = inspect_font_dict(&font_dict, 0, ctx)?.0;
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
                    // `hayro-interpret/src/interpret/mod.rs:635` pushes one temporary graphics
                    // state frame around shading execution.
                    let peak = ctx.stack_depth.saturating_add(1);
                    max_stack_seen = max_stack_seen.max(peak);
                    if peak > MAX_GRAPHICS_STATE_STACK {
                        ctx.report.record(PreflightViolation::XObjectDepth);
                    }
                    inspect_shading_object(&sh_obj, ctx)?;
                }
            }
            TypedInstruction::TextFont(tf) => {
                if let Some(font_dict) = resources.get_font(tf.0) {
                    active_type3 = inspect_font_dict(&font_dict, 0, ctx)?.0;
                } else {
                    active_type3 = None;
                }
            }
            TypedInstruction::ShowText(s) => {
                if let Some(ref t3_dict) = active_type3 {
                    charge_type3_text_op(
                        s.0.as_bytes().len(),
                        t3_dict,
                        resources,
                        depth,
                        &mut ops_here,
                        &mut bytes_here,
                        &mut max_child_height,
                        ctx,
                    )?;
                }
            }
            TypedInstruction::ShowTexts(s) => {
                if let Some(ref t3_dict) = active_type3 {
                    let mut glyph_count = 0usize;
                    for obj in s.0.iter::<Object<'_>>() {
                        if let Object::String(st) = obj {
                            glyph_count = glyph_count.saturating_add(st.as_bytes().len());
                        }
                    }
                    charge_type3_text_op(
                        glyph_count,
                        t3_dict,
                        resources,
                        depth,
                        &mut ops_here,
                        &mut bytes_here,
                        &mut max_child_height,
                        ctx,
                    )?;
                }
            }
            TypedInstruction::NextLineAndShowText(n) => {
                if let Some(ref t3_dict) = active_type3 {
                    charge_type3_text_op(
                        n.0.as_bytes().len(),
                        t3_dict,
                        resources,
                        depth,
                        &mut ops_here,
                        &mut bytes_here,
                        &mut max_child_height,
                        ctx,
                    )?;
                }
            }
            TypedInstruction::ShowTextWithParameters(t) => {
                if let Some(ref t3_dict) = active_type3 {
                    charge_type3_text_op(
                        t.2.as_bytes().len(),
                        t3_dict,
                        resources,
                        depth,
                        &mut ops_here,
                        &mut bytes_here,
                        &mut max_child_height,
                        ctx,
                    )?;
                }
            }
            _ => {}
        }

        if ctx.report.total_ops > ctx.limits.max_ops_per_page
            || ctx.report.total_decoded_bytes > ctx.limits.max_total_decompressed_bytes
        {
            break;
        }
    }

    ctx.stack_depth = entry_stack;
    Ok((
        ops_here,
        bytes_here,
        max_child_height,
        max_stack_seen.saturating_sub(entry_stack),
    ))
}

#[allow(clippy::too_many_arguments)]
fn charge_type3_text_op<'a>(
    glyph_count: usize,
    t3_dict: &Dict<'a>,
    current_resources: &Resources<'a>,
    depth: usize,
    ops_here: &mut usize,
    bytes_here: &mut usize,
    max_child_height: &mut usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<()> {
    if glyph_count == 0 {
        return Ok(());
    }
    if let Some(summary) = resolve_type3_summary(t3_dict, current_resources, depth + 1, ctx)? {
        charge_type3_glyphs(
            glyph_count,
            &summary,
            depth,
            ops_here,
            bytes_here,
            max_child_height,
            ctx,
        );
    }
    Ok(())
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
    let fn_cost = glyph_count.saturating_mul(t3.max_charproc_function_visits);
    *ops_here = ops_here.saturating_add(op_cost);
    *bytes_here = bytes_here.saturating_add(byte_cost);
    ctx.report.total_ops = ctx.report.total_ops.saturating_add(op_cost);
    if ctx.report.total_ops > ctx.limits.max_ops_per_page {
        ctx.report.record(PreflightViolation::OpBudget);
    }
    ctx.function_visits = ctx.function_visits.saturating_add(fn_cost);
    if ctx.function_visits > ctx.limits.max_ops_per_page.min(16_384) {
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
                let _ = inspect_function_or_array(tint_fn, depth + 1, ctx)?;
            }
        }
        "Pattern" => {
            // `hayro-interpret/src/color/mod.rs:241-247` constructs uncolored Pattern base CS.
            if let Some(base) = items.get(1) {
                inspect_color_space(base, depth + 1, ctx)?;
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
                let _ = inspect_function_or_array(&f, 0, ctx)?;
            }
        }
        Object::Dict(dict) => {
            if let Some(cs) = dict.get::<Object<'_>>(b"ColorSpace") {
                inspect_color_space(&cs, 0, ctx)?;
            }
            if let Some(f) = dict.get::<Object<'_>>(b"Function") {
                let _ = inspect_function_or_array(&f, 0, ctx)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Inspect a PDF function (Type 0/2/3/4, either `Dict` or `Stream` matching
/// `hayro-interpret/src/function/mod.rs:81-112`) or function array with:
/// - a cumulative expanded-construction visit budget (`max_ops_per_page.min(16_384)` -> `OpBudget`)
///   mirroring `hayro-interpret/src/function/type3.rs:15-20`, which constructs subfunctions
///   recursively without memoization,
/// - cumulative expanded decoded-byte accounting mirroring `hayro-interpret/src/function/type0.rs`,
///   which decodes sample streams on every construction,
/// - active-set cycle detection on `Dict`, `Stream`, and `Array` nodes, and
/// - depth-aware + cost-aware memoization (`function_memo`) so exponential DAGs are rejected in
///   O(V) preflight time BEFORE rendering ever expands them.
fn inspect_function_or_array(
    obj: &Object<'_>,
    depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize, usize)> {
    ctx.check_cancel()?;
    let visit_cap = ctx.limits.max_ops_per_page.min(16_384);
    if depth >= ctx.limits.max_depth {
        ctx.function_visits = ctx.function_visits.saturating_add(1);
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok((0, 1, 0));
    }

    let inspect_fn_dict = |dict: &Dict<'_>,
                           stream_opt: Option<&Stream<'_>>,
                           ctx: &mut PreflightCtx<'_>|
     -> Result<(usize, usize, usize)> {
        let key = (dict_identity(dict), false);
        if let Some(summary) = ctx.function_memo.get(&key).cloned() {
            ctx.function_visits = ctx.function_visits.saturating_add(summary.expanded_visits);
            if ctx.function_visits > visit_cap {
                ctx.report.record(PreflightViolation::OpBudget);
            }
            ctx.charge_decoded_bytes(summary.expanded_decoded_bytes);
            for v in summary.violations {
                ctx.report.record(v);
            }
            if depth.saturating_add(summary.subtree_height) >= ctx.limits.max_depth {
                ctx.report.record(PreflightViolation::XObjectDepth);
            }
            return Ok((
                summary.subtree_height,
                summary.expanded_visits,
                summary.expanded_decoded_bytes,
            ));
        }

        ctx.function_visits = ctx.function_visits.saturating_add(1);
        if ctx.function_visits > visit_cap {
            ctx.report.record(PreflightViolation::OpBudget);
            return Ok((0, 1, 0));
        }
        if !ctx.active_functions.insert(key) {
            ctx.report.record(PreflightViolation::XObjectDepth);
            return Ok((0, 1, 0));
        }
        let violations_before = ctx.report.violations.len();
        let mut expanded_decoded_bytes = 0usize;
        if let Some(stream) = stream_opt {
            // Type 0 (sampled) or Type 4 (PostScript calculator) stream, or stream-backed Type 3.
            let bytes_before = ctx.report.total_decoded_bytes;
            ctx.verify_aux_stream(stream)?;
            expanded_decoded_bytes = ctx.report.total_decoded_bytes.saturating_sub(bytes_before);
        }
        let mut max_child_height = 0usize;
        let mut expanded_visits = 1usize;
        // Type 3 (stitching) function holds `/Functions` array of sub-functions (accepted on
        // both dicts and streams by `hayro-interpret/src/function/mod.rs:81-112`).
        if let Some(subs) = dict.get::<Array<'_>>(b"Functions") {
            for sub in subs.iter::<Object<'_>>() {
                if ctx.function_visits > visit_cap {
                    ctx.report.record(PreflightViolation::OpBudget);
                    break;
                }
                let (child_h, child_cost, child_bytes) =
                    inspect_function_or_array(&sub, depth + 1, ctx)?;
                max_child_height = max_child_height.max(child_h.saturating_add(1));
                expanded_visits = expanded_visits.saturating_add(child_cost);
                expanded_decoded_bytes = expanded_decoded_bytes.saturating_add(child_bytes);
            }
        }
        let new_violations = ctx.report.violations[violations_before..].to_vec();
        ctx.active_functions.remove(&key);
        ctx.function_memo.insert(
            key,
            FunctionSummary {
                subtree_height: max_child_height,
                expanded_visits,
                expanded_decoded_bytes,
                violations: new_violations,
            },
        );
        Ok((max_child_height, expanded_visits, expanded_decoded_bytes))
    };

    match obj {
        Object::Stream(stream) => inspect_fn_dict(stream.dict(), Some(stream), ctx),
        Object::Dict(dict) => inspect_fn_dict(dict, None, ctx),
        Object::Array(arr) => {
            let key = (array_identity(arr), true);
            if let Some(summary) = ctx.function_memo.get(&key).cloned() {
                ctx.function_visits = ctx.function_visits.saturating_add(summary.expanded_visits);
                if ctx.function_visits > visit_cap {
                    ctx.report.record(PreflightViolation::OpBudget);
                }
                ctx.charge_decoded_bytes(summary.expanded_decoded_bytes);
                for v in summary.violations {
                    ctx.report.record(v);
                }
                if depth.saturating_add(summary.subtree_height) >= ctx.limits.max_depth {
                    ctx.report.record(PreflightViolation::XObjectDepth);
                }
                return Ok((
                    summary.subtree_height,
                    summary.expanded_visits,
                    summary.expanded_decoded_bytes,
                ));
            }
            ctx.function_visits = ctx.function_visits.saturating_add(1);
            if ctx.function_visits > visit_cap {
                ctx.report.record(PreflightViolation::OpBudget);
                return Ok((0, 1, 0));
            }
            if !ctx.active_functions.insert(key) {
                ctx.report.record(PreflightViolation::XObjectDepth);
                return Ok((0, 1, 0));
            }
            let violations_before = ctx.report.violations.len();
            let mut max_child_height = 0usize;
            let mut expanded_visits = 1usize;
            let mut expanded_decoded_bytes = 0usize;
            for item in arr.iter::<Object<'_>>() {
                if ctx.function_visits > visit_cap {
                    ctx.report.record(PreflightViolation::OpBudget);
                    break;
                }
                let (child_h, child_cost, child_bytes) =
                    inspect_function_or_array(&item, depth + 1, ctx)?;
                max_child_height = max_child_height.max(child_h.saturating_add(1));
                expanded_visits = expanded_visits.saturating_add(child_cost);
                expanded_decoded_bytes = expanded_decoded_bytes.saturating_add(child_bytes);
            }
            let new_violations = ctx.report.violations[violations_before..].to_vec();
            ctx.active_functions.remove(&key);
            ctx.function_memo.insert(
                key,
                FunctionSummary {
                    subtree_height: max_child_height,
                    expanded_visits,
                    expanded_decoded_bytes,
                    violations: new_violations,
                },
            );
            Ok((max_child_height, expanded_visits, expanded_decoded_bytes))
        }
        _ => {
            ctx.function_visits = ctx.function_visits.saturating_add(1);
            if ctx.function_visits > visit_cap {
                ctx.report.record(PreflightViolation::OpBudget);
            }
            Ok((0, 1, 0))
        }
    }
}

fn inspect_cmap_stream(
    stream: &Stream<'_>,
    depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<()> {
    ctx.check_cancel()?;
    if depth >= ctx.limits.max_depth {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok(());
    }
    let id = stream.obj_id();
    let is_indirect = id.obj_number != 0;
    let dict_id = dict_identity(stream.dict());
    if (is_indirect && !ctx.active_cmap_ids.insert(id)) || !ctx.active_cmaps.insert(dict_id) {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok(());
    }

    ctx.verify_aux_stream(stream)?;

    let dict = stream.dict();
    if let Some(use_ref) = dict.get_ref(b"UseCMap") {
        let use_id: ObjectIdentifier = use_ref.into();
        if ctx.active_cmap_ids.contains(&use_id) {
            ctx.report.record(PreflightViolation::XObjectDepth);
            ctx.active_cmaps.remove(&dict_id);
            if is_indirect {
                ctx.active_cmap_ids.remove(&id);
            }
            return Ok(());
        }
    }
    if let Some(use_cmap) = dict.get::<Stream<'_>>(b"UseCMap") {
        inspect_cmap_stream(&use_cmap, depth + 1, ctx)?;
    }

    ctx.active_cmaps.remove(&dict_id);
    if is_indirect {
        ctx.active_cmap_ids.remove(&id);
    }
    Ok(())
}

/// Inspect a font dictionary's auxiliary streams (font files, `/ToUnicode`, `/Encoding` CMap +
/// nested `/UseCMap`, `/CIDToGIDMap`, `/DescendantFonts`) once per page matching Hayro's page-level
/// font cache, recording one-time font bytes separately so `FormSummary::decoded_bytes` stays
/// order-independent, tracking `subtree_height` so cached revisits enforce `max_depth`
/// independent of traversal order, and replaying cached violations consistently on every call.
/// Returns `(Some(font_dict.clone()), subtree_height)` when `/Subtype == /Type3`.
fn inspect_font_dict<'a>(
    font_dict: &Dict<'a>,
    depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(Option<Dict<'a>>, usize)> {
    ctx.check_cancel()?;
    if depth >= ctx.limits.max_depth {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok((None, 0));
    }
    let key = dict_identity(font_dict);

    let subtree_height = if let Some(summary) = ctx.font_memo.get(&key).cloned() {
        for v in summary.violations {
            ctx.report.record(v);
        }
        if depth.saturating_add(summary.subtree_height) >= ctx.limits.max_depth {
            ctx.report.record(PreflightViolation::XObjectDepth);
        }
        summary.subtree_height
    } else if !ctx.active_fonts.insert(key) {
        ctx.report.record(PreflightViolation::XObjectDepth);
        0
    } else {
        // Only the outermost `inspect_font_dict` call attributes its total delta (including any
        // newly-loaded `/DescendantFonts` streams) to `one_time_font_bytes`, preventing nested
        // composite fonts from double-subtracting descendant bytes from `FormSummary::decoded_bytes`.
        let is_root_font = ctx.active_fonts.len() == 1;
        let bytes_before = ctx.report.total_decoded_bytes;
        let violations_before = ctx.report.violations.len();
        if let Some(to_uni) = font_dict.get::<Stream<'_>>(b"ToUnicode") {
            inspect_cmap_stream(&to_uni, 0, ctx)?;
        }
        if let Some(enc) = font_dict.get::<Stream<'_>>(b"Encoding") {
            inspect_cmap_stream(&enc, 0, ctx)?;
        }
        if let Some(cid_map) = font_dict.get::<Stream<'_>>(b"CIDToGIDMap") {
            ctx.verify_aux_stream(&cid_map)?;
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
        let mut max_child_height = 0usize;
        if let Some(descendants) = font_dict.get::<Array<'_>>(b"DescendantFonts") {
            for d in descendants.filter_iter::<Dict<'_>>() {
                let (_, child_h) = inspect_font_dict(&d, depth + 1, ctx)?;
                max_child_height = max_child_height.max(child_h.saturating_add(1));
            }
        }
        if is_root_font {
            let font_bytes = ctx.report.total_decoded_bytes.saturating_sub(bytes_before);
            ctx.one_time_font_bytes = ctx.one_time_font_bytes.saturating_add(font_bytes);
        }
        let new_violations = ctx.report.violations[violations_before..].to_vec();
        ctx.active_fonts.remove(&key);
        ctx.font_memo.insert(
            key,
            FontSummary {
                subtree_height: max_child_height,
                violations: new_violations,
            },
        );
        max_child_height
    };

    if font_dict
        .get::<Name<'_>>(b"Subtype")
        .is_some_and(|s| s.as_str() == "Type3")
    {
        return Ok((Some(font_dict.clone()), subtree_height));
    }

    Ok((None, subtree_height))
}

/// Resolve and memoize a Type3 font's `Type3Summary` in the caller's **current** `resources`
/// (matching `hayro-interpret/src/font/mod.rs:146-163` and `font/type3.rs:70-75`, which capture
/// the resources active when glyphs are shown rather than when `Tf` selected the font).
fn resolve_type3_summary<'a>(
    font_dict: &Dict<'a>,
    current_resources: &Resources<'a>,
    next_depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<Option<Type3Summary>> {
    let key = dict_identity(font_dict);
    let own_res = font_dict.get::<Dict<'a>>(b"Resources").map(Resources::new);
    let effective_res = own_res.as_ref().unwrap_or(current_resources);
    let t3_key: Type3Key = (key, resources_key(effective_res));

    if let Some(summary) = ctx.type3_memo.get(&t3_key).cloned() {
        return Ok(Some(summary));
    }
    if !ctx.active_type3_fonts.insert(t3_key) {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok(None);
    }
    let summary = inspect_type3_font(font_dict, effective_res, next_depth, ctx)?;
    ctx.active_type3_fonts.remove(&t3_key);
    ctx.type3_memo.insert(t3_key, summary.clone());
    Ok(Some(summary))
}

fn inspect_pattern<'a>(
    pat_name: &Name<'_>,
    resources: &Resources<'a>,
    next_depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize, usize)> {
    match resources.get_pattern(pat_name) {
        Some(Object::Stream(pat_stream)) => {
            // Hayro creates a fresh context for tiling patterns (no inherited font/stack).
            let (ops, bytes, h, _) = inspect_form_stream(
                &pat_stream,
                resources,
                next_depth,
                None,
                FormInvocationMode::TilingPattern,
                ctx,
            )?;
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
    effective_res: &Resources<'a>,
    next_depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<Type3Summary> {
    let mut summary = Type3Summary {
        max_charproc_ops: 0,
        max_charproc_bytes: 0,
        max_charproc_function_visits: 0,
        max_subtree_height: 0,
        violations: Vec::new(),
    };
    let Some(char_procs) = font_dict.get::<Dict<'a>>(b"CharProcs") else {
        return Ok(summary);
    };
    let violations_before = ctx.report.violations.len();
    // Save `ctx.function_visits` and record one-time CharProc inspection bytes into
    // `ctx.one_time_font_bytes` so one-time Type 3 inspection never inflates an enclosing
    // Form's recurring `FormSummary::function_visits` or `FormSummary::decoded_bytes`
    // (recurring execution is charged per glyph in `charge_type3_glyphs`, keeping Form
    // summaries strictly independent of traversal order).
    let visits_before_t3 = ctx.function_visits;
    let bytes_before_t3 = ctx.report.total_decoded_bytes;
    let one_time_before_t3 = ctx.one_time_font_bytes;

    for (name, _) in char_procs.entries() {
        ctx.check_cancel()?;
        if ctx.report.total_ops > ctx.limits.max_ops_per_page {
            break;
        }
        if let Some(glyph_stream) = char_procs.get::<Stream<'a>>(name.as_ref()) {
            // Per `hayro-interpret/src/font/type3.rs:34`, glyph procedures reset text state
            // and execute in a fresh `Context`.
            ctx.function_visits = visits_before_t3;
            let (ops, bytes, h, _) = inspect_form_stream(
                &glyph_stream,
                effective_res,
                next_depth,
                None,
                FormInvocationMode::Type3CharProc,
                ctx,
            )?;
            let fn_delta = ctx.function_visits.saturating_sub(visits_before_t3);
            summary.max_charproc_ops = summary.max_charproc_ops.max(ops);
            summary.max_charproc_bytes = summary.max_charproc_bytes.max(bytes);
            summary.max_charproc_function_visits =
                summary.max_charproc_function_visits.max(fn_delta);
            summary.max_subtree_height = summary.max_subtree_height.max(h);
        }
    }
    ctx.function_visits = visits_before_t3;
    let t3_total_delta = ctx
        .report
        .total_decoded_bytes
        .saturating_sub(bytes_before_t3);
    let t3_already_one_time = ctx.one_time_font_bytes.saturating_sub(one_time_before_t3);
    let t3_inspection_only = t3_total_delta.saturating_sub(t3_already_one_time);
    ctx.one_time_font_bytes = ctx.one_time_font_bytes.saturating_add(t3_inspection_only);
    summary.violations = ctx.report.violations[violations_before..].to_vec();
    Ok(summary)
}

/// Inspect a Form XObject, Tiling Pattern, SMask group, Annotation appearance, or Type3 glyph
/// stream at `depth` (>= 1).
/// Uses an active-set cycle guard AND `(obj_id, resources_key, inherited_type3_dict_id)`
/// memoization so:
/// - Cycles are flagged immediately as `XObjectDepth`.
/// - Revisiting a memoized Form checks both `depth + subtree_height > max_xobject_depth` and
///   `stack_depth + max_stack_delta > MAX_GRAPHICS_STATE_STACK`.
/// - Calling a Form N times charges BOTH `summary.ops` AND `summary.decoded_bytes` (order-
///   independently excluding one-time page-cached font loads) per invocation.
fn inspect_form_stream<'a>(
    stream: &Stream<'a>,
    parent_resources: &Resources<'a>,
    depth: usize,
    inherited_type3: Option<Dict<'a>>,
    mode: FormInvocationMode,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize, usize, usize)> {
    ctx.check_cancel()?;
    if depth > ctx.limits.max_xobject_depth {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok((0, 0, 0, 0));
    }

    let id = stream.obj_id();
    let is_indirect = id.obj_number != 0;
    if is_indirect && !ctx.active_forms.insert(id) {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok((0, 0, 0, 0));
    }

    let dict = stream.dict();
    let own_res = dict.get::<Dict<'a>>(b"Resources").map(Resources::new);
    let effective_res = own_res.as_ref().unwrap_or(parent_resources);
    let inherited_t3_id = inherited_type3.as_ref().map(dict_identity);
    let memo_key = is_indirect.then(|| (id, resources_key(effective_res), inherited_t3_id, mode));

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
            let effective_base_stack = if mode.resets_graphics_state() {
                0
            } else {
                ctx.stack_depth
            };
            if effective_base_stack.saturating_add(summary.max_stack_delta)
                > MAX_GRAPHICS_STATE_STACK
            {
                ctx.report.record(PreflightViolation::XObjectDepth);
            }
            ctx.report.total_ops = ctx.report.total_ops.saturating_add(summary.ops);
            if ctx.report.total_ops > ctx.limits.max_ops_per_page {
                ctx.report.record(PreflightViolation::OpBudget);
            }
            ctx.function_visits = ctx.function_visits.saturating_add(summary.function_visits);
            if ctx.function_visits > ctx.limits.max_ops_per_page.min(16_384) {
                ctx.report.record(PreflightViolation::OpBudget);
            }
            ctx.charge_decoded_bytes(summary.decoded_bytes);
            return Ok((
                summary.ops,
                summary.decoded_bytes,
                summary.subtree_height,
                summary.max_stack_delta,
            ));
        }
    }

    let violations_before = ctx.report.violations.len();
    let bytes_before = ctx.report.total_decoded_bytes;
    let font_bytes_before = ctx.one_time_font_bytes;
    let fn_visits_before = ctx.function_visits;
    let decoded = match decode_stream_bounded(
        stream,
        ctx.limits,
        ctx.remaining_total_bytes(),
        ctx.cancel,
        true,
        None,
    ) {
        Ok((Some(bytes), decoded_len)) => {
            if !ctx.charge_decoded_bytes(decoded_len) {
                if is_indirect {
                    ctx.active_forms.remove(&id);
                }
                return Ok((0, decoded_len, 0, 0));
            }
            bytes
        }
        Ok((None, decoded_len)) => {
            ctx.charge_decoded_bytes(decoded_len);
            Vec::new()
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
            return Ok((0, 0, 0, 0));
        }
        Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
            ctx.report.record(PreflightViolation::DecodeBudget);
            if is_indirect {
                ctx.active_forms.remove(&id);
            }
            return Ok((0, 0, 0, 0));
        }
    };

    let saved_stack = ctx.stack_depth;
    let form_frame_overhead = mode.wrapper_frames();
    ctx.stack_depth = if mode.resets_graphics_state() {
        form_frame_overhead
    } else {
        ctx.stack_depth.saturating_add(form_frame_overhead)
    };
    let (ops, _child_bytes, subtree_height, inner_stack_delta) =
        if ctx.stack_depth > MAX_GRAPHICS_STATE_STACK {
            ctx.report.record(PreflightViolation::XObjectDepth);
            (0, 0, 0, 0)
        } else {
            inspect_content_bytes(&decoded, effective_res, depth, inherited_type3, ctx)?
        };
    ctx.stack_depth = saved_stack;
    let max_stack_delta = form_frame_overhead.saturating_add(inner_stack_delta);

    // Order-independent per-invocation decoded bytes: includes own stream, child Forms, Images,
    // ICC/Indexed/Shading/Function/JBIG2Globals/Type3 CharProcs, while excluding one-time
    // page-cached font loads (which were still charged once to `ctx.report.total_decoded_bytes`).
    let one_time_fonts_here = ctx.one_time_font_bytes.saturating_sub(font_bytes_before);
    let total_bytes = ctx
        .report
        .total_decoded_bytes
        .saturating_sub(bytes_before)
        .saturating_sub(one_time_fonts_here);

    let fn_visits_here = ctx.function_visits.saturating_sub(fn_visits_before);

    if is_indirect {
        ctx.active_forms.remove(&id);
    }

    if let Some(key) = memo_key {
        if ctx.report.total_ops <= ctx.limits.max_ops_per_page
            && ctx.report.total_decoded_bytes <= ctx.limits.max_total_decompressed_bytes
            && ctx.function_visits <= ctx.limits.max_ops_per_page.min(16_384)
        {
            let new_violations = ctx.report.violations[violations_before..].to_vec();
            ctx.form_memo.insert(
                key,
                FormSummary {
                    ops,
                    decoded_bytes: total_bytes,
                    function_visits: fn_visits_here,
                    subtree_height,
                    max_stack_delta,
                    violations: new_violations,
                },
            );
        }
    }

    Ok((ops, total_bytes, subtree_height, max_stack_delta))
}

/// Inspect an Image XObject and its `/SMask` / `/Mask` image chains with active-set cycle
/// detection, depth enforcement, subtree-height memoization keyed by `(id, resources_key)`,
/// `/W`/`/H` & `/Width`/`/Height`, `/CS`/`/ColorSpace` (including named resource lookup),
/// CCITT columns/rows, JPX multi-codestream/channel caps, and `/JBIG2Globals` accounting.
/// Lists the picture when it causes a violation.
fn inspect_image_stream(
    stream: &Stream<'_>,
    resources: &Resources<'_>,
    depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize)> {
    let before = std::mem::take(&mut ctx.report.violations);
    let result = inspect_image(stream, resources, depth, ctx);
    let own = std::mem::replace(&mut ctx.report.violations, before);
    let id = stream.obj_id();
    if !own.is_empty() && id.obj_number != 0 && !ctx.report.refused_images.contains(&id) {
        ctx.report.refused_images.push(id);
    }
    for violation in own {
        ctx.report.record(violation);
    }
    result
}

fn inspect_image(
    stream: &Stream<'_>,
    resources: &Resources<'_>,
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

    let memo_key = is_indirect.then(|| (id, resources_key(resources)));
    if let Some(key) = memo_key {
        if let Some(summary) = ctx.image_memo.get(&key).cloned() {
            ctx.active_images.remove(&id);
            for v in summary.violations {
                ctx.report.record(v);
            }
            if depth.saturating_add(summary.subtree_height) > ctx.limits.max_xobject_depth {
                ctx.report.record(PreflightViolation::XObjectDepth);
            }
            ctx.function_visits = ctx.function_visits.saturating_add(summary.function_visits);
            if ctx.function_visits > ctx.limits.max_ops_per_page.min(16_384) {
                ctx.report.record(PreflightViolation::OpBudget);
            }
            ctx.charge_decoded_bytes(summary.decoded_bytes);
            return Ok((summary.decoded_bytes, summary.subtree_height));
        }
    }

    let violations_before = ctx.report.violations.len();
    let bytes_before = ctx.report.total_decoded_bytes;
    let fn_visits_before = ctx.function_visits;
    let dict = stream.dict();
    let (iw, ih) = declared_size(dict);
    if iw.saturating_mul(ih) > ctx.limits.max_image_pixels as u64 {
        ctx.report.record(PreflightViolation::ImageTooLarge);
        if let Some(key) = memo_key {
            ctx.active_images.remove(&id);
            ctx.image_memo.insert(
                key,
                ImageSummary {
                    decoded_bytes: 0,
                    function_visits: 0,
                    subtree_height: 0,
                    violations: vec![PreflightViolation::ImageTooLarge],
                },
            );
        }
        return Ok((0, 0));
    }

    // Inspect image `/CS` or `/ColorSpace` (including named resource lookup matching hayro #1311).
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

    // Verify stream decompression budgets + CCITT columns*rows + JPX/JBIG2 real header dimensions + JBIG2Globals.
    match decode_stream_bounded(
        stream,
        ctx.limits,
        ctx.remaining_total_bytes(),
        ctx.cancel,
        false,
        Some((iw, ih)),
    ) {
        Ok((_, decoded_len)) => {
            ctx.charge_decoded_bytes(decoded_len);
        }
        Err(StreamDecodeErr::Cancelled) => {
            if is_indirect {
                ctx.active_images.remove(&id);
            }
            return Err(Error::Cancelled);
        }
        Err(StreamDecodeErr::ImageTooLarge) => {
            ctx.report.record(PreflightViolation::ImageTooLarge);
        }
        Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
            ctx.report.record(PreflightViolation::DecodeBudget);
        }
    }

    // Inspect optional soft mask (`/SMask`) and explicit image mask (`/Mask`) streams with depth+1.
    // Check `get_ref` against `active_images` BEFORE resolving via `dict.get::<Stream>` because
    // `hayro-syntax`'s `IndirectObject::read` silently returns `None` on indirect parent-chain cycles.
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
            let (_, mh) = inspect_image_stream(&mask_stream, resources, depth + 1, ctx)?;
            max_child_height = max_child_height.max(mh + 1);
        }
    }

    let total_bytes = ctx.report.total_decoded_bytes.saturating_sub(bytes_before);
    let fn_visits_here = ctx.function_visits.saturating_sub(fn_visits_before);
    if let Some(key) = memo_key {
        ctx.active_images.remove(&id);
        let new_violations = ctx.report.violations[violations_before..].to_vec();
        ctx.image_memo.insert(
            key,
            ImageSummary {
                decoded_bytes: total_bytes,
                function_visits: fn_visits_here,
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
    let bytes_before = ctx.report.total_decoded_bytes;
    let dict = stream.dict();
    let (iw, ih) = declared_size(dict);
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
        Some((iw, ih)),
    ) {
        Ok((_, decoded_len)) => {
            ctx.charge_decoded_bytes(decoded_len);
        }
        Err(StreamDecodeErr::Cancelled) => return Err(Error::Cancelled),
        Err(StreamDecodeErr::ImageTooLarge) => {
            ctx.report.record(PreflightViolation::ImageTooLarge);
        }
        Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
            ctx.report.record(PreflightViolation::DecodeBudget);
        }
    }
    Ok(ctx.report.total_decoded_bytes.saturating_sub(bytes_before))
}

/// The width and height that a picture says it has.
///
/// `hayro-interpret/src/x_object/image.rs:108-109` checks `/W` & `/H` before `/Width` & `/Height`.
/// The larger of the short and the long key counts, so neither can spoof a smaller dimension.
pub(crate) fn declared_size(picture: &Dict<'_>) -> (u64, u64) {
    let side = |short: &[u8], long: &[u8]| {
        let short = picture.get::<i64>(short).unwrap_or(0);
        let long = picture.get::<i64>(long).unwrap_or(0);
        short.max(long).max(0) as u64
    };
    (side(b"W", b"Width"), side(b"H", b"Height"))
}

/// How many bytes the pixels of a picture of this size need, each row with one more for its
/// predictor. A blank page packs a thousand times smaller, so for a picture this is allowed
/// whatever the ratio. It is never more than a JPEG with four colours may have: a very large
/// blank picture with 16 bits for each colour needs more, and can still be refused. In RGB that
/// begins at two thirds of the pixel limit, in CMYK at half of it.
fn picture_bytes(picture: &Dict<'_>, (width, height): (u64, u64), limits: Limits) -> usize {
    let most = limits.max_image_pixels as u64;
    if width.saturating_mul(height) > most {
        return 0;
    }
    let is_mask = [b"IM".as_slice(), b"ImageMask"]
        .iter()
        .any(|key| picture.get::<bool>(*key) == Some(true));
    let bits = if is_mask {
        1
    } else {
        let bits = picture.get::<i64>(b"BPC");
        let bits = bits.or_else(|| picture.get::<i64>(b"BitsPerComponent"));
        colors_of(picture) * bits.unwrap_or(8).clamp(1, 16) as u64
    };
    let row = width.saturating_mul(bits).div_ceil(8).saturating_add(1);
    let all = row.saturating_mul(height).min(most.saturating_mul(4));
    usize::try_from(all).unwrap_or(usize::MAX)
}

/// How many numbers a pixel of this picture has. Four when it is not clear.
fn colors_of(picture: &Dict<'_>) -> u64 {
    let named = |name: &[u8]| match name {
        b"DeviceGray" | b"G" | b"CalGray" | b"Indexed" | b"I" | b"Separation" => 1,
        b"DeviceRGB" | b"RGB" | b"CalRGB" | b"Lab" => 3,
        _ => 4,
    };
    let space = picture.get::<Object<'_>>(b"CS");
    match space.or_else(|| picture.get::<Object<'_>>(b"ColorSpace")) {
        Some(Object::Name(name)) => named(&name),
        Some(Object::Array(list)) => {
            let mut list = list.iter::<Object<'_>>();
            match (list.next(), list.next()) {
                (Some(Object::Name(kind)), Some(Object::Array(inks)))
                    if *kind == *b"DeviceN" =>
                {
                    inks.raw_iter().take(32).count() as u64
                }
                (Some(Object::Name(kind)), Some(Object::Stream(profile)))
                    if *kind == *b"ICCBased" =>
                {
                    let count = profile.dict().get::<i64>(b"N");
                    count.unwrap_or(4).clamp(1, 4) as u64
                }
                (Some(Object::Name(kind)), _) => named(&kind),
                _ => 4,
            }
        }
        _ => 4,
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

/// Single shared filter-selection implementation matching `hayro-syntax/src/object/stream.rs:59-107`
/// (`Name` `/F` -> `/Filter` first, then `Array` `/F` -> `/Filter`, advancing `/DP`/`/DecodeParms`
/// positionally for every listed filter entry). Returns `(recognized_filters, has_unknown_or_invalid)`.
fn inspect_stream_filters<'a>(dict: &Dict<'a>) -> (Vec<(Filter, Dict<'a>)>, bool) {
    let mut out = Vec::new();
    let mut has_unknown = false;

    if let Some(name) = dict
        .get::<Name<'_>>(b"F")
        .or_else(|| dict.get::<Name<'_>>(b"Filter"))
    {
        if let Some(filter) = filter_from_name(&name) {
            let params = dict
                .get::<Dict<'a>>(b"DP")
                .or_else(|| dict.get::<Dict<'a>>(b"DecodeParms"))
                .unwrap_or_default();
            out.push((filter, params));
            return (out, false);
        }
        has_unknown = true;
    }

    if let Some(filters) = dict
        .get::<Array<'a>>(b"F")
        .or_else(|| dict.get::<Array<'a>>(b"Filter"))
    {
        let mut params_iter = dict
            .get::<Array<'a>>(b"DP")
            .or_else(|| dict.get::<Array<'a>>(b"DecodeParms"))
            .map(|a| a.iter::<Object<'a>>());

        for item in filters.iter::<Object<'a>>() {
            let params = params_iter
                .as_mut()
                .and_then(|p| p.next())
                .and_then(|p| p.into_dict())
                .unwrap_or_default();
            match item {
                Object::Name(name) => {
                    if let Some(filter) = filter_from_name(&name) {
                        out.push((filter, params));
                    } else {
                        has_unknown = true;
                    }
                }
                _ => {
                    // Match `hayro-syntax/src/object/stream.rs:82` (`filters.iter::<Name>()`),
                    // which terminates at the first non-Name entry, while keeping `has_unknown`
                    // set so encrypted ObjStm classification still fails closed.
                    has_unknown = true;
                    break;
                }
            }
        }
        return (out, has_unknown);
    }

    // Any other non-null, non-external-stream value under `/F` or `/Filter` is flagged unknown.
    for key in [b"F".as_slice(), b"Filter"] {
        if let Some(obj) = dict.get::<Object<'_>>(key) {
            let is_external = key == b"F" && matches!(obj, Object::String(_) | Object::Dict(_));
            if !is_external && !matches!(obj, Object::Null(_) | Object::Name(_) | Object::Array(_))
            {
                has_unknown = true;
            }
        }
    }

    (out, has_unknown)
}

fn extract_filters_and_params<'a>(dict: &Dict<'a>) -> Vec<(Filter, Dict<'a>)> {
    inspect_stream_filters(dict).0
}

/// Whether the stream is packed in a way that is not known here, so that its unpacked bytes
/// would not be its content.
pub(crate) fn has_unknown_filter(dict: &Dict<'_>) -> bool {
    // Missing settings are no reason: only the names say how it is packed.
    let lost = |key: &[u8]| {
        dict.get::<Array<'_>>(key)
            .is_some_and(|names| names.raw_iter().count() != names.iter::<Object<'_>>().count())
    };
    inspect_stream_filters(dict).1 || lost(b"F") || lost(b"Filter")
}

pub(crate) fn has_unresolved_filter_or_params(dict: &Dict<'_>) -> bool {
    for key in [b"F".as_slice(), b"Filter", b"DP", b"DecodeParms"] {
        if !dict.contains_key(key) {
            continue;
        }
        let Some(obj) = dict.get::<Object<'_>>(key) else {
            // Present key that failed to resolve (e.g. indirect reference in pre-open dummy context).
            return true;
        };
        if key == b"F" && matches!(obj, Object::String(_) | Object::Dict(_)) {
            continue;
        }
        if let Object::Array(arr) = obj {
            let raw_count = arr.raw_iter().count();
            let resolved_count = arr.iter::<Object<'_>>().count();
            if raw_count != resolved_count {
                return true;
            }
        }
    }
    false
}

/// Unified filter classification for pre-open encrypted object-stream gating, built directly on
/// [`inspect_stream_filters`] and [`has_unresolved_filter_or_params`] so encrypted classification
/// and bounded decoding cannot diverge on mixed `/F` and `/Filter` representations.
pub(crate) fn has_non_crypt_or_unresolved_filter(dict: &Dict<'_>) -> bool {
    if has_unresolved_filter_or_params(dict) {
        return true;
    }
    let (filters, has_unknown) = inspect_stream_filters(dict);
    has_unknown || filters.iter().any(|(f, _)| *f != Filter::Crypt)
}

/// Whether the dictionary says that the content is in another file. `hayro` reads the bytes that
/// are here all the same, and without a limit.
pub(crate) fn is_external(dict: &Dict<'_>) -> bool {
    let file = dict.get::<Object<'_>>(b"F");
    matches!(file, Some(Object::String(_) | Object::Dict(_)))
}

pub(crate) fn decode_stream_bounded(
    stream: &Stream<'_>,
    limits: Limits,
    remaining_total: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
    image_dims: Option<(u64, u64)>,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    let raw = stream.raw_data();
    decode_raw_bytes_bounded(
        raw.as_ref(),
        stream.dict(),
        limits,
        remaining_total,
        cancel,
        keep_output,
        image_dims,
    )
}

/// What a drawing consists of, or `None` when it cannot be read or is too much for `limits`.
pub(crate) fn drawing_data(stream: &Stream<'_>, limits: Limits) -> Option<Vec<u8>> {
    let most = limits.max_total_decompressed_bytes;
    let read = decode_stream_bounded(stream, limits, most, None, true, None);
    read.ok()?.0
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
    image_dims: Option<(u64, u64)>,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    decode_raw_bytes_bounded_inner(
        raw,
        dict,
        limits,
        remaining_total,
        cancel,
        keep_output,
        image_dims,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_raw_bytes_bounded_inner(
    raw: &[u8],
    dict: &Dict<'_>,
    limits: Limits,
    remaining_total: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
    image_dims: Option<(u64, u64)>,
    allow_jbig2: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(StreamDecodeErr::Cancelled);
    }
    // External streams (`/F` as string or dict) are blocked and never decoded.
    if is_external(dict) {
        return Ok((keep_output.then(Vec::new), 0));
    }
    if has_unresolved_filter_or_params(dict) {
        return Err(StreamDecodeErr::Malformed);
    }

    let raw_len = raw.len();
    let ratio_cap = expansion_limit(raw_len, limits);
    let own_cap = image_dims.map_or(0, |size| picture_bytes(dict, size, limits));
    let hard_cap = limits.max_stream_bytes.min(ratio_cap).max(own_cap).min(remaining_total);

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
                    (
                        if keep_output || !is_last {
                            Some(unpredicted)
                        } else {
                            None
                        },
                        l,
                    )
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
                    (
                        if keep_output || !is_last {
                            Some(unpredicted)
                        } else {
                            None
                        },
                        l,
                    )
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
                if !is_last {
                    return Err(StreamDecodeErr::Malformed);
                }
                if input.len() > hard_cap {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                let (w, h, ch) =
                    parse_jpx_dimensions(input).ok_or(StreamDecodeErr::ImageTooLarge)?;
                let pixels = (w as u64).saturating_mul(h as u64);
                let max_px = limits.max_image_pixels as u64;
                if pixels > max_px
                    || pixels.saturating_mul(u64::from(ch)) > max_px.saturating_mul(4)
                {
                    return Err(StreamDecodeErr::ImageTooLarge);
                }
                return Ok((None, input.len()));
            }
            Filter::Jbig2Decode => {
                if !is_last || !allow_jbig2 {
                    return Err(StreamDecodeErr::Malformed);
                }
                if input.len() > hard_cap {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                let mut total_len = input.len();
                if let Some(globals) = params.get::<Stream<'_>>(b"JBIG2Globals") {
                    let g_raw = globals.raw_data();
                    let (_, globals_len) = decode_raw_bytes_bounded_inner(
                        g_raw.as_ref(),
                        globals.dict(),
                        limits,
                        remaining_total.saturating_sub(total_len),
                        cancel,
                        false,
                        None,
                        false,
                    )?;
                    total_len = total_len.saturating_add(globals_len);
                    if total_len > remaining_total {
                        return Err(StreamDecodeErr::BudgetExceeded);
                    }
                }
                let (w, h) = parse_jbig2_dimensions(input).ok_or(StreamDecodeErr::ImageTooLarge)?;
                if (w as u64).saturating_mul(h as u64) > limits.max_image_pixels as u64 {
                    return Err(StreamDecodeErr::ImageTooLarge);
                }
                return Ok((None, total_len));
            }
            Filter::CcittFaxDecode => {
                if !is_last {
                    return Err(StreamDecodeErr::Malformed);
                }
                if input.len() > hard_cap {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                // Match `hayro-syntax/src/filter/ccitt.rs:18-25`: allocates `Columns * rows` bytes
                // up front where `Columns` defaults to 1728 and `rows` uses image height if > 0,
                // else `/DecodeParms /Rows`. Fail closed if rows == 0 or allocation exceeds pixel cap.
                let columns = if params.contains_key(b"Columns") {
                    params
                        .get::<i64>(b"Columns")
                        .and_then(|v| u64::try_from(v).ok())
                        .filter(|&v| v > 0)
                        .ok_or(StreamDecodeErr::ImageTooLarge)?
                } else {
                    1728u64
                };
                let img_h = image_dims.map(|(_, h)| h).unwrap_or(0);
                let param_rows = params
                    .get::<i64>(b"Rows")
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                let rows = if img_h > 0 { img_h } else { param_rows };
                if rows == 0
                    || columns
                        .checked_mul(rows)
                        .is_none_or(|px| px > limits.max_image_pixels as u64)
                {
                    return Err(StreamDecodeErr::ImageTooLarge);
                }
                return Ok((None, input.len()));
            }
            Filter::DctDecode => {
                if !is_last {
                    return Err(StreamDecodeErr::Malformed);
                }
                if input.len() > hard_cap {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                let (w, h, ch) =
                    parse_jpeg_sof_dimensions(input).ok_or(StreamDecodeErr::ImageTooLarge)?;
                let pixels = (w as u64).saturating_mul(h as u64);
                let max_px = limits.max_image_pixels as u64;
                if pixels > max_px
                    || pixels.saturating_mul(u64::from(ch)) > max_px.saturating_mul(4)
                {
                    return Err(StreamDecodeErr::ImageTooLarge);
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
                let num_comp = columns
                    .saturating_mul(colors)
                    .min(row.len().saturating_mul(per_byte));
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

/// Parse real `(max_width, max_height, max_channels)` from a JPEG 2000 codestream
/// (`FF 4F FF 51` SIZ marker) or JP2/JPX box container (scanning ALL `jp2h`/`ihdr` and `jp2c`
/// codestream boxes because `hayro-jpeg2000` uses the final parsed codestream). Fails closed
/// (`None`) if any `jp2c` box is unparseable, if the 256-box cap is hit before EOF, or if no
/// codestream dimensions can be verified.
fn parse_jpx_dimensions(data: &[u8]) -> Option<(u32, u32, u16)> {
    // Case 1: Raw JPEG 2000 codestream starting with SOC (0xFF4F) + SIZ (0xFF51).
    if data.starts_with(&[0xFF, 0x4F]) {
        return parse_j2k_codestream_siz(data);
    }
    // Case 2: JP2 / JPX ISO-BMFF box container (`00 00 00 0C 6A 50 20 20`).
    let mut pos = 0usize;
    let mut max_w = 0u32;
    let mut max_h = 0u32;
    let mut max_ch = 0u16;
    let mut saw_codestream = false;
    let mut boxes = 0usize;
    while pos + 8 <= data.len() {
        if boxes >= 256 {
            // Do not allow an uninspected trailing `jp2c` box past the box cap.
            return None;
        }
        boxes += 1;
        let lbox =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let tbox = &data[pos + 4..pos + 8];
        let (hdr_len, box_end) = if lbox == 0 {
            (8usize, data.len())
        } else if lbox == 1 {
            if pos + 16 > data.len() {
                return None;
            }
            let xl = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().ok()?);
            let xl_usize = usize::try_from(xl).ok()?;
            if xl_usize < 16 {
                return None;
            }
            (16usize, pos.checked_add(xl_usize)?.min(data.len()))
        } else if lbox >= 8 {
            (8usize, pos.checked_add(lbox)?.min(data.len()))
        } else {
            return None;
        };
        let payload = data.get(pos + hdr_len..box_end)?;
        if tbox == b"jp2h" {
            let mut sub = 0usize;
            let mut sub_boxes = 0usize;
            while sub + 8 <= payload.len() {
                if sub_boxes >= 256 {
                    return None;
                }
                sub_boxes += 1;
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
                    return None;
                };
                if st == b"ihdr" && s_end >= sub + 16 {
                    let h = u32::from_be_bytes(payload[sub + 8..sub + 12].try_into().ok()?);
                    let w = u32::from_be_bytes(payload[sub + 12..sub + 16].try_into().ok()?);
                    let nc = if s_end >= sub + 18 {
                        u16::from_be_bytes(payload[sub + 16..sub + 18].try_into().ok()?)
                    } else {
                        1
                    };
                    max_w = max_w.max(w);
                    max_h = max_h.max(h);
                    max_ch = max_ch.max(nc);
                } else if st == b"pclr" {
                    // ISO/IEC 15444-1 §I.5.3.4: NE (u16 BE) at +8..+10, NPC (u8) at +10.
                    if s_end < sub + 11 {
                        return None;
                    }
                    let npc = u16::from(payload[sub + 10]);
                    if npc == 0 {
                        return None;
                    }
                    max_ch = max_ch.max(npc);
                }
                if s_end <= sub {
                    return None;
                }
                sub = s_end;
            }
        } else if tbox == b"pclr" {
            if payload.len() < 3 {
                return None;
            }
            let npc = u16::from(payload[2]);
            if npc == 0 {
                return None;
            }
            max_ch = max_ch.max(npc);
        } else if tbox == b"jp2c" {
            let (cw, ch, cch) = parse_j2k_codestream_siz(payload)?;
            max_w = max_w.max(cw);
            max_h = max_h.max(ch);
            max_ch = max_ch.max(cch);
            saw_codestream = true;
        }
        if box_end <= pos {
            return None;
        }
        pos = box_end;
    }
    (saw_codestream && max_w > 0 && max_h > 0 && max_ch > 0).then_some((max_w, max_h, max_ch))
}

/// Parse real `(max_width, max_height, max_channels)` from JPEG SOF0–SOF15 frame headers
/// (stopping at SOS/EOI, capped at 1024 markers). Fails closed (`None`) if no valid SOF frame
/// is found, if height is 0 (DNL), or if markers are truncated/excessive.
fn parse_jpeg_sof_dimensions(data: &[u8]) -> Option<(u32, u32, u16)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    let mut markers = 0usize;
    let mut max_w = 0u32;
    let mut max_h = 0u32;
    let mut max_ch = 0u16;
    let mut saw_sof = false;

    while pos < data.len() {
        if markers >= 1024 {
            return None;
        }
        // Advance to marker prefix `0xFF` (some JPEGs include fill bytes before markers).
        while pos < data.len() && data[pos] != 0xFF {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            break;
        }
        let marker = data[pos];
        pos += 1;
        markers += 1;

        match marker {
            // Standalone markers with no payload length.
            0x00 | 0x01 | 0xD0..=0xD8 => continue,
            // EOI or SOS (start of entropy-coded scan).
            0xD9 | 0xDA => break,
            _ => {}
        }

        if pos + 2 > data.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > data.len() {
            return None;
        }
        // SOF0..SOF15 (excluding DHT 0xC4, JPG 0xC8, DAC 0xCC).
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            if seg_len < 8 {
                return None;
            }
            let h = u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as u32;
            let w = u16::from_be_bytes([data[pos + 5], data[pos + 6]]) as u32;
            let nc = u16::from(data[pos + 7]);
            if w == 0 || h == 0 || nc == 0 {
                return None;
            }
            max_w = max_w.max(w);
            max_h = max_h.max(h);
            max_ch = max_ch.max(nc);
            saw_sof = true;
        }
        pos += seg_len;
    }

    (saw_sof && max_w > 0 && max_h > 0 && max_ch > 0).then_some((max_w, max_h, max_ch))
}

fn parse_j2k_codestream_siz(data: &[u8]) -> Option<(u32, u32, u16)> {
    // SOC (FF 4F) followed by SIZ (FF 51), Lsiz (2), Rsiz (2),
    // Xsiz (4), Ysiz (4), XOsiz (4), YOsiz (4), XTsiz (4), YTsiz (4),
    // XTOsiz (4), YTOsiz (4), Csiz (2).
    if data.len() < 42 || data[0] != 0xFF || data[1] != 0x4F || data[2] != 0xFF || data[3] != 0x51 {
        return None;
    }
    let xsiz = u32::from_be_bytes(data[8..12].try_into().ok()?);
    let ysiz = u32::from_be_bytes(data[12..16].try_into().ok()?);
    let xosiz = u32::from_be_bytes(data[16..20].try_into().ok()?);
    let yosiz = u32::from_be_bytes(data[20..24].try_into().ok()?);
    let csiz = u16::from_be_bytes(data[40..42].try_into().ok()?);
    let w = xsiz.checked_sub(xosiz)?;
    let h = ysiz.checked_sub(yosiz)?;
    (w > 0 && h > 0 && csiz > 0).then_some((w, h, csiz))
}

/// Parse real `(max_width, max_height)` across ALL Page Information segments (type 48) in
/// embedded JBIG2 segment headers (ITU-T T.88 §7.2 / §7.4.8), independent of segment-number
/// sorting order in `hayro-jbig2`. Fails closed (`None`) if the 1024-segment cap is reached
/// before EOF/End-of-File segment 51, if height is unbounded (`0xFFFF_FFFF` without a bounding
/// End-of-Stripe), or if headers cannot be parsed.
fn parse_jbig2_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut pos = 0usize;
    let mut segs = 0usize;
    let mut max_w: u32 = 0;
    let mut max_h: u32 = 0;
    let mut saw_page_info = false;
    let mut saw_unbounded_height = false;
    let mut max_stripe_y: u32 = 0;

    while pos + 6 <= data.len() {
        if segs >= 1024 {
            // Do not allow an uninspected Page Information segment past the segment cap.
            return None;
        }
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
            let long_count =
                u32::from_be_bytes(data.get(pos..pos + 4)?.try_into().ok()?) & 0x1FFF_FFFF;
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
            // Take the maximum across all Page Information segments regardless of segment ordering.
            let w = u32::from_be_bytes(seg_data[0..4].try_into().ok()?);
            let h = u32::from_be_bytes(seg_data[4..8].try_into().ok()?);
            saw_page_info = true;
            max_w = max_w.max(w);
            if h == 0xFFFF_FFFF {
                saw_unbounded_height = true;
            } else {
                max_h = max_h.max(h);
            }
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

    if !saw_page_info {
        return None;
    }
    let final_h = if saw_unbounded_height {
        if max_stripe_y > 0 {
            max_h.max(max_stripe_y)
        } else {
            return None;
        }
    } else {
        max_h
    };
    (max_w > 0 && final_h > 0).then_some((max_w, final_h))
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
    let mut saw_eod = false;

    while i < data.len() {
        steps += 1;
        if steps.is_multiple_of(1024) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StreamDecodeErr::Cancelled);
        }
        let len_byte = data[i];
        i += 1;
        if len_byte == 128 {
            saw_eod = true;
            break;
        } else if len_byte < 128 {
            let count = (len_byte as usize) + 1;
            let end = i.checked_add(count).ok_or(StreamDecodeErr::Malformed)?;
            if end > data.len() {
                return Err(StreamDecodeErr::Malformed);
            }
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
                return Err(StreamDecodeErr::Malformed);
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

    if !saw_eod {
        return Err(StreamDecodeErr::Malformed);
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
            report
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "single-stream Flate bomb must trigger DecodeBudget: {report:?}"
        );

        // 2. Multi-stream /Contents array exceeding combined expansion ratio.
        //    Each half alone stays below the floor.
        let half = vec![b' '; 70 * 1024];
        assert!(half.len() < EXPANSION_RATIO_FLOOR_BYTES);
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
            report2
                .violations
                .contains(&PreflightViolation::DecodeBudget),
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
        let rep_cyc =
            preflight_page(&doc_cyc.raw_pdf().pages()[0], doc_cyc.limits(), None).unwrap();
        assert!(
            rep_cyc
                .violations
                .contains(&PreflightViolation::XObjectDepth),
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
        let rep_ann =
            preflight_page(&doc_ann.raw_pdf().pages()[0], doc_ann.limits(), None).unwrap();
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
        let rep_icc =
            preflight_page(&doc_icc.raw_pdf().pages()[0], doc_icc.limits(), None).unwrap();
        assert!(
            rep_icc
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "ICC profile Flate bomb must trigger DecodeBudget: {rep_icc:?}"
        );

        // 4. JPX image declaring /Width 1 /Height 1 whose real J2K SIZ header is 20000x20000 -> ImageTooLarge!
        let mut j2k = vec![0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x2F, 0x00, 0x00];
        j2k.extend_from_slice(&20_000u32.to_be_bytes()); // Xsiz
        j2k.extend_from_slice(&20_000u32.to_be_bytes()); // Ysiz
        j2k.extend_from_slice(&0u32.to_be_bytes()); // XOsiz
        j2k.extend_from_slice(&0u32.to_be_bytes()); // YOsiz
        j2k.extend_from_slice(&20_000u32.to_be_bytes()); // XTsiz
        j2k.extend_from_slice(&20_000u32.to_be_bytes()); // YTsiz
        j2k.extend_from_slice(&0u32.to_be_bytes()); // XTOsiz
        j2k.extend_from_slice(&0u32.to_be_bytes()); // YTOsiz
        j2k.extend_from_slice(&3u16.to_be_bytes()); // Csiz (3 channels)
        assert_eq!(parse_jpx_dimensions(&j2k), Some((20_000, 20_000, 3)));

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
        let rep_jpx =
            preflight_page(&doc_jpx.raw_pdf().pages()[0], doc_jpx.limits(), None).unwrap();
        assert!(
            rep_jpx
                .violations
                .contains(&PreflightViolation::ImageTooLarge),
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
        let mut r = hayro_syntax::reader::Reader::new(
            b"<< /Predictor 12 /Columns 3 /Colors 1 /BitsPerComponent 8 >>",
        );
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
            rep_rep
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "repeated Form Do calls must charge decoded bytes per invocation: {rep_rep:?}"
        );

        // JBIG2 Page Information segment (type 48) reporting 20000x20000 overrides spoofed /Width 1.
        let mut jbig2 = Vec::new();
        jbig2.extend_from_slice(&0u32.to_be_bytes()); // segment 0
        jbig2.push(48); // flags: type 48 (Page Information), 1B page assoc
        jbig2.push(0); // 0 referred-to segments
        jbig2.push(1); // page association = 1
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
            rep_gs
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "/ExtGState /Font /ToUnicode Flate bomb must trigger DecodeBudget: {rep_gs:?}"
        );
    }

    fn make_j2k_siz(w: u32, h: u32, channels: u16) -> Vec<u8> {
        let mut j2k = vec![0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x2F, 0x00, 0x00];
        j2k.extend_from_slice(&w.to_be_bytes());
        j2k.extend_from_slice(&h.to_be_bytes());
        j2k.extend_from_slice(&0u32.to_be_bytes());
        j2k.extend_from_slice(&0u32.to_be_bytes());
        j2k.extend_from_slice(&w.to_be_bytes());
        j2k.extend_from_slice(&h.to_be_bytes());
        j2k.extend_from_slice(&0u32.to_be_bytes());
        j2k.extend_from_slice(&0u32.to_be_bytes());
        j2k.extend_from_slice(&channels.to_be_bytes());
        j2k
    }

    fn make_jbig2_page_info(seg_num: u32, w: u32, h: u32) -> Vec<u8> {
        let mut seg = Vec::new();
        seg.extend_from_slice(&seg_num.to_be_bytes());
        seg.push(48); // type 48 = Page Information
        seg.push(0); // 0 referred segments
        seg.push(1); // page association = 1
        seg.extend_from_slice(&19u32.to_be_bytes());
        seg.extend_from_slice(&w.to_be_bytes());
        seg.extend_from_slice(&h.to_be_bytes());
        seg.extend_from_slice(&[0u8; 11]);
        seg
    }

    #[test]
    fn round6_image_wh_named_cs_ccitt_jpx_jbig2_and_strict_rle() {
        // 1. Image XObject spoofing /W 60000 /H 60000 alongside /Width 1 /Height 1 -> ImageTooLarge.
        let mut wh_pdf = WPdf::new();
        wh_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        wh_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = wh_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
        }
        wh_pdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut img = wh_pdf.stream(WRef::new(5), &[0u8; 4]);
            img.pair(WName(b"Type"), WName(b"XObject"));
            img.pair(WName(b"Subtype"), WName(b"Image"));
            img.pair(WName(b"W"), 60_000i32);
            img.pair(WName(b"H"), 60_000i32);
            img.pair(WName(b"Width"), 1i32);
            img.pair(WName(b"Height"), 1i32);
            img.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
            img.pair(WName(b"BitsPerComponent"), 8i32);
        }
        let doc_wh = Document::open(wh_pdf.finish(), Limits::attachment()).unwrap();
        let rep_wh = preflight_page(&doc_wh.raw_pdf().pages()[0], doc_wh.limits(), None).unwrap();
        assert!(rep_wh
            .violations
            .contains(&PreflightViolation::ImageTooLarge));

        // 2. Image XObject with named `/CS /CSBomb` resolving through resources to an ICC Flate bomb.
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b'A'; 200 * 1024], 6);
        let mut ncs_pdf = WPdf::new();
        ncs_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        ncs_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = ncs_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut res = p.resources();
            res.x_objects().pair(WName(b"Im"), WRef::new(5));
            res.color_spaces()
                .insert(WName(b"CSBomb"))
                .array()
                .item(WName(b"ICCBased"))
                .item(WRef::new(6));
        }
        ncs_pdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut img = ncs_pdf.stream(WRef::new(5), &[0u8; 4]);
            img.pair(WName(b"Type"), WName(b"XObject"));
            img.pair(WName(b"Subtype"), WName(b"Image"));
            img.pair(WName(b"Width"), 2i32);
            img.pair(WName(b"Height"), 2i32);
            img.pair(WName(b"CS"), WName(b"CSBomb"));
            img.pair(WName(b"BitsPerComponent"), 8i32);
        }
        {
            let mut icc = ncs_pdf.stream(WRef::new(6), &bomb);
            icc.pair(WName(b"N"), 3i32);
            icc.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc_ncs = Document::open(ncs_pdf.finish(), Limits::attachment()).unwrap();
        let rep_ncs =
            preflight_page(&doc_ncs.raw_pdf().pages()[0], doc_ncs.limits(), None).unwrap();
        assert!(rep_ncs
            .violations
            .contains(&PreflightViolation::DecodeBudget));

        // 3. CCITT `/Columns 100000` with `/Width 1 /Height 1000000` -> ImageTooLarge.
        let mut cc_pdf = WPdf::new();
        cc_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        cc_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = cc_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
        }
        cc_pdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut img = cc_pdf.stream(WRef::new(5), &[0u8; 8]);
            img.pair(WName(b"Type"), WName(b"XObject"));
            img.pair(WName(b"Subtype"), WName(b"Image"));
            img.pair(WName(b"Width"), 1i32);
            img.pair(WName(b"Height"), 1_000_000i32);
            img.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
            img.pair(WName(b"BitsPerComponent"), 1i32);
            img.filter(pdf_writer::Filter::CcittFaxDecode);
            img.insert(WName(b"DecodeParms"))
                .dict()
                .pair(WName(b"Columns"), 100_000i32);
        }
        let doc_cc = Document::open(cc_pdf.finish(), Limits::attachment()).unwrap();
        let rep_cc = preflight_page(&doc_cc.raw_pdf().pages()[0], doc_cc.limits(), None).unwrap();
        assert!(rep_cc
            .violations
            .contains(&PreflightViolation::ImageTooLarge));

        // 4. JP2 container with small first `jp2c` (1x1) and giant final `jp2c` (20000x20000).
        let small_cs = make_j2k_siz(1, 1, 3);
        let big_cs = make_j2k_siz(20_000, 20_000, 3);
        let mut jp2 = Vec::new();
        for cs in [&small_cs, &big_cs] {
            jp2.extend_from_slice(&((cs.len() + 8) as u32).to_be_bytes());
            jp2.extend_from_slice(b"jp2c");
            jp2.extend_from_slice(cs);
        }
        assert_eq!(parse_jpx_dimensions(&jp2), Some((20_000, 20_000, 3)));

        // High-channel JPX (2000x2000 x 255 channels > max_image_pixels * 4).
        let hi_ch = make_j2k_siz(2_000, 2_000, 255);
        assert_eq!(parse_jpx_dimensions(&hi_ch), Some((2_000, 2_000, 255)));

        // 5. JBIG2 multi Page Information segments: #0 giant followed by #1 tiny -> keeps max!
        let mut jb2_multi = make_jbig2_page_info(0, 65_535, 65_535);
        jb2_multi.extend_from_slice(&make_jbig2_page_info(1, 1, 1));
        assert_eq!(parse_jbig2_dimensions(&jb2_multi), Some((65_535, 65_535)));

        // JBIG2 exceeding 1024-segment cap fails closed (`None`).
        let mut jb2_many = Vec::new();
        for i in 0u32..1025 {
            jb2_many.extend_from_slice(&make_jbig2_page_info(i, 10, 10));
        }
        assert_eq!(parse_jbig2_dimensions(&jb2_many), None);

        // 6. Strict RunLengthDecode: truncated runs & missing EOD fail closed (`Malformed`).
        assert_eq!(
            rle_decode_bounded(&[5, 1, 2], 1024, None, true),
            Err(StreamDecodeErr::Malformed)
        );
        assert_eq!(
            rle_decode_bounded(&[250], 1024, None, true),
            Err(StreamDecodeErr::Malformed)
        );
        assert_eq!(
            rle_decode_bounded(&[0, 42], 1024, None, true),
            Err(StreamDecodeErr::Malformed)
        );
        assert_eq!(
            rle_decode_bounded(&[0, 42, 128], 1024, None, true),
            Ok((Some(vec![42]), 1))
        );

        // 7. Trailing filter after DCTDecode fails closed (`DecodeBudget`).
        let mut tr_pdf = WPdf::new();
        tr_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        tr_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = tr_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
        }
        tr_pdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut img = tr_pdf.stream(WRef::new(5), &[0xFF, 0xD8, 0xFF, 0xD9]);
            img.pair(WName(b"Type"), WName(b"XObject"));
            img.pair(WName(b"Subtype"), WName(b"Image"));
            img.pair(WName(b"Width"), 1i32);
            img.pair(WName(b"Height"), 1i32);
            img.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
            img.pair(WName(b"BitsPerComponent"), 8i32);
            img.insert(WName(b"Filter"))
                .array()
                .item(WName(b"DCTDecode"))
                .item(WName(b"FlateDecode"));
        }
        let doc_tr = Document::open(tr_pdf.finish(), Limits::attachment()).unwrap();
        let rep_tr = preflight_page(&doc_tr.raw_pdf().pages()[0], doc_tr.limits(), None).unwrap();
        assert!(rep_tr
            .violations
            .contains(&PreflightViolation::DecodeBudget));
    }

    #[test]
    fn round6_fonts_type3_inheritance_q_stack_extgstate_and_7dict_memo() {
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b' '; 200 * 1024], 6);

        // 1. `/CIDToGIDMap` and nested `/UseCMap` Flate bombs are caught.
        let mut cid_pdf = WPdf::new();
        cid_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        cid_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = cid_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().fonts().pair(WName(b"F0"), WRef::new(5));
        }
        cid_pdf.stream(WRef::new(4), b"BT /F0 12 Tf (A) Tj ET");
        {
            let mut f = cid_pdf.indirect(WRef::new(5)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type0"));
            f.pair(WName(b"ToUnicode"), WRef::new(6));
            f.insert(WName(b"DescendantFonts"))
                .array()
                .item(WRef::new(8));
        }
        {
            let mut tu = cid_pdf.stream(WRef::new(6), b"begincmap endcmap");
            tu.pair(WName(b"UseCMap"), WRef::new(7));
        }
        {
            let mut uc = cid_pdf.stream(WRef::new(7), &bomb);
            uc.filter(pdf_writer::Filter::FlateDecode);
        }
        {
            let mut d = cid_pdf.indirect(WRef::new(8)).dict();
            d.pair(WName(b"Type"), WName(b"Font"));
            d.pair(WName(b"Subtype"), WName(b"CIDFontType2"));
            d.pair(WName(b"CIDToGIDMap"), WRef::new(9));
        }
        cid_pdf.stream(WRef::new(9), b"\x00\x00");
        let doc_cid = Document::open(cid_pdf.finish(), Limits::attachment()).unwrap();
        let rep_cid =
            preflight_page(&doc_cid.raw_pdf().pages()[0], doc_cid.limits(), None).unwrap();
        assert!(rep_cid
            .violations
            .contains(&PreflightViolation::DecodeBudget));

        // 2. Type3 font inherited into a Form XObject + deep q/Q (>64) + invalid `/ExtGState /Font` size.
        let mut inh_pdf = WPdf::new();
        inh_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        inh_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = inh_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut res = p.resources();
            {
                let mut fonts = res.fonts();
                fonts.pair(WName(b"T3"), WRef::new(5));
                fonts.pair(WName(b"F1"), WRef::new(7));
            }
            res.x_objects().pair(WName(b"Fm"), WRef::new(8));
            res.ext_g_states().pair(WName(b"GSBad"), WRef::new(9));
        }
        // Push 70 q frames, select T3, push 6 more q, switch to F1, pop 1 Q (back to T3),
        // invoke GSBad (invalid size -> must keep T3), then invoke Form Fm which draws 25 glyphs!
        let mut stream_ops = String::new();
        for _ in 0..70 {
            stream_ops.push_str("q ");
        }
        stream_ops.push_str("BT /T3 12 Tf ");
        for _ in 0..6 {
            stream_ops.push_str("q ");
        }
        stream_ops.push_str("/F1 12 Tf Q /GSBad gs /Fm Do ET");
        inh_pdf.stream(WRef::new(4), stream_ops.as_bytes());
        {
            let mut f = inh_pdf.indirect(WRef::new(5)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type3"));
            f.insert(WName(b"CharProcs"))
                .dict()
                .pair(WName(b"a"), WRef::new(6));
        }
        inh_pdf.stream(
            WRef::new(6),
            b"0 0 m 1 1 l 2 2 l 3 3 l 4 4 l 5 5 l 6 6 l 7 7 l 8 8 l S",
        );
        {
            let mut f1 = inh_pdf.indirect(WRef::new(7)).dict();
            f1.pair(WName(b"Type"), WName(b"Font"));
            f1.pair(WName(b"Subtype"), WName(b"Type1"));
            f1.pair(WName(b"BaseFont"), WName(b"Helvetica"));
        }
        {
            let mut fm = inh_pdf.stream(WRef::new(8), b"(aaaaaaaaaaaaaaaaaaaaaaaaa) Tj");
            fm.pair(WName(b"Type"), WName(b"XObject"));
            fm.pair(WName(b"Subtype"), WName(b"Form"));
            fm.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
        }
        {
            let mut gs = inh_pdf.indirect(WRef::new(9)).dict();
            gs.insert(WName(b"Font"))
                .array()
                .item(WRef::new(7))
                .item(WName(b"NotANumber"));
        }
        let mut lim_inh = Limits::attachment();
        lim_inh.max_ops_per_page = 200;
        let doc_inh = Document::open(inh_pdf.finish(), lim_inh).unwrap();
        let rep_inh =
            preflight_page(&doc_inh.raw_pdf().pages()[0], doc_inh.limits(), None).unwrap();
        assert!(
            rep_inh.violations.contains(&PreflightViolation::OpBudget),
            "inherited Type3 across deep q/Q, invalid ExtGState /Font size, and Form Do must trigger OpBudget: {rep_inh:?}"
        );

        // 3. 7-dict ResourcesKey: Form without own /Resources called from Parent A (clean CS)
        //    then Parent B (ICC bomb CS) must NOT reuse Parent A's memoized result.
        let mut r7_pdf = WPdf::new();
        r7_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        r7_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = r7_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut res = p.resources();
            let mut xobjs = res.x_objects();
            xobjs.pair(WName(b"PA"), WRef::new(5));
            xobjs.pair(WName(b"PB"), WRef::new(6));
        }
        r7_pdf.stream(WRef::new(4), b"/PA Do /PB Do");
        {
            let mut pa = r7_pdf.stream(WRef::new(5), b"/Child Do");
            pa.pair(WName(b"Type"), WName(b"XObject"));
            pa.pair(WName(b"Subtype"), WName(b"Form"));
            pa.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            let mut res = pa.insert(WName(b"Resources")).dict();
            res.insert(WName(b"XObject"))
                .dict()
                .pair(WName(b"Child"), WRef::new(7));
            res.insert(WName(b"ColorSpace"))
                .dict()
                .pair(WName(b"CS1"), WName(b"DeviceRGB"));
        }
        {
            let mut pb = r7_pdf.stream(WRef::new(6), b"/Child Do");
            pb.pair(WName(b"Type"), WName(b"XObject"));
            pb.pair(WName(b"Subtype"), WName(b"Form"));
            pb.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            let mut res = pb.insert(WName(b"Resources")).dict();
            res.insert(WName(b"XObject"))
                .dict()
                .pair(WName(b"Child"), WRef::new(7));
            res.insert(WName(b"ColorSpace"))
                .dict()
                .insert(WName(b"CS1"))
                .array()
                .item(WName(b"ICCBased"))
                .item(WRef::new(8));
        }
        {
            let mut child = r7_pdf.stream(WRef::new(7), b"/CS1 cs");
            child.pair(WName(b"Type"), WName(b"XObject"));
            child.pair(WName(b"Subtype"), WName(b"Form"));
            child
                .insert(WName(b"BBox"))
                .array()
                .items([0i32, 0, 10, 10]);
        }
        {
            let mut icc = r7_pdf.stream(WRef::new(8), &bomb);
            icc.pair(WName(b"N"), 3i32);
            icc.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc_r7 = Document::open(r7_pdf.finish(), Limits::attachment()).unwrap();
        let rep_r7 = preflight_page(&doc_r7.raw_pdf().pages()[0], doc_r7.limits(), None).unwrap();
        assert!(
            rep_r7
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "7-dict ResourcesKey must distinguish ColorSpace dicts for memoized Form: {rep_r7:?}"
        );

        // 4. Per-use FormSummary captures auxiliary ICC decoded bytes on repeated Do invocations.
        let mut aux_rep = WPdf::new();
        aux_rep.catalog(WRef::new(1)).pages(WRef::new(2));
        aux_rep.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = aux_rep.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut res = p.resources();
            res.x_objects().pair(WName(b"Fm"), WRef::new(5));
            res.color_spaces()
                .insert(WName(b"CS1"))
                .array()
                .item(WName(b"ICCBased"))
                .item(WRef::new(6));
        }
        let mut fm_calls = String::new();
        for _ in 0..20 {
            fm_calls.push_str("/Fm Do\n");
        }
        aux_rep.stream(WRef::new(4), fm_calls.as_bytes());
        {
            let mut fm = aux_rep.stream(WRef::new(5), b"/CS1 cs");
            fm.pair(WName(b"Type"), WName(b"XObject"));
            fm.pair(WName(b"Subtype"), WName(b"Form"));
            fm.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
        }
        {
            let icc_data = vec![0u8; 10 * 1024];
            let mut icc = aux_rep.stream(WRef::new(6), &icc_data);
            icc.pair(WName(b"N"), 3i32);
        }
        let mut lim_aux = Limits::attachment();
        lim_aux.max_total_decompressed_bytes = 100 * 1024;
        let doc_aux = Document::open(aux_rep.finish(), lim_aux).unwrap();
        let rep_aux =
            preflight_page(&doc_aux.raw_pdf().pages()[0], doc_aux.limits(), None).unwrap();
        assert!(
            rep_aux.violations.contains(&PreflightViolation::DecodeBudget),
            "repeated Form Do must re-charge auxiliary ICC bytes captured in FormSummary: {rep_aux:?}"
        );
    }

    /// The table that says where each letter is in the font has its full size however few letters
    /// there are. Those of a page with English and Arabic pack to about a 300th.
    #[test]
    fn the_letter_table_of_a_font_may_have_its_full_size() {
        let mut table = vec![0u8; 131_072];
        for (glyph, letter) in (0x20..0x7f_usize).chain(0x621..0x64b).enumerate() {
            table[letter * 2 + 1] = glyph as u8 + 1;
        }
        let violations = |table: &[u8]| {
            let small = miniz_oxide::deflate::compress_to_vec_zlib(table, 6);
            let limits = Limits::standalone();
            assert!(small.len() * limits.max_stream_expansion_ratio < table.len());
            let mut pdf = WPdf::new();
            pdf.catalog(WRef::new(1)).pages(WRef::new(2));
            pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = pdf.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                p.resources().fonts().pair(WName(b"F0"), WRef::new(5));
            }
            pdf.stream(WRef::new(4), b"BT /F0 12 Tf <0041> Tj ET");
            {
                let mut f = pdf.indirect(WRef::new(5)).dict();
                f.pair(WName(b"Type"), WName(b"Font"));
                f.pair(WName(b"Subtype"), WName(b"Type0"));
                f.pair(WName(b"Encoding"), WName(b"Identity-H"));
                f.insert(WName(b"DescendantFonts")).array().item(WRef::new(6));
            }
            {
                let mut d = pdf.indirect(WRef::new(6)).dict();
                d.pair(WName(b"Type"), WName(b"Font"));
                d.pair(WName(b"Subtype"), WName(b"CIDFontType2"));
                d.pair(WName(b"CIDToGIDMap"), WRef::new(7));
            }
            pdf.stream(WRef::new(7), &small).filter(pdf_writer::Filter::FlateDecode);
            let doc = Document::open(pdf.finish(), limits).unwrap();
            let page = &doc.raw_pdf().pages()[0];
            preflight_page(page, doc.limits(), None).unwrap().violations
        };
        assert!(violations(&table).is_empty());
        // No font needs more.
        table.push(0);
        assert!(violations(&table).contains(&PreflightViolation::DecodeBudget));
    }

    #[test]
    fn round7_isolated_cid_7dict_type3_recontext_jpx_pclr_and_jpeg_sof() {
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b' '; 200 * 1024], 6);

        // 1. Isolated `/CIDToGIDMap` Flate bomb (no `/ToUnicode` or `/UseCMap` bomb).
        let mut cid_only = WPdf::new();
        cid_only.catalog(WRef::new(1)).pages(WRef::new(2));
        cid_only.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = cid_only.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().fonts().pair(WName(b"F0"), WRef::new(5));
        }
        cid_only.stream(WRef::new(4), b"BT /F0 12 Tf (A) Tj ET");
        {
            let mut f = cid_only.indirect(WRef::new(5)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type0"));
            f.insert(WName(b"DescendantFonts"))
                .array()
                .item(WRef::new(6));
        }
        {
            let mut d = cid_only.indirect(WRef::new(6)).dict();
            d.pair(WName(b"Type"), WName(b"Font"));
            d.pair(WName(b"Subtype"), WName(b"CIDFontType2"));
            d.pair(WName(b"CIDToGIDMap"), WRef::new(7));
        }
        {
            let mut cm = cid_only.stream(WRef::new(7), &bomb);
            cm.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc_cid = Document::open(cid_only.finish(), Limits::attachment()).unwrap();
        let rep_cid =
            preflight_page(&doc_cid.raw_pdf().pages()[0], doc_cid.limits(), None).unwrap();
        assert!(rep_cid
            .violations
            .contains(&PreflightViolation::DecodeBudget));

        // 2. Isolated 7-dict ResourcesKey: Parent A and Parent B share the EXACT SAME indirect
        //    `/XObject` dict (`WRef::new(9)`), differing ONLY in `/ColorSpace`.
        let mut r7_iso = WPdf::new();
        r7_iso.catalog(WRef::new(1)).pages(WRef::new(2));
        r7_iso.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = r7_iso.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut res = p.resources();
            let mut xobjs = res.x_objects();
            xobjs.pair(WName(b"PA"), WRef::new(5));
            xobjs.pair(WName(b"PB"), WRef::new(6));
        }
        r7_iso.stream(WRef::new(4), b"/PA Do /PB Do");
        {
            let mut shared_xo = r7_iso.indirect(WRef::new(9)).dict();
            shared_xo.pair(WName(b"Child"), WRef::new(7));
        }
        {
            let mut pa = r7_iso.stream(WRef::new(5), b"/Child Do");
            pa.pair(WName(b"Type"), WName(b"XObject"));
            pa.pair(WName(b"Subtype"), WName(b"Form"));
            pa.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            let mut res = pa.insert(WName(b"Resources")).dict();
            res.pair(WName(b"XObject"), WRef::new(9));
            res.insert(WName(b"ColorSpace"))
                .dict()
                .pair(WName(b"CS1"), WName(b"DeviceRGB"));
        }
        {
            let mut pb = r7_iso.stream(WRef::new(6), b"/Child Do");
            pb.pair(WName(b"Type"), WName(b"XObject"));
            pb.pair(WName(b"Subtype"), WName(b"Form"));
            pb.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            let mut res = pb.insert(WName(b"Resources")).dict();
            res.pair(WName(b"XObject"), WRef::new(9));
            res.insert(WName(b"ColorSpace"))
                .dict()
                .insert(WName(b"CS1"))
                .array()
                .item(WName(b"ICCBased"))
                .item(WRef::new(8));
        }
        {
            let mut child = r7_iso.stream(WRef::new(7), b"/CS1 cs");
            child.pair(WName(b"Type"), WName(b"XObject"));
            child.pair(WName(b"Subtype"), WName(b"Form"));
            child
                .insert(WName(b"BBox"))
                .array()
                .items([0i32, 0, 10, 10]);
        }
        {
            let mut icc = r7_iso.stream(WRef::new(8), &bomb);
            icc.pair(WName(b"N"), 3i32);
            icc.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc_r7 = Document::open(r7_iso.finish(), Limits::attachment()).unwrap();
        let rep_r7 = preflight_page(&doc_r7.raw_pdf().pages()[0], doc_r7.limits(), None).unwrap();
        assert!(rep_r7
            .violations
            .contains(&PreflightViolation::DecodeBudget));

        // 3. Inherited Type3 font entering a Form with DIFFERENT `/Resources`: page's `/Sub` is
        //    tiny, while Form `Fm`'s `/Sub` is a Flate bomb; showing glyphs in `Fm` must re-evaluate
        //    the inherited Type3 font in `Fm`'s resource context and catch the bomb!
        let mut t3_ctx = WPdf::new();
        t3_ctx.catalog(WRef::new(1)).pages(WRef::new(2));
        t3_ctx.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = t3_ctx.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut res = p.resources();
            res.fonts().pair(WName(b"T3"), WRef::new(5));
            let mut xobjs = res.x_objects();
            xobjs.pair(WName(b"Sub"), WRef::new(7));
            xobjs.pair(WName(b"Fm"), WRef::new(8));
        }
        t3_ctx.stream(WRef::new(4), b"BT /T3 12 Tf (a) Tj /Fm Do ET");
        {
            let mut f = t3_ctx.indirect(WRef::new(5)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type3"));
            f.insert(WName(b"CharProcs"))
                .dict()
                .pair(WName(b"a"), WRef::new(6));
        }
        t3_ctx.stream(WRef::new(6), b"/Sub Do");
        {
            let mut ok_sub = t3_ctx.stream(WRef::new(7), b"0 0 m S");
            ok_sub.pair(WName(b"Type"), WName(b"XObject"));
            ok_sub.pair(WName(b"Subtype"), WName(b"Form"));
            ok_sub
                .insert(WName(b"BBox"))
                .array()
                .items([0i32, 0, 10, 10]);
        }
        {
            let mut fm = t3_ctx.stream(WRef::new(8), b"(a) Tj");
            fm.pair(WName(b"Type"), WName(b"XObject"));
            fm.pair(WName(b"Subtype"), WName(b"Form"));
            fm.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            fm.insert(WName(b"Resources"))
                .dict()
                .insert(WName(b"XObject"))
                .dict()
                .pair(WName(b"Sub"), WRef::new(9));
        }
        {
            let mut bomb_sub = t3_ctx.stream(WRef::new(9), &bomb);
            bomb_sub.pair(WName(b"Type"), WName(b"XObject"));
            bomb_sub.pair(WName(b"Subtype"), WName(b"Form"));
            bomb_sub
                .insert(WName(b"BBox"))
                .array()
                .items([0i32, 0, 10, 10]);
            bomb_sub.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc_t3c = Document::open(t3_ctx.finish(), Limits::attachment()).unwrap();
        let rep_t3c =
            preflight_page(&doc_t3c.raw_pdf().pages()[0], doc_t3c.limits(), None).unwrap();
        assert!(
            rep_t3c
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "inherited Type3 font must re-evaluate in Form's /Resources: {rep_t3c:?}"
        );

        // 4. End-to-end JPX `pclr` 255-channel palette expansion AND raw high-channel JPX rejection.
        let one_ch_cs = make_j2k_siz(2_000, 2_000, 1);
        let mut pclr_box = Vec::new();
        pclr_box.extend_from_slice(&11u32.to_be_bytes());
        pclr_box.extend_from_slice(b"pclr");
        pclr_box.extend_from_slice(&1u16.to_be_bytes()); // NE = 1
        pclr_box.push(255u8); // NPC = 255 output channels!
        let mut jp2h = Vec::new();
        jp2h.extend_from_slice(&((pclr_box.len() + 8) as u32).to_be_bytes());
        jp2h.extend_from_slice(b"jp2h");
        jp2h.extend_from_slice(&pclr_box);
        let mut jp2_pclr = jp2h;
        jp2_pclr.extend_from_slice(&((one_ch_cs.len() + 8) as u32).to_be_bytes());
        jp2_pclr.extend_from_slice(b"jp2c");
        jp2_pclr.extend_from_slice(&one_ch_cs);
        assert_eq!(parse_jpx_dimensions(&jp2_pclr), Some((2_000, 2_000, 255)));

        for jpx_payload in [jp2_pclr, make_j2k_siz(2_000, 2_000, 255)] {
            let mut jp_pdf = WPdf::new();
            jp_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
            jp_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = jp_pdf.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
            }
            jp_pdf.stream(WRef::new(4), b"/Im Do");
            {
                let mut img = jp_pdf.stream(WRef::new(5), &jpx_payload);
                img.pair(WName(b"Type"), WName(b"XObject"));
                img.pair(WName(b"Subtype"), WName(b"Image"));
                img.pair(WName(b"Width"), 1i32);
                img.pair(WName(b"Height"), 1i32);
                img.filter(pdf_writer::Filter::JpxDecode);
            }
            let doc_jp = Document::open(jp_pdf.finish(), Limits::attachment()).unwrap();
            let rep_jp =
                preflight_page(&doc_jp.raw_pdf().pages()[0], doc_jp.limits(), None).unwrap();
            assert!(
                rep_jp
                    .violations
                    .contains(&PreflightViolation::ImageTooLarge),
                "high-channel / pclr JPX must trigger ImageTooLarge end-to-end: {rep_jp:?}"
            );
        }

        // 5. Oversized JPEG SOF0 (16384x16384, 4 components) with spoofed `/Width 1 /Height 1`.
        let mut jpeg_sof = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
        jpeg_sof.extend_from_slice(&16_384u16.to_be_bytes()); // height
        jpeg_sof.extend_from_slice(&16_384u16.to_be_bytes()); // width
        jpeg_sof.push(4); // 4 components (CMYK)
        jpeg_sof.extend_from_slice(&[0x01, 0x11, 0x00, 0xFF, 0xD9]);
        assert_eq!(
            parse_jpeg_sof_dimensions(&jpeg_sof),
            Some((16_384, 16_384, 4))
        );

        let mut dct_pdf = WPdf::new();
        dct_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        dct_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = dct_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
        }
        dct_pdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut img = dct_pdf.stream(WRef::new(5), &jpeg_sof);
            img.pair(WName(b"Type"), WName(b"XObject"));
            img.pair(WName(b"Subtype"), WName(b"Image"));
            img.pair(WName(b"Width"), 1i32);
            img.pair(WName(b"Height"), 1i32);
            img.pair(WName(b"ColorSpace"), WName(b"DeviceCMYK"));
            img.pair(WName(b"BitsPerComponent"), 8i32);
            img.filter(pdf_writer::Filter::DctDecode);
        }
        let doc_dct = Document::open(dct_pdf.finish(), Limits::attachment()).unwrap();
        let rep_dct =
            preflight_page(&doc_dct.raw_pdf().pages()[0], doc_dct.limits(), None).unwrap();
        assert!(
            rep_dct.violations.contains(&PreflightViolation::ImageTooLarge),
            "oversized JPEG SOF0 must trigger ImageTooLarge despite /Width 1 /Height 1: {rep_dct:?}"
        );

        // 6. Order-independent font byte accounting: calling a Form that loads a 60 KiB embedded
        //    font 5 times produces the exact same decoded-byte total regardless of whether the
        //    page touched the font first or the Form touched it first.
        let build_font_order_pdf = |page_ops: &[u8]| {
            let mut pdoc = WPdf::new();
            pdoc.catalog(WRef::new(1)).pages(WRef::new(2));
            pdoc.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = pdoc.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                let mut res = p.resources();
                res.fonts().pair(WName(b"F1"), WRef::new(5));
                res.x_objects().pair(WName(b"Fm"), WRef::new(8));
            }
            pdoc.stream(WRef::new(4), page_ops);
            {
                let mut f = pdoc.indirect(WRef::new(5)).dict();
                f.pair(WName(b"Type"), WName(b"Font"));
                f.pair(WName(b"Subtype"), WName(b"TrueType"));
                f.pair(WName(b"FontDescriptor"), WRef::new(6));
            }
            {
                let mut fd = pdoc.indirect(WRef::new(6)).dict();
                fd.pair(WName(b"Type"), WName(b"FontDescriptor"));
                fd.pair(WName(b"FontFile2"), WRef::new(7));
            }
            pdoc.stream(WRef::new(7), &vec![0u8; 60 * 1024]);
            {
                let mut fm = pdoc.stream(WRef::new(8), b"BT /F1 12 Tf (hi) Tj ET");
                fm.pair(WName(b"Type"), WName(b"XObject"));
                fm.pair(WName(b"Subtype"), WName(b"Form"));
                fm.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            }
            pdoc.finish()
        };
        let mut ord_lim = Limits::attachment();
        ord_lim.max_total_decompressed_bytes = 150 * 1024;
        let doc_a = Document::open(
            build_font_order_pdf(b"/Fm Do /Fm Do /Fm Do /Fm Do /Fm Do"),
            ord_lim,
        )
        .unwrap();
        let doc_b = Document::open(
            build_font_order_pdf(b"BT /F1 12 Tf ET /Fm Do /Fm Do /Fm Do /Fm Do /Fm Do"),
            ord_lim,
        )
        .unwrap();
        let rep_a = preflight_page(&doc_a.raw_pdf().pages()[0], doc_a.limits(), None).unwrap();
        let rep_b = preflight_page(&doc_b.raw_pdf().pages()[0], doc_b.limits(), None).unwrap();
        assert!(rep_a.violations.is_empty(), "order A must pass: {rep_a:?}");
        assert!(rep_b.violations.is_empty(), "order B must pass: {rep_b:?}");
        // Difference is solely the extra 16-byte page stream prefix `BT /F1 12 Tf ET `.
        assert_eq!(rep_b.total_decoded_bytes - rep_a.total_decoded_bytes, 16);
    }

    #[test]
    fn round8_composite_font_jbig2_globals_recursion_and_form_modes() {
        // 1. Nested composite Type0 font -> CIDFont -> 60 KiB FontFile2 inside a 30 KiB Form
        //    invoked 5 times must NOT double-subtract font bytes from FormSummary::decoded_bytes.
        let build_type0_form_pdf = |page_ops: &[u8]| {
            let mut pdoc = WPdf::new();
            pdoc.catalog(WRef::new(1)).pages(WRef::new(2));
            pdoc.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = pdoc.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 200.0, 200.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                let mut res = p.resources();
                res.fonts().pair(WName(b"F0"), WRef::new(5));
                res.x_objects().pair(WName(b"Fm"), WRef::new(9));
            }
            pdoc.stream(WRef::new(4), page_ops);
            {
                let mut f0 = pdoc.indirect(WRef::new(5)).dict();
                f0.pair(WName(b"Type"), WName(b"Font"));
                f0.pair(WName(b"Subtype"), WName(b"Type0"));
                f0.insert(WName(b"DescendantFonts"))
                    .array()
                    .item(WRef::new(6));
            }
            {
                let mut cid = pdoc.indirect(WRef::new(6)).dict();
                cid.pair(WName(b"Type"), WName(b"Font"));
                cid.pair(WName(b"Subtype"), WName(b"CIDFontType2"));
                cid.pair(WName(b"FontDescriptor"), WRef::new(7));
            }
            {
                let mut fd = pdoc.indirect(WRef::new(7)).dict();
                fd.pair(WName(b"Type"), WName(b"FontDescriptor"));
                fd.pair(WName(b"FontFile2"), WRef::new(8));
            }
            pdoc.stream(WRef::new(8), &vec![0u8; 60 * 1024]);
            {
                let mut form_body = b"BT /F0 12 Tf (hi) Tj ET\n".to_vec();
                form_body.resize(30 * 1024, b' ');
                let mut fm = pdoc.stream(WRef::new(9), &form_body);
                fm.pair(WName(b"Type"), WName(b"XObject"));
                fm.pair(WName(b"Subtype"), WName(b"Form"));
                fm.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            }
            pdoc.finish()
        };

        // 60 KiB one-time font + 5 * 30 KiB Form = 210 KiB > 150 KiB budget -> DecodeBudget!
        let mut tight_lim = Limits::attachment();
        tight_lim.max_total_decompressed_bytes = 150 * 1024;
        let doc_tight = Document::open(
            build_type0_form_pdf(b"/Fm Do /Fm Do /Fm Do /Fm Do /Fm Do"),
            tight_lim,
        )
        .unwrap();
        let rep_tight =
            preflight_page(&doc_tight.raw_pdf().pages()[0], doc_tight.limits(), None).unwrap();
        assert!(
            rep_tight.violations.contains(&PreflightViolation::DecodeBudget),
            "Type0 composite font must not double-subtract from FormSummary::decoded_bytes: {rep_tight:?}"
        );

        // Under a roomy budget, order A (Form first) and order B (page first) agree to the exact byte.
        let mut roomy_lim = Limits::attachment();
        roomy_lim.max_total_decompressed_bytes = 512 * 1024;
        let doc_a = Document::open(
            build_type0_form_pdf(b"/Fm Do /Fm Do /Fm Do /Fm Do /Fm Do"),
            roomy_lim,
        )
        .unwrap();
        let doc_b = Document::open(
            build_type0_form_pdf(b"BT /F0 12 Tf ET /Fm Do /Fm Do /Fm Do /Fm Do /Fm Do"),
            roomy_lim,
        )
        .unwrap();
        let rep_a = preflight_page(&doc_a.raw_pdf().pages()[0], doc_a.limits(), None).unwrap();
        let rep_b = preflight_page(&doc_b.raw_pdf().pages()[0], doc_b.limits(), None).unwrap();
        assert!(rep_a.violations.is_empty(), "order A must pass: {rep_a:?}");
        assert!(rep_b.violations.is_empty(), "order B must pass: {rep_b:?}");
        assert_eq!(rep_b.total_decoded_bytes - rep_a.total_decoded_bytes, 16);

        // 2. `/JBIG2Globals` stream declaring `/Filter /JBIG2Decode` must be rejected.
        let mut jg_pdf = WPdf::new();
        jg_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        jg_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = jg_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
        }
        jg_pdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut img = jg_pdf.stream(WRef::new(5), &[0u8; 8]);
            img.pair(WName(b"Type"), WName(b"XObject"));
            img.pair(WName(b"Subtype"), WName(b"Image"));
            img.pair(WName(b"Width"), 10i32);
            img.pair(WName(b"Height"), 10i32);
            img.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
            img.pair(WName(b"BitsPerComponent"), 1i32);
            img.filter(pdf_writer::Filter::Jbig2Decode);
            img.insert(WName(b"DecodeParms"))
                .dict()
                .pair(WName(b"JBIG2Globals"), WRef::new(6));
        }
        {
            let mut glob = jg_pdf.stream(WRef::new(6), &[0u8; 8]);
            glob.filter(pdf_writer::Filter::Jbig2Decode);
        }
        let doc_jg = Document::open(jg_pdf.finish(), Limits::attachment()).unwrap();
        let rep_jg = preflight_page(&doc_jg.raw_pdf().pages()[0], doc_jg.limits(), None).unwrap();
        assert!(
            rep_jg
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "nested JBIG2Decode inside /JBIG2Globals must be rejected: {rep_jg:?}"
        );

        // 3. Cumulative graphics-state stack overflow across nested Form XObjects AND exact
        //    `FormInvocationMode::Annotation` (+2 wrapper frames) boundary check.
        let mut stack_lim = Limits::attachment();
        stack_lim.max_ops_per_page = 100_000;
        stack_lim.max_stream_bytes = 512 * 1024;
        stack_lim.max_total_decompressed_bytes = 1024 * 1024;

        let mut chain_pdf = WPdf::new();
        chain_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        chain_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = chain_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut res = p.resources();
            let mut xobjs = res.x_objects();
            xobjs.pair(WName(b"F1"), WRef::new(5));
            xobjs.pair(WName(b"F2"), WRef::new(6));
            xobjs.pair(WName(b"F3"), WRef::new(7));
            xobjs.pair(WName(b"F4"), WRef::new(8));
        }
        chain_pdf.stream(WRef::new(4), b"/F1 Do");
        let qs_16400 = "q ".repeat(16_400);
        for (id, next) in [
            (5, Some("/F2 Do")),
            (6, Some("/F3 Do")),
            (7, Some("/F4 Do")),
            (8, None),
        ] {
            let mut body = qs_16400.clone();
            if let Some(n) = next {
                body.push_str(n);
            }
            let mut fm = chain_pdf.stream(WRef::new(id), body.as_bytes());
            fm.pair(WName(b"Type"), WName(b"XObject"));
            fm.pair(WName(b"Subtype"), WName(b"Form"));
            fm.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
        }
        let doc_chain = Document::open(chain_pdf.finish(), stack_lim).unwrap();
        let rep_chain =
            preflight_page(&doc_chain.raw_pdf().pages()[0], doc_chain.limits(), None).unwrap();
        assert!(
            rep_chain
                .violations
                .contains(&PreflightViolation::XObjectDepth),
            "cumulative nested Form q stack > 65536 must trigger XObjectDepth: {rep_chain:?}"
        );

        // Annotation appearance stream adds +2 wrapper frames plus `interpret()`'s +1 frame (= 3);
        // `StateStack::new` already holds 1 root frame so max additional saves is 65_535:
        // 65_533 `q`s overflows (3 + 65_533 = 65_536 > 65_535), while 65_532 `q`s fits exactly.
        for (q_count, expect_overflow) in [(65_533usize, true), (65_532usize, false)] {
            let mut ap_pdf = WPdf::new();
            ap_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
            ap_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = ap_pdf.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                p.insert(WName(b"Annots")).array().item(WRef::new(5));
            }
            ap_pdf.stream(WRef::new(4), b"");
            {
                let mut ann = ap_pdf.indirect(WRef::new(5)).dict();
                ann.pair(WName(b"Type"), WName(b"Annot"));
                ann.pair(WName(b"Subtype"), WName(b"Stamp"));
                ann.insert(WName(b"Rect")).array().items([0i32, 0, 50, 50]);
                ann.insert(WName(b"AP"))
                    .dict()
                    .pair(WName(b"N"), WRef::new(6));
            }
            let ap_body = "q ".repeat(q_count);
            {
                let mut ap = ap_pdf.stream(WRef::new(6), ap_body.as_bytes());
                ap.pair(WName(b"Type"), WName(b"XObject"));
                ap.pair(WName(b"Subtype"), WName(b"Form"));
                ap.insert(WName(b"BBox")).array().items([0i32, 0, 50, 50]);
            }
            let doc_ap = Document::open(ap_pdf.finish(), stack_lim).unwrap();
            let rep_ap =
                preflight_page(&doc_ap.raw_pdf().pages()[0], doc_ap.limits(), None).unwrap();
            assert_eq!(
                rep_ap.violations.contains(&PreflightViolation::XObjectDepth),
                expect_overflow,
                "annotation AP with {q_count} q ops (+2 frames) overflow expectation mismatch: {rep_ap:?}"
            );
        }
    }

    #[test]
    fn round9_descendant_font_depth_filter_array_and_temp_saves() {
        // 1. Distinct non-cyclic `/DescendantFonts` chain exceeding `limits.max_depth` must
        //    trigger `XObjectDepth` rather than recursing unboundedly.
        let mut depth_lim = Limits::attachment();
        depth_lim.max_depth = 8;
        let mut fchain = WPdf::new();
        fchain.catalog(WRef::new(1)).pages(WRef::new(2));
        fchain.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = fchain.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().fonts().pair(WName(b"F0"), WRef::new(5));
        }
        fchain.stream(WRef::new(4), b"BT /F0 12 Tf ET");
        for id in 5..=15 {
            let mut f = fchain.indirect(WRef::new(id)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type0"));
            if id < 15 {
                f.insert(WName(b"DescendantFonts"))
                    .array()
                    .item(WRef::new(id + 1));
            }
        }
        let doc_fc = Document::open(fchain.finish(), depth_lim).unwrap();
        let rep_fc = preflight_page(&doc_fc.raw_pdf().pages()[0], doc_fc.limits(), None).unwrap();
        assert!(
            rep_fc
                .violations
                .contains(&PreflightViolation::XObjectDepth),
            "deep /DescendantFonts chain > max_depth must trigger XObjectDepth: {rep_fc:?}"
        );

        // 2. Filter-array parity with Hayro's `iter::<Name>()`: stops decoding at the first
        //    non-Name element while still flagging `has_non_crypt_or_unresolved_filter` = true.
        use hayro_syntax::reader::ReaderExt;
        let ctx = hayro_syntax::reader::ReaderContext::dummy();
        let mut r1 = hayro_syntax::reader::Reader::new(b"<< /Filter [123 /FlateDecode] >>");
        let d1 = r1.read_with_context::<Dict<'_>>(&ctx).unwrap();
        assert!(extract_filters_and_params(&d1).is_empty());
        assert!(has_non_crypt_or_unresolved_filter(&d1));

        let mut r2 = hayro_syntax::reader::Reader::new(b"<< /Filter [/FlateDecode 123] >>");
        let d2 = r2.read_with_context::<Dict<'_>>(&ctx).unwrap();
        assert_eq!(extract_filters_and_params(&d2).len(), 1);
        assert!(has_non_crypt_or_unresolved_filter(&d2));

        // 3. Temporary `save_state()` around Image XObject (`image.rs:144`), InlineImage
        //    (`image.rs:144`), and complete axial Shading (`mod.rs:635`):
        //    1 interpret frame + 65_534 `q` + 1 temp save = 65_536 > 65_535 overflows, while
        //    65_533 `q` + 1 temp save = 65_535 fits cleanly.
        let mut stack_lim = Limits::attachment();
        stack_lim.max_ops_per_page = 100_000;
        stack_lim.max_stream_bytes = 512 * 1024;
        stack_lim.max_total_decompressed_bytes = 1024 * 1024;

        for (op_tail, q_count, expect_overflow) in [
            ("/Im Do", 65_534usize, true),
            ("/Im Do", 65_533usize, false),
            ("/Sh sh", 65_534usize, true),
            ("/Sh sh", 65_533usize, false),
            ("BI /W 1 /H 1 /CS /G /BPC 8 ID \x7f EI ", 65_534usize, true),
            ("BI /W 1 /H 1 /CS /G /BPC 8 ID \x7f EI ", 65_533usize, false),
        ] {
            let mut tp = WPdf::new();
            tp.catalog(WRef::new(1)).pages(WRef::new(2));
            tp.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = tp.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                let mut res = p.resources();
                res.x_objects().pair(WName(b"Im"), WRef::new(5));
                res.insert(WName(b"Shading"))
                    .dict()
                    .pair(WName(b"Sh"), WRef::new(6));
            }
            let mut body = "q ".repeat(q_count);
            body.push_str(op_tail);
            tp.stream(WRef::new(4), body.as_bytes());
            {
                let mut img = tp.stream(WRef::new(5), &[0u8; 4]);
                img.pair(WName(b"Type"), WName(b"XObject"));
                img.pair(WName(b"Subtype"), WName(b"Image"));
                img.pair(WName(b"Width"), 2i32);
                img.pair(WName(b"Height"), 2i32);
                img.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
                img.pair(WName(b"BitsPerComponent"), 8i32);
            }
            {
                let mut sh = tp.indirect(WRef::new(6)).dict();
                sh.pair(WName(b"ShadingType"), 2i32);
                sh.pair(WName(b"ColorSpace"), WName(b"DeviceRGB"));
                sh.insert(WName(b"Coords"))
                    .array()
                    .items([0.0f32, 0.0, 100.0, 100.0]);
                let mut func = sh.insert(WName(b"Function")).dict();
                func.pair(WName(b"FunctionType"), 2i32);
                func.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                func.insert(WName(b"C0")).array().items([0.0f32, 0.0, 0.0]);
                func.insert(WName(b"C1")).array().items([1.0f32, 1.0, 1.0]);
                func.pair(WName(b"N"), 1.0f32);
            }
            let doc_tp = Document::open(tp.finish(), stack_lim).unwrap();
            let rep_tp =
                preflight_page(&doc_tp.raw_pdf().pages()[0], doc_tp.limits(), None).unwrap();
            assert_eq!(
                rep_tp
                    .violations
                    .contains(&PreflightViolation::XObjectDepth),
                expect_overflow,
                "temp save around `{op_tail}` with {q_count} q ops mismatch: {rep_tp:?}"
            );
        }

        // 4. Traversal-order-independent `/DescendantFonts` depth check: visiting a shared
        //    5-deep subtree first at depth 0 (safe under `max_depth = 8`) and then reusing it
        //    at depth 4 (`4 + 5 = 9 >= 8`) must still trigger `XObjectDepth` on cache hit!
        let mut reuse_pdf = WPdf::new();
        reuse_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        reuse_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = reuse_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut res = p.resources();
            let mut fonts = res.fonts();
            fonts.pair(WName(b"Shared"), WRef::new(10));
            fonts.pair(WName(b"Deep"), WRef::new(5));
        }
        // Touch `/Shared` first at depth 0 (height 5 < 8 -> clean), then `/Deep` (4 hops -> `/Shared`).
        reuse_pdf.stream(WRef::new(4), b"BT /Shared 12 Tf /Deep 12 Tf ET");
        // Prefix chain 5 -> 6 -> 7 -> 8 -> 10 (depth 4 at obj 10)
        for (id, next) in [(5, 6), (6, 7), (7, 8), (8, 10)] {
            let mut f = reuse_pdf.indirect(WRef::new(id)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type0"));
            f.insert(WName(b"DescendantFonts"))
                .array()
                .item(WRef::new(next));
        }
        // Shared subtree 10 -> 11 -> 12 -> 13 -> 14 -> 15 (height 5)
        for id in 10..=15 {
            let mut f = reuse_pdf.indirect(WRef::new(id)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type0"));
            if id < 15 {
                f.insert(WName(b"DescendantFonts"))
                    .array()
                    .item(WRef::new(id + 1));
            }
        }
        let doc_reuse = Document::open(reuse_pdf.finish(), depth_lim).unwrap();
        let rep_reuse =
            preflight_page(&doc_reuse.raw_pdf().pages()[0], doc_reuse.limits(), None).unwrap();
        assert!(
            rep_reuse.violations.contains(&PreflightViolation::XObjectDepth),
            "cached font subtree reused deeper than max_depth must trigger XObjectDepth: {rep_reuse:?}"
        );

        // 5. Reverse-order traversal (`/Deep` before `/Shared`) and exact-limit acceptance
        //    (chain of depth 7 under `max_depth = 8` must pass cleanly with zero violations).
        let mut rev_pdf = WPdf::new();
        rev_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        rev_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = rev_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            let mut res = p.resources();
            let mut fonts = res.fonts();
            fonts.pair(WName(b"Shared"), WRef::new(10));
            fonts.pair(WName(b"Deep"), WRef::new(5));
        }
        rev_pdf.stream(WRef::new(4), b"BT /Deep 12 Tf /Shared 12 Tf ET");
        for (id, next) in [(5, 6), (6, 7), (7, 8), (8, 10)] {
            let mut f = rev_pdf.indirect(WRef::new(id)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type0"));
            f.insert(WName(b"DescendantFonts"))
                .array()
                .item(WRef::new(next));
        }
        for id in 10..=15 {
            let mut f = rev_pdf.indirect(WRef::new(id)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type0"));
            if id < 15 {
                f.insert(WName(b"DescendantFonts"))
                    .array()
                    .item(WRef::new(id + 1));
            }
        }
        let doc_rev = Document::open(rev_pdf.finish(), depth_lim).unwrap();
        let rep_rev =
            preflight_page(&doc_rev.raw_pdf().pages()[0], doc_rev.limits(), None).unwrap();
        assert!(
            rep_rev
                .violations
                .contains(&PreflightViolation::XObjectDepth),
            "reverse-order font traversal must also trigger XObjectDepth: {rep_rev:?}"
        );

        let mut exact_pdf = WPdf::new();
        exact_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        exact_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = exact_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().fonts().pair(WName(b"Ok"), WRef::new(5));
        }
        exact_pdf.stream(WRef::new(4), b"BT /Ok 12 Tf ET");
        // 8 nodes (depths 0..=7) -> exact `max_depth = 8` acceptance!
        for id in 5..=12 {
            let mut f = exact_pdf.indirect(WRef::new(id)).dict();
            f.pair(WName(b"Type"), WName(b"Font"));
            f.pair(WName(b"Subtype"), WName(b"Type0"));
            if id < 12 {
                f.insert(WName(b"DescendantFonts"))
                    .array()
                    .item(WRef::new(id + 1));
            }
        }
        let doc_exact = Document::open(exact_pdf.finish(), depth_lim).unwrap();
        let rep_exact =
            preflight_page(&doc_exact.raw_pdf().pages()[0], doc_exact.limits(), None).unwrap();
        assert!(
            rep_exact.violations.is_empty(),
            "exact-limit font chain (depths 0..=7, max_depth=8) must pass: {rep_exact:?}"
        );
    }

    #[test]
    fn round11_function_dag_memo_depth_reuse_and_visit_budget() {
        // 1a. Exponential Type 3 stitching-function DAG (2^24 expanded constructions in Hayro's
        //     non-memoized `type3.rs:15-20`) completes instantaneously in preflight via
        //     `function_memo` AND rejects with `OpBudget` because `expanded_visits > 16_384`!
        let build_dag_pdf = |levels: i32, stream_backed: bool| {
            let mut dag_pdf = WPdf::new();
            dag_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
            dag_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = dag_pdf.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                p.resources()
                    .insert(WName(b"Shading"))
                    .dict()
                    .pair(WName(b"Sh"), WRef::new(5));
            }
            dag_pdf.stream(WRef::new(4), b"/Sh sh");
            {
                let mut sh = dag_pdf.indirect(WRef::new(5)).dict();
                sh.pair(WName(b"ShadingType"), 2i32);
                sh.pair(WName(b"ColorSpace"), WName(b"DeviceRGB"));
                sh.insert(WName(b"Coords"))
                    .array()
                    .items([0.0f32, 0.0, 100.0, 100.0]);
                sh.pair(WName(b"Function"), WRef::new(10));
            }
            let leaf_id = 10 + levels;
            for id in 10..leaf_id {
                if stream_backed && id == 10 {
                    let mut st = dag_pdf.stream(WRef::new(id), b"");
                    st.pair(WName(b"FunctionType"), 3i32);
                    st.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                    st.insert(WName(b"Bounds")).array().item(0.5f32);
                    st.insert(WName(b"Encode"))
                        .array()
                        .items([0.0f32, 1.0, 0.0, 1.0]);
                    let mut fns = st.insert(WName(b"Functions")).array();
                    fns.item(WRef::new(id + 1));
                    fns.item(WRef::new(id + 1));
                } else {
                    let mut st = dag_pdf.indirect(WRef::new(id)).dict();
                    st.pair(WName(b"FunctionType"), 3i32);
                    st.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                    st.insert(WName(b"Bounds")).array().item(0.5f32);
                    st.insert(WName(b"Encode"))
                        .array()
                        .items([0.0f32, 1.0, 0.0, 1.0]);
                    let mut fns = st.insert(WName(b"Functions")).array();
                    fns.item(WRef::new(id + 1));
                    fns.item(WRef::new(id + 1));
                }
            }
            {
                let mut leaf = dag_pdf.indirect(WRef::new(leaf_id)).dict();
                leaf.pair(WName(b"FunctionType"), 2i32);
                leaf.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                leaf.insert(WName(b"C0")).array().items([0.0f32, 0.0, 0.0]);
                leaf.insert(WName(b"C1")).array().items([1.0f32, 1.0, 1.0]);
                leaf.pair(WName(b"N"), 1.0f32);
            }
            dag_pdf.finish()
        };

        for stream_backed in [false, true] {
            let doc_big =
                Document::open(build_dag_pdf(24, stream_backed), Limits::attachment()).unwrap();
            let rep_big =
                preflight_page(&doc_big.raw_pdf().pages()[0], doc_big.limits(), None).unwrap();
            assert!(
                rep_big.violations.contains(&PreflightViolation::OpBudget),
                "2^24 stitching-function DAG (stream_backed={stream_backed}) must trigger OpBudget: {rep_big:?}"
            );

            // 1b. Small shared DAG (4 levels = 31 expanded visits) passes cleanly.
            let doc_small =
                Document::open(build_dag_pdf(4, stream_backed), Limits::attachment()).unwrap();
            let rep_small =
                preflight_page(&doc_small.raw_pdf().pages()[0], doc_small.limits(), None).unwrap();
            assert!(
                rep_small.violations.is_empty(),
                "small shared DAG (stream_backed={stream_backed}) must pass cleanly: {rep_small:?}"
            );
        }

        // 2. Cached function subtree reused deeper than `max_depth` triggers `XObjectDepth`
        //    regardless of whether the shallow or deep shading executes first.
        let mut depth_lim = Limits::attachment();
        depth_lim.max_depth = 8;
        for ops in [b"/Shallow sh /Deep sh".as_slice(), b"/Deep sh /Shallow sh"] {
            let mut reuse = WPdf::new();
            reuse.catalog(WRef::new(1)).pages(WRef::new(2));
            reuse.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = reuse.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                let mut res = p.resources();
                let mut shs = res.insert(WName(b"Shading")).dict();
                shs.pair(WName(b"Shallow"), WRef::new(5));
                shs.pair(WName(b"Deep"), WRef::new(6));
            }
            reuse.stream(WRef::new(4), ops);
            for (sid, fn_ref) in [(5, 20), (6, 10)] {
                let mut sh = reuse.indirect(WRef::new(sid)).dict();
                sh.pair(WName(b"ShadingType"), 2i32);
                sh.pair(WName(b"ColorSpace"), WName(b"DeviceRGB"));
                sh.insert(WName(b"Coords"))
                    .array()
                    .items([0.0f32, 0.0, 100.0, 100.0]);
                sh.pair(WName(b"Function"), WRef::new(fn_ref));
            }
            // Prefix chain 10 -> 11 -> 12 -> 13 -> 20 (depth 4 at obj 20)
            for (id, next) in [(10, 11), (11, 12), (12, 13), (13, 20)] {
                let mut st = reuse.indirect(WRef::new(id)).dict();
                st.pair(WName(b"FunctionType"), 3i32);
                st.insert(WName(b"Functions")).array().item(WRef::new(next));
            }
            // Shared subtree 20 -> 21 -> 22 -> 23 -> 24 -> 25 (height 5)
            for id in 20..=25 {
                let mut st = reuse.indirect(WRef::new(id)).dict();
                st.pair(WName(b"FunctionType"), if id < 25 { 3i32 } else { 2i32 });
                if id < 25 {
                    st.insert(WName(b"Functions"))
                        .array()
                        .item(WRef::new(id + 1));
                }
            }
            let doc_r = Document::open(reuse.finish(), depth_lim).unwrap();
            let rep_r = preflight_page(&doc_r.raw_pdf().pages()[0], doc_r.limits(), None).unwrap();
            assert!(
                rep_r.violations.contains(&PreflightViolation::XObjectDepth),
                "shared function subtree depth reuse must trigger XObjectDepth for {ops:?}: {rep_r:?}"
            );
        }

        // 3. Cumulative function-visit budget triggers `OpBudget` when distinct function visits
        //    exceed `max_ops_per_page.min(16_384)`.
        let mut op_lim = Limits::attachment();
        op_lim.max_ops_per_page = 12;
        let mut wide = WPdf::new();
        wide.catalog(WRef::new(1)).pages(WRef::new(2));
        wide.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = wide.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources()
                .insert(WName(b"Shading"))
                .dict()
                .pair(WName(b"Sh"), WRef::new(5));
        }
        wide.stream(WRef::new(4), b"/Sh sh");
        {
            let mut sh = wide.indirect(WRef::new(5)).dict();
            sh.pair(WName(b"ShadingType"), 2i32);
            sh.pair(WName(b"ColorSpace"), WName(b"DeviceRGB"));
            sh.insert(WName(b"Coords"))
                .array()
                .items([0.0f32, 0.0, 100.0, 100.0]);
            sh.pair(WName(b"Function"), WRef::new(6));
        }
        {
            let mut root_fn = wide.indirect(WRef::new(6)).dict();
            root_fn.pair(WName(b"FunctionType"), 3i32);
            let mut arr = root_fn.insert(WName(b"Functions")).array();
            for id in 10..30 {
                arr.item(WRef::new(id));
            }
        }
        for id in 10..30 {
            let mut leaf = wide.indirect(WRef::new(id)).dict();
            leaf.pair(WName(b"FunctionType"), 2i32);
        }
        let doc_wide = Document::open(wide.finish(), op_lim).unwrap();
        let rep_wide =
            preflight_page(&doc_wide.raw_pdf().pages()[0], doc_wide.limits(), None).unwrap();
        assert!(
            rep_wide.violations.contains(&PreflightViolation::OpBudget),
            "excessive function visits must trigger OpBudget: {rep_wide:?}"
        );
    }

    #[test]
    fn round13_function_decoded_bytes_and_memoized_form_type3_visits() {
        // 1. Shared Type 0 function stream (40 KiB) expanded 4x across a 2-level stitching DAG
        //    (F0 -> [F1, F1], F1 -> [S0, S0] => 160 KiB total) must charge expanded decoded bytes
        //    on memoized cache hits and trigger `DecodeBudget` under a 120 KiB total budget.
        let mut fn_bytes_lim = Limits::attachment();
        fn_bytes_lim.max_total_decompressed_bytes = 120 * 1024;
        let mut fdag = WPdf::new();
        fdag.catalog(WRef::new(1)).pages(WRef::new(2));
        fdag.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = fdag.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources()
                .insert(WName(b"Shading"))
                .dict()
                .pair(WName(b"Sh"), WRef::new(5));
        }
        fdag.stream(WRef::new(4), b"/Sh sh");
        {
            let mut sh = fdag.indirect(WRef::new(5)).dict();
            sh.pair(WName(b"ShadingType"), 2i32);
            sh.pair(WName(b"ColorSpace"), WName(b"DeviceRGB"));
            sh.insert(WName(b"Coords"))
                .array()
                .items([0.0f32, 0.0, 100.0, 100.0]);
            sh.pair(WName(b"Function"), WRef::new(6));
        }
        for (id, child) in [(6, 7), (7, 8)] {
            let mut st = fdag.indirect(WRef::new(id)).dict();
            st.pair(WName(b"FunctionType"), 3i32);
            st.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
            st.insert(WName(b"Bounds")).array().item(0.5f32);
            st.insert(WName(b"Encode"))
                .array()
                .items([0.0f32, 1.0, 0.0, 1.0]);
            let mut fns = st.insert(WName(b"Functions")).array();
            fns.item(WRef::new(child));
            fns.item(WRef::new(child));
        }
        {
            let samples = vec![0u8; 40 * 1024];
            let mut s0 = fdag.stream(WRef::new(8), &samples);
            s0.pair(WName(b"FunctionType"), 0i32);
            s0.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
            s0.insert(WName(b"Range")).array().items([0.0f32, 1.0]);
            s0.insert(WName(b"Size")).array().item(40_960i32);
            s0.pair(WName(b"BitsPerSample"), 8i32);
        }
        let doc_fdag = Document::open(fdag.finish(), fn_bytes_lim).unwrap();
        let rep_fdag =
            preflight_page(&doc_fdag.raw_pdf().pages()[0], doc_fdag.limits(), None).unwrap();
        assert!(
            rep_fdag
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "cached function reuse must charge expanded decoded bytes: {rep_fdag:?}"
        );

        // 2a. Memoized Form invoking `/GS1 gs` (with a complete valid Type 3 `/TR` stitching
        //     function costing 5 visits): with `max_ops_per_page = 15`, 3 calls (`3 * 5 = 15 == 15`
        //     exact limit, `6 ops <= 15`) passes with zero violations, while 4 calls (`20 > 15`)
        //     triggers `OpBudget`.
        let mut fn_op_lim = Limits::attachment();
        fn_op_lim.max_ops_per_page = 15;
        for (page_ops, expect_op_budget) in [
            (b"/Fm Do /Fm Do /Fm Do /Fm Do".as_slice(), true),
            (b"/Fm Do /Fm Do /Fm Do".as_slice(), false),
        ] {
            let mut form_fn = WPdf::new();
            form_fn.catalog(WRef::new(1)).pages(WRef::new(2));
            form_fn.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = form_fn.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                let mut res = p.resources();
                res.x_objects().pair(WName(b"Fm"), WRef::new(5));
                res.ext_g_states().pair(WName(b"GS1"), WRef::new(6));
            }
            form_fn.stream(WRef::new(4), page_ops);
            {
                let mut fm = form_fn.stream(WRef::new(5), b"/GS1 gs");
                fm.pair(WName(b"Type"), WName(b"XObject"));
                fm.pair(WName(b"Subtype"), WName(b"Form"));
                fm.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            }
            {
                let mut gs = form_fn.indirect(WRef::new(6)).dict();
                gs.pair(WName(b"Type"), WName(b"ExtGState"));
                gs.pair(WName(b"TR"), WRef::new(7));
            }
            {
                let mut tr = form_fn.indirect(WRef::new(7)).dict();
                tr.pair(WName(b"FunctionType"), 3i32);
                tr.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                tr.insert(WName(b"Bounds"))
                    .array()
                    .items([0.25f32, 0.5, 0.75]);
                tr.insert(WName(b"Encode"))
                    .array()
                    .items([0.0f32, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0]);
                let mut fns = tr.insert(WName(b"Functions")).array();
                for id in 8..12 {
                    fns.item(WRef::new(id));
                }
            }
            for id in 8..12 {
                let mut leaf = form_fn.indirect(WRef::new(id)).dict();
                leaf.pair(WName(b"FunctionType"), 2i32);
                leaf.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                leaf.insert(WName(b"C0")).array().item(0.0f32);
                leaf.insert(WName(b"C1")).array().item(1.0f32);
                leaf.pair(WName(b"N"), 1.0f32);
            }
            let doc_ffn = Document::open(form_fn.finish(), fn_op_lim).unwrap();
            let rep_ffn =
                preflight_page(&doc_ffn.raw_pdf().pages()[0], doc_ffn.limits(), None).unwrap();
            if expect_op_budget {
                assert!(
                    rep_ffn.violations.contains(&PreflightViolation::OpBudget),
                    "memoized Form over visit cap must trigger OpBudget for {page_ops:?}: {rep_ffn:?}"
                );
            } else {
                assert!(
                    rep_ffn.violations.is_empty(),
                    "memoized Form at exact visit cap must have zero violations for {page_ops:?}: {rep_ffn:?}"
                );
            }
        }

        // 2b. Repeated Type3 glyph inside a memoized Form (testing BOTH recurring charging AND
        //     order independence so one-time CharProc inspection never inflates FormSummary):
        //     - Form executes `BT /T3 12 Tf (a) Tj ET` (4 ops) + CharProc `/GS1 gs` (1 op) +
        //       page `/Fm Do` (1 op) = 6 total_ops and 11 function_visits (1 Type3 + 10 leaves).
        //     - With `max_ops_per_page = 22` (exact-limit boundary):
        //       * 2 calls (`12 ops <= 22`, `22 fn_visits == 22`) MUST pass with zero violations
        //         (previously failed because 1st call double-counted 11 + 11 = 22 -> 44 > 22!).
        //       * 3 calls (`18 ops <= 22`, `33 fn_visits > 22`) triggers `OpBudget` purely on
        //         `function_visits`.
        let mut t3_lim = Limits::attachment();
        t3_lim.max_ops_per_page = 22;
        for (page_ops, expect_op_budget) in [
            (b"/Fm Do /Fm Do /Fm Do".as_slice(), true),
            (b"/Fm Do /Fm Do".as_slice(), false),
        ] {
            let mut t3_fn = WPdf::new();
            t3_fn.catalog(WRef::new(1)).pages(WRef::new(2));
            t3_fn.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = t3_fn.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                let mut res = p.resources();
                res.x_objects().pair(WName(b"Fm"), WRef::new(20));
                res.fonts().pair(WName(b"T3"), WRef::new(5));
                res.ext_g_states().pair(WName(b"GS1"), WRef::new(7));
            }
            t3_fn.stream(WRef::new(4), page_ops);
            {
                let mut fm = t3_fn.stream(WRef::new(20), b"BT /T3 12 Tf (a) Tj ET");
                fm.pair(WName(b"Type"), WName(b"XObject"));
                fm.pair(WName(b"Subtype"), WName(b"Form"));
                fm.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            }
            {
                let mut f = t3_fn.indirect(WRef::new(5)).dict();
                f.pair(WName(b"Type"), WName(b"Font"));
                f.pair(WName(b"Subtype"), WName(b"Type3"));
                f.insert(WName(b"CharProcs"))
                    .dict()
                    .pair(WName(b"a"), WRef::new(6));
            }
            t3_fn.stream(WRef::new(6), b"/GS1 gs");
            {
                let mut gs = t3_fn.indirect(WRef::new(7)).dict();
                gs.pair(WName(b"Type"), WName(b"ExtGState"));
                gs.pair(WName(b"TR"), WRef::new(8));
            }
            {
                let mut tr = t3_fn.indirect(WRef::new(8)).dict();
                tr.pair(WName(b"FunctionType"), 3i32);
                tr.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                tr.insert(WName(b"Bounds"))
                    .array()
                    .items([0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9]);
                tr.insert(WName(b"Encode")).array().items([
                    0.0f32, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0,
                    1.0, 0.0, 1.0, 0.0, 1.0,
                ]);
                let mut fns = tr.insert(WName(b"Functions")).array();
                for id in 9..19 {
                    fns.item(WRef::new(id));
                }
            }
            for id in 9..19 {
                let mut leaf = t3_fn.indirect(WRef::new(id)).dict();
                leaf.pair(WName(b"FunctionType"), 2i32);
                leaf.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                leaf.insert(WName(b"C0")).array().item(0.0f32);
                leaf.insert(WName(b"C1")).array().item(1.0f32);
                leaf.pair(WName(b"N"), 1.0f32);
            }
            let doc_t3fn = Document::open(t3_fn.finish(), t3_lim).unwrap();
            let rep_t3fn =
                preflight_page(&doc_t3fn.raw_pdf().pages()[0], doc_t3fn.limits(), None).unwrap();
            if expect_op_budget {
                assert!(
                    rep_t3fn.violations.contains(&PreflightViolation::OpBudget),
                    "Type3 inside memoized Form over visit cap must trigger OpBudget for {page_ops:?}: {rep_t3fn:?}"
                );
            } else {
                assert!(
                    rep_t3fn.violations.is_empty(),
                    "Type3 inside memoized Form at exact visit cap must have zero violations for {page_ops:?}: {rep_t3fn:?}"
                );
            }
        }
    }

    #[test]
    fn round14_image_memo_visits_pattern_base_cs_and_luminosity_smask_group_cs() {
        // 1. Memoized Image XObject with a `/Separation` tint function costing 5 visits:
        //    with `max_ops_per_page = 15`, 3 calls (`3 * 5 = 15 == 15` exact limit) passes with
        //    zero violations, while 4 calls (`20 > 15`) triggers `OpBudget`.
        let mut fn_lim = Limits::attachment();
        fn_lim.max_ops_per_page = 15;
        for (page_ops, expect_op_budget) in [
            (b"/Im Do /Im Do /Im Do /Im Do".as_slice(), true),
            (b"/Im Do /Im Do /Im Do".as_slice(), false),
        ] {
            let mut im_pdf = WPdf::new();
            im_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
            im_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = im_pdf.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
            }
            im_pdf.stream(WRef::new(4), page_ops);
            {
                let mut im = im_pdf.stream(WRef::new(5), &[0u8; 4]);
                im.pair(WName(b"Type"), WName(b"XObject"));
                im.pair(WName(b"Subtype"), WName(b"Image"));
                im.pair(WName(b"Width"), 2i32);
                im.pair(WName(b"Height"), 2i32);
                im.pair(WName(b"BitsPerComponent"), 8i32);
                let mut cs = im.insert(WName(b"ColorSpace")).array();
                cs.item(WName(b"Separation"));
                cs.item(WName(b"Spot"));
                cs.item(WName(b"DeviceGray"));
                cs.item(WRef::new(6));
            }
            {
                let mut tr = im_pdf.indirect(WRef::new(6)).dict();
                tr.pair(WName(b"FunctionType"), 3i32);
                tr.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                tr.insert(WName(b"Bounds"))
                    .array()
                    .items([0.25f32, 0.5, 0.75]);
                tr.insert(WName(b"Encode"))
                    .array()
                    .items([0.0f32, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0]);
                let mut fns = tr.insert(WName(b"Functions")).array();
                for id in 7..11 {
                    fns.item(WRef::new(id));
                }
            }
            for id in 7..11 {
                let mut leaf = im_pdf.indirect(WRef::new(id)).dict();
                leaf.pair(WName(b"FunctionType"), 2i32);
                leaf.insert(WName(b"Domain")).array().items([0.0f32, 1.0]);
                leaf.insert(WName(b"C0")).array().item(0.0f32);
                leaf.insert(WName(b"C1")).array().item(1.0f32);
                leaf.pair(WName(b"N"), 1.0f32);
            }
            let doc_im = Document::open(im_pdf.finish(), fn_lim).unwrap();
            let rep_im =
                preflight_page(&doc_im.raw_pdf().pages()[0], doc_im.limits(), None).unwrap();
            if expect_op_budget {
                assert!(
                    rep_im.violations.contains(&PreflightViolation::OpBudget),
                    "ImageSummary over visit cap must trigger OpBudget for {page_ops:?}: {rep_im:?}"
                );
            } else {
                assert!(
                    rep_im.violations.is_empty(),
                    "ImageSummary at exact visit cap must have zero violations for {page_ops:?}: {rep_im:?}"
                );
            }
        }

        // 2. Uncolored `[/Pattern [/ICCBased <bomb>]]` base color space AND luminosity soft-mask
        //    transparency group `/Group << /CS [/ICCBased <bomb>] >>` must trigger DecodeBudget,
        //    while an `/S /Alpha` soft mask with the same `/Group /CS` must NOT be suppressed
        //    (matching `hayro-interpret/src/x_object/soft_mask.rs:92-109`).
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![0u8; 200 * 1024], 6);

        let mut pat_cs_pdf = WPdf::new();
        pat_cs_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        pat_cs_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = pat_cs_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources()
                .insert(WName(b"ColorSpace"))
                .dict()
                .pair(WName(b"CS1"), WRef::new(5));
        }
        pat_cs_pdf.stream(WRef::new(4), b"/CS1 cs");
        {
            let mut arr = pat_cs_pdf.indirect(WRef::new(5)).array();
            arr.item(WName(b"Pattern"));
            let mut icc_arr = arr.push().array();
            icc_arr.item(WName(b"ICCBased"));
            icc_arr.item(WRef::new(6));
        }
        {
            let mut icc = pat_cs_pdf.stream(WRef::new(6), &bomb);
            icc.pair(WName(b"N"), 3i32);
            icc.filter(pdf_writer::Filter::FlateDecode);
        }
        let doc_pcs = Document::open(pat_cs_pdf.finish(), Limits::attachment()).unwrap();
        let rep_pcs =
            preflight_page(&doc_pcs.raw_pdf().pages()[0], doc_pcs.limits(), None).unwrap();
        assert!(
            rep_pcs
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "Pattern base color space ICC bomb must trigger DecodeBudget: {rep_pcs:?}"
        );

        for (subtype, expect_decode_budget) in [
            (b"Luminosity".as_slice(), true),
            (b"Alpha".as_slice(), false),
        ] {
            let mut sm_cs_pdf = WPdf::new();
            sm_cs_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
            sm_cs_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = sm_cs_pdf.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                p.resources()
                    .ext_g_states()
                    .pair(WName(b"GS1"), WRef::new(5));
            }
            sm_cs_pdf.stream(WRef::new(4), b"/GS1 gs");
            {
                let mut gs = sm_cs_pdf.indirect(WRef::new(5)).dict();
                gs.pair(WName(b"Type"), WName(b"ExtGState"));
                let mut sm = gs.insert(WName(b"SMask")).dict();
                sm.pair(WName(b"S"), WName(subtype));
                sm.pair(WName(b"G"), WRef::new(6));
            }
            {
                let mut grp = sm_cs_pdf.stream(WRef::new(6), b"");
                grp.pair(WName(b"Type"), WName(b"XObject"));
                grp.pair(WName(b"Subtype"), WName(b"Form"));
                grp.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
                let mut gdict = grp.insert(WName(b"Group")).dict();
                gdict.pair(WName(b"S"), WName(b"Transparency"));
                let mut cs = gdict.insert(WName(b"CS")).array();
                cs.item(WName(b"ICCBased"));
                cs.item(WRef::new(7));
            }
            {
                let mut icc = sm_cs_pdf.stream(WRef::new(7), &bomb);
                icc.pair(WName(b"N"), 3i32);
                icc.filter(pdf_writer::Filter::FlateDecode);
            }
            let doc_sm = Document::open(sm_cs_pdf.finish(), Limits::attachment()).unwrap();
            let rep_sm =
                preflight_page(&doc_sm.raw_pdf().pages()[0], doc_sm.limits(), None).unwrap();
            if expect_decode_budget {
                assert!(
                    rep_sm.violations.contains(&PreflightViolation::DecodeBudget),
                    "Luminosity soft-mask /Group /CS ICC bomb must trigger DecodeBudget: {rep_sm:?}"
                );
            } else {
                assert!(
                    rep_sm.violations.is_empty(),
                    "Alpha soft-mask must ignore /Group /CS and have zero violations: {rep_sm:?}"
                );
            }
        }

        // 3. Traversal-order independence of FormSummary::decoded_bytes when two Forms share a
        //    Type 3 font with multiple CharProcs (3 CharProcs * 20 KiB = 60 KiB one-time
        //    inspection, 20 KiB recurring per glyph):
        //    - Calling `/FmA` 3x + `/FmB` 1x in EITHER order (`FmA` first vs `FmB` first) must
        //      report identical `total_decoded_bytes` (`~140 KiB <= 148 KiB`) and zero violations
        //      (previously `FmA` first baked the 60 KiB one-time inspection into `FmA`'s summary,
        //      inflating 3x `FmA` + 1x `FmB` to ~260 KiB > 148 KiB!).
        //    - Calling `/FmA` 4x + `/FmB` 1x (`~160 KiB > 148 KiB`) triggers `DecodeBudget` in
        //      both traversal orders.
        let charproc_pad = vec![b' '; 20 * 1024];
        let mut t3_bytes_lim = Limits::attachment();
        t3_bytes_lim.max_total_decompressed_bytes = 148 * 1024;
        let build_shared_t3_forms = |page_ops: &[u8]| -> PreflightReport {
            let mut pdf = WPdf::new();
            pdf.catalog(WRef::new(1)).pages(WRef::new(2));
            pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
            {
                let mut p = pdf.page(WRef::new(3));
                p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
                p.parent(WRef::new(2));
                p.contents(WRef::new(4));
                let mut res = p.resources();
                {
                    let mut xo = res.x_objects();
                    xo.pair(WName(b"FmA"), WRef::new(5));
                    xo.pair(WName(b"FmB"), WRef::new(6));
                }
                res.fonts().pair(WName(b"T3"), WRef::new(7));
            }
            pdf.stream(WRef::new(4), page_ops);
            for id in [5, 6] {
                let mut fm = pdf.stream(WRef::new(id), b"BT /T3 12 Tf (a) Tj ET");
                fm.pair(WName(b"Type"), WName(b"XObject"));
                fm.pair(WName(b"Subtype"), WName(b"Form"));
                fm.insert(WName(b"BBox")).array().items([0i32, 0, 10, 10]);
            }
            {
                let mut f = pdf.indirect(WRef::new(7)).dict();
                f.pair(WName(b"Type"), WName(b"Font"));
                f.pair(WName(b"Subtype"), WName(b"Type3"));
                let mut cp = f.insert(WName(b"CharProcs")).dict();
                cp.pair(WName(b"a"), WRef::new(8));
                cp.pair(WName(b"b"), WRef::new(9));
                cp.pair(WName(b"c"), WRef::new(10));
            }
            for id in [8, 9, 10] {
                pdf.stream(WRef::new(id), &charproc_pad);
            }
            let doc = Document::open(pdf.finish(), t3_bytes_lim).unwrap();
            preflight_page(&doc.raw_pdf().pages()[0], doc.limits(), None).unwrap()
        };

        let rep_a_first = build_shared_t3_forms(b"/FmA Do /FmA Do /FmA Do /FmB Do");
        let rep_b_first = build_shared_t3_forms(b"/FmB Do /FmA Do /FmA Do /FmA Do");
        assert!(
            rep_a_first.violations.is_empty(),
            "FmA-first traversal must exclude one-time Type3 inspection bytes from FormSummary: {rep_a_first:?}"
        );
        assert!(
            rep_b_first.violations.is_empty(),
            "FmB-first traversal must have zero violations: {rep_b_first:?}"
        );
        assert_eq!(
            rep_a_first.total_decoded_bytes, rep_b_first.total_decoded_bytes,
            "shared Type3 Form decoded bytes must be identical across traversal orders"
        );
        let rep_over_a = build_shared_t3_forms(b"/FmA Do /FmA Do /FmA Do /FmA Do /FmB Do");
        let rep_over_b = build_shared_t3_forms(b"/FmB Do /FmA Do /FmA Do /FmA Do /FmA Do");
        assert!(
            rep_over_a
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "5x recurring glyph calls must still trigger DecodeBudget (FmA-first): {rep_over_a:?}"
        );
        assert!(
            rep_over_b
                .violations
                .contains(&PreflightViolation::DecodeBudget),
            "5x recurring glyph calls must still trigger DecodeBudget (FmB-first): {rep_over_b:?}"
        );
    }
}
