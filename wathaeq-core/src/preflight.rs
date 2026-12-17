// SPDX-License-Identifier: MPL-2.0
//! Unified, bounded streaming-decompression and recursive page pre-flight engine.
//!
//! Runs BEFORE `hayro` or `hayro-interpret` ever decodes a page's streams or interprets
//! its operators. Enforces:
//! - Strictly bounded streaming decompression (`FlateDecode`, `LzwDecode`, `RunLengthDecode`,
//!   `AsciiHexDecode`, `Ascii85Decode`, including chained filters and multi-stream `/Contents`)
//!   against `max_stream_bytes`, `max_total_decompressed_bytes`, and `max_stream_expansion_ratio`,
//!   stopping immediately without allocating decompression bombs.
//! - Inherited `/Resources` resolution via `Page::resources()`.
//! - Reachable-only operator & resource accounting across page `/Contents`, invoked Form XObjects
//!   (with cycle detection, subtree-height memoization for deeper revisits, and `Do` invocation
//!   multiplication), inline images (`BI`/`ID`), `/ExtGState` `/SMask` `/G` forms, tiling
//!   `/Pattern` streams, Type3 `/CharProcs`, and visible `/Annots` `/AP` appearance streams.
//! - Cooperative cancellation (`&AtomicBool`) throughout stream decoding and operator traversal.

use crate::error::{Error, Result};
use crate::limits::Limits;
use hayro_syntax::content::ops::TypedInstruction;
use hayro_syntax::content::{TypedIter, UntypedIter};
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
/// Fixed 32 KiB wrapping ring buffer for non-retained stream-size verification.
const RING_BUF_SIZE: usize = 32 * 1024;

/// Safety budget violation detected during page pre-flight inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreflightViolation {
    /// A stream exceeded `max_stream_bytes`, `max_total_decompressed_bytes`, or `max_stream_expansion_ratio`.
    DecodeBudget,
    /// A reachable image (XObject, mask, or inline image) exceeded `max_image_pixels`.
    ImageTooLarge,
    /// Reachable content-stream operators exceeded `max_ops_per_page`.
    OpBudget,
    /// Recursive Form/Pattern/SMask nesting exceeded `max_xobject_depth` or contained a cycle.
    XObjectDepth,
}

/// Summary returned by [`preflight_page`].
#[derive(Debug, Clone, Default)]
pub struct PreflightReport {
    /// Distinct budget violations encountered while scanning reachable page content.
    pub violations: Vec<PreflightViolation>,
    /// Total reachable content-stream operators counted (up to `max_ops_per_page + 1`).
    pub total_ops: usize,
    /// Total decoded stream bytes verified across distinct streams on this page.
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

#[derive(Debug, Clone)]
struct FormSummary {
    ops: usize,
    subtree_height: usize,
    violations: Vec<PreflightViolation>,
}

struct PreflightCtx<'c> {
    limits: Limits,
    cancel: Option<&'c AtomicBool>,
    report: PreflightReport,
    active_forms: HashSet<ObjectIdentifier>,
    form_memo: HashMap<(ObjectIdentifier, Option<ObjectIdentifier>), FormSummary>,
    verified_streams: HashSet<ObjectIdentifier>,
    checked_type3_fonts: HashSet<ObjectIdentifier>,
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

    fn record_stream_bytes(&mut self, id: ObjectIdentifier, decoded_len: usize) -> bool {
        let is_indirect = id.obj_number != 0;
        if !is_indirect || self.verified_streams.insert(id) {
            self.report.total_decoded_bytes =
                self.report.total_decoded_bytes.saturating_add(decoded_len);
            if self.report.total_decoded_bytes > self.limits.max_total_decompressed_bytes {
                self.report.record(PreflightViolation::DecodeBudget);
                return false;
            }
        }
        true
    }
}

/// Inspect a PDF page's reachable content streams and resources under `limits`, enforcing
/// bounded streaming decompression, operator counts (including Form XObject invocations),
/// recursion depth (with cycle detection and subtree-height memoization), and image pixel caps.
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
        verified_streams: HashSet::new(),
        checked_type3_fonts: HashSet::new(),
    };
    ctx.check_cancel()?;

    // 1. Decode `/Contents` (single stream OR array of streams) through our strictly bounded
    //    streaming decoder BEFORE `hayro` ever calls `page.page_stream()`.
    let page_bytes = decode_page_contents(page, &mut ctx)?;

    // 2. Inspect page operators using `page.resources()` (which resolves inherited `/Resources`
    //    from parent `/Pages` nodes!).
    let resources = page.resources();
    let page_res_id = page.raw().get_ref(b"Resources").map(ObjectIdentifier::from);
    if !page_bytes.is_empty() {
        let _ = inspect_content_bytes(&page_bytes, resources, page_res_id, 0, &mut ctx)?;
    }

    // 3. Inspect visible annotation appearance streams (`/Annots` -> `/AP` -> `/N`).
    inspect_page_annotations(page, resources, page_res_id, &mut ctx)?;

    Ok(ctx.report)
}

fn decode_page_contents(page: &Page<'_>, ctx: &mut PreflightCtx<'_>) -> Result<Vec<u8>> {
    let raw = page.raw();
    if let Some(stream) = raw.get::<Stream<'_>>(b"Contents") {
        let id = stream.obj_id();
        match decode_stream_bounded(&stream, ctx.limits, ctx.remaining_total_bytes(), ctx.cancel, true)
        {
            Ok((Some(bytes), decoded_len)) => {
                if !ctx.record_stream_bytes(id, decoded_len) {
                    return Ok(Vec::new());
                }
                return Ok(bytes);
            }
            Ok((None, decoded_len)) => {
                ctx.record_stream_bytes(id, decoded_len);
                return Ok(Vec::new());
            }
            Err(StreamDecodeErr::Cancelled) => return Err(Error::Cancelled),
            Err(StreamDecodeErr::BudgetExceeded) => {
                ctx.report.record(PreflightViolation::DecodeBudget);
                return Ok(Vec::new());
            }
            Err(StreamDecodeErr::Malformed) => return Ok(Vec::new()),
        }
    }

    let Some(array) = raw.get::<Array<'_>>(b"Contents") else {
        return Ok(Vec::new());
    };

    let mut combined = Vec::new();
    let mut combined_raw_len = 0usize;
    for stream in array.filter_iter::<Stream<'_>>() {
        ctx.check_cancel()?;
        let id = stream.obj_id();
        let raw_len = stream.raw_data().len();
        combined_raw_len = combined_raw_len.saturating_add(raw_len);
        let remaining_page = ctx.limits.max_stream_bytes.saturating_sub(combined.len());
        let cap = remaining_page.min(ctx.remaining_total_bytes());
        match decode_stream_bounded(&stream, ctx.limits, cap, ctx.cancel, true) {
            Ok((Some(bytes), decoded_len)) => {
                if !ctx.record_stream_bytes(id, decoded_len) {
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
                if !ctx.record_stream_bytes(id, decoded_len) {
                    return Ok(Vec::new());
                }
            }
            Err(StreamDecodeErr::Cancelled) => return Err(Error::Cancelled),
            Err(StreamDecodeErr::BudgetExceeded) => {
                ctx.report.record(PreflightViolation::DecodeBudget);
                return Ok(Vec::new());
            }
            Err(StreamDecodeErr::Malformed) => {}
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
    res_id: Option<ObjectIdentifier>,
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
            break;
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
            let _ = inspect_form_stream(&stream, resources, res_id, 1, ctx)?;
        }
    }
    Ok(())
}

/// Inspect a content stream's operators, returning `(ops_in_this_stream_and_children, max_subtree_height)`.
fn inspect_content_bytes<'a>(
    bytes: &[u8],
    resources: &Resources<'a>,
    res_id: Option<ObjectIdentifier>,
    depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize)> {
    let mut ops_here = 0usize;
    let mut max_child_height = 0usize;
    let mut iter = TypedIter::from_untyped(UntypedIter::new(bytes));

    while let Some(op) = iter.next() {
        ops_here = ops_here.saturating_add(1);
        ctx.report.total_ops = ctx.report.total_ops.saturating_add(1);
        if ctx.report.total_ops.is_multiple_of(1024) {
            ctx.check_cancel()?;
        }
        if ctx.report.total_ops > ctx.limits.max_ops_per_page {
            ctx.report.record(PreflightViolation::OpBudget);
            return Ok((ops_here, max_child_height));
        }

        match op {
            TypedInstruction::XObject(x) => {
                if let Some(stream) = resources.get_x_object(x.0) {
                    let subtype = stream.dict().get::<Name<'_>>(b"Subtype");
                    match subtype.as_ref().map(|n| n.as_str()) {
                        Some("Image") => {
                            inspect_image_stream(&stream, ctx)?;
                        }
                        Some("Form") => {
                            let (child_ops, child_height) =
                                inspect_form_stream(&stream, resources, res_id, depth + 1, ctx)?;
                            ops_here = ops_here.saturating_add(child_ops);
                            max_child_height = max_child_height.max(child_height + 1);
                            if ctx.report.total_ops > ctx.limits.max_ops_per_page {
                                return Ok((ops_here, max_child_height));
                            }
                        }
                        _ => {}
                    }
                }
            }
            TypedInstruction::InlineImage(inline) => {
                inspect_inline_image(inline.0, ctx)?;
            }
            TypedInstruction::SetGraphicsState(gs) => {
                if let Some(gs_dict) = resources.get_ext_g_state(gs.0) {
                    if let Some(smask_dict) = gs_dict.get::<Dict<'_>>(b"SMask") {
                        if let Some(group_stream) = smask_dict.get::<Stream<'_>>(b"G") {
                            let (child_ops, child_height) = inspect_form_stream(
                                &group_stream,
                                resources,
                                res_id,
                                depth + 1,
                                ctx,
                            )?;
                            ops_here = ops_here.saturating_add(child_ops);
                            max_child_height = max_child_height.max(child_height + 1);
                        }
                    }
                }
            }
            TypedInstruction::NonStrokeColorNamed(n) => {
                if let Some(pat_name) = n.1 {
                    let (child_ops, child_height) =
                        inspect_pattern(pat_name, resources, res_id, depth + 1, ctx)?;
                    ops_here = ops_here.saturating_add(child_ops);
                    if child_height > 0 {
                        max_child_height = max_child_height.max(child_height);
                    }
                }
            }
            TypedInstruction::StrokeColorNamed(n) => {
                if let Some(pat_name) = n.1 {
                    let (child_ops, child_height) =
                        inspect_pattern(pat_name, resources, res_id, depth + 1, ctx)?;
                    ops_here = ops_here.saturating_add(child_ops);
                    if child_height > 0 {
                        max_child_height = max_child_height.max(child_height);
                    }
                }
            }
            TypedInstruction::TextFont(tf) => {
                if let Some(font_dict) = resources.get_font(tf.0) {
                    if font_dict
                        .get::<Name<'_>>(b"Subtype")
                        .is_some_and(|s| s.as_str() == "Type3")
                    {
                        let font_id = font_dict
                            .obj_id()
                            .unwrap_or_else(|| ObjectIdentifier::new(0, 0));
                        let should_scan = font_id.obj_number == 0
                            || ctx.checked_type3_fonts.insert(font_id);
                        if should_scan {
                            inspect_type3_font(&font_dict, resources, res_id, depth + 1, ctx)?;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Ok((ops_here, max_child_height))
}

fn inspect_pattern<'a>(
    pat_name: &Name<'_>,
    resources: &Resources<'a>,
    res_id: Option<ObjectIdentifier>,
    next_depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<(usize, usize)> {
    let Some(Object::Stream(pat_stream)) = resources.get_pattern(pat_name) else {
        return Ok((0, 0));
    };
    let (ops, h) = inspect_form_stream(&pat_stream, resources, res_id, next_depth, ctx)?;
    Ok((ops, h + 1))
}

fn inspect_type3_font<'a>(
    font_dict: &Dict<'a>,
    parent_resources: &Resources<'a>,
    parent_res_id: Option<ObjectIdentifier>,
    next_depth: usize,
    ctx: &mut PreflightCtx<'_>,
) -> Result<()> {
    let Some(char_procs) = font_dict.get::<Dict<'a>>(b"CharProcs") else {
        return Ok(());
    };
    let own_res = font_dict.get::<Dict<'a>>(b"Resources").map(Resources::new);
    let own_res_id = font_dict
        .get_ref(b"Resources")
        .map(ObjectIdentifier::from)
        .or(parent_res_id);
    let effective_res = own_res.as_ref().unwrap_or(parent_resources);
    for (name, _) in char_procs.entries() {
        ctx.check_cancel()?;
        if ctx.report.total_ops > ctx.limits.max_ops_per_page {
            return Ok(());
        }
        if let Some(glyph_stream) = char_procs.get::<Stream<'a>>(name.as_ref()) {
            let _ = inspect_form_stream(&glyph_stream, effective_res, own_res_id, next_depth, ctx)?;
        }
    }
    Ok(())
}

/// Inspect a Form XObject, Tiling Pattern, SMask group, or Type3 glyph stream at `depth` (>= 1).
/// Uses an active-set cycle guard AND subtree-height + op-count memoization so:
/// - Cycles are flagged immediately as `XObjectDepth`.
/// - Revisiting a memoized Form at a deeper call path checks `depth + summary.subtree_height > max_xobject_depth`.
/// - Calling a Form N times multiplies its `ops` by N against `max_ops_per_page`.
fn inspect_form_stream<'a>(
    stream: &Stream<'a>,
    parent_resources: &Resources<'a>,
    parent_res_id: Option<ObjectIdentifier>,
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
    if is_indirect && !ctx.active_forms.insert(id) {
        ctx.report.record(PreflightViolation::XObjectDepth);
        return Ok((0, 0));
    }

    let dict = stream.dict();
    let own_res_dict = dict.get::<Dict<'a>>(b"Resources");
    let has_own_res = own_res_dict.is_some();
    let memo_key = if is_indirect && (has_own_res || parent_res_id.is_some()) {
        Some((id, if has_own_res { None } else { parent_res_id }))
    } else {
        None
    };

    if let Some(ref key) = memo_key {
        if let Some(summary) = ctx.form_memo.get(key).cloned() {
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
            return Ok((summary.ops, summary.subtree_height));
        }
    }

    let violations_before = ctx.report.violations.len();
    let decoded = match decode_stream_bounded(
        stream,
        ctx.limits,
        ctx.remaining_total_bytes(),
        ctx.cancel,
        true,
    ) {
        Ok((Some(bytes), decoded_len)) => {
            if !ctx.record_stream_bytes(id, decoded_len) {
                if is_indirect {
                    ctx.active_forms.remove(&id);
                }
                return Ok((0, 0));
            }
            bytes
        }
        Ok((None, decoded_len)) => {
            ctx.record_stream_bytes(id, decoded_len);
            Vec::new()
        }
        Err(StreamDecodeErr::Cancelled) => {
            if is_indirect {
                ctx.active_forms.remove(&id);
            }
            return Err(Error::Cancelled);
        }
        Err(StreamDecodeErr::BudgetExceeded) => {
            ctx.report.record(PreflightViolation::DecodeBudget);
            if is_indirect {
                ctx.active_forms.remove(&id);
            }
            return Ok((0, 0));
        }
        Err(StreamDecodeErr::Malformed) => Vec::new(),
    };

    let own_res = own_res_dict.map(Resources::new);
    let own_res_id = dict
        .get_ref(b"Resources")
        .map(ObjectIdentifier::from)
        .or(if has_own_res { None } else { parent_res_id });
    let effective_res = own_res.as_ref().unwrap_or(parent_resources);

    let (ops, subtree_height) =
        inspect_content_bytes(&decoded, effective_res, own_res_id, depth, ctx)?;

    if is_indirect {
        ctx.active_forms.remove(&id);
    }

    // Only memoize complete Form inspections (if we bailed early on `OpBudget` mid-Form,
    // don't cache a truncated summary).
    if let Some(key) = memo_key {
        if ctx.report.total_ops <= ctx.limits.max_ops_per_page {
            let new_violations = ctx.report.violations[violations_before..].to_vec();
            ctx.form_memo.insert(
                key,
                FormSummary {
                    ops,
                    subtree_height,
                    violations: new_violations,
                },
            );
        }
    }

    Ok((ops, subtree_height))
}

fn inspect_image_stream(stream: &Stream<'_>, ctx: &mut PreflightCtx<'_>) -> Result<()> {
    ctx.check_cancel()?;
    let id = stream.obj_id();
    let dict = stream.dict();
    let iw = dict.get::<i64>(b"Width").unwrap_or(0).max(0) as u64;
    let ih = dict.get::<i64>(b"Height").unwrap_or(0).max(0) as u64;
    if iw.saturating_mul(ih) > ctx.limits.max_image_pixels as u64 {
        ctx.report.record(PreflightViolation::ImageTooLarge);
        return Ok(());
    }

    // Verify stream decompression budgets using a 32 KiB ring buffer (no full image allocation),
    // skipping already-verified indirect image streams.
    if id.obj_number == 0 || !ctx.verified_streams.contains(&id) {
        match decode_stream_bounded(stream, ctx.limits, ctx.remaining_total_bytes(), ctx.cancel, false)
        {
            Ok((_, decoded_len)) => {
                ctx.record_stream_bytes(id, decoded_len);
            }
            Err(StreamDecodeErr::Cancelled) => return Err(Error::Cancelled),
            Err(StreamDecodeErr::BudgetExceeded) => {
                ctx.report.record(PreflightViolation::DecodeBudget);
                return Ok(());
            }
            Err(StreamDecodeErr::Malformed) => {}
        }
    }

    // Inspect optional soft mask (`/SMask`) or explicit image mask (`/Mask`) streams.
    if let Some(smask) = dict.get::<Stream<'_>>(b"SMask") {
        let sid = smask.obj_id();
        if sid != id {
            inspect_image_stream(&smask, ctx)?;
        }
    }
    if let Some(mask) = dict.get::<Stream<'_>>(b"Mask") {
        let mid = mask.obj_id();
        if mid != id {
            inspect_image_stream(&mask, ctx)?;
        }
    }
    Ok(())
}

fn inspect_inline_image(stream: &Stream<'_>, ctx: &mut PreflightCtx<'_>) -> Result<()> {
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
        return Ok(());
    }
    match decode_stream_bounded(stream, ctx.limits, ctx.remaining_total_bytes(), ctx.cancel, false) {
        Ok((_, decoded_len)) => {
            ctx.record_stream_bytes(ObjectIdentifier::new(0, 0), decoded_len);
        }
        Err(StreamDecodeErr::Cancelled) => return Err(Error::Cancelled),
        Err(StreamDecodeErr::BudgetExceeded) => {
            ctx.report.record(PreflightViolation::DecodeBudget);
        }
        Err(StreamDecodeErr::Malformed) => {}
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamDecodeErr {
    BudgetExceeded,
    Cancelled,
    Malformed,
}

/// Strictly bounded streaming decoder for PDF stream filter chains.
///
/// Never allocates more than `hard_cap + 1` bytes when `keep_output` is true, and uses a fixed
/// 32 KiB ring buffer when `keep_output` is false on a single-stage `FlateDecode` stream.
fn decode_stream_bounded(
    stream: &Stream<'_>,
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
        stream.dict().get::<Object<'_>>(b"F"),
        Some(Object::String(_) | Object::Dict(_))
    ) {
        return Ok((keep_output.then(Vec::new), 0));
    }

    let raw = stream.raw_data();
    let raw_len = raw.len();
    let ratio_cap = raw_len
        .max(1)
        .saturating_mul(limits.max_stream_expansion_ratio)
        .max(EXPANSION_RATIO_FLOOR_BYTES);
    let hard_cap = limits.max_stream_bytes.min(remaining_total).min(ratio_cap);

    let filters = stream.filters();
    let active_filters: Vec<Filter> = filters
        .iter()
        .enumerate()
        .filter(|(i, f)| !(*i == 0 && **f == Filter::Crypt))
        .map(|(_, f)| *f)
        .collect();

    if active_filters.is_empty() {
        if raw_len > hard_cap {
            return Err(StreamDecodeErr::BudgetExceeded);
        }
        return Ok((keep_output.then(|| raw.into_owned()), raw_len));
    }

    let mut current: Option<Vec<u8>> = None;
    for (idx, filter) in active_filters.iter().enumerate() {
        let is_last = idx + 1 == active_filters.len();
        let need_buf = keep_output || !is_last;
        let input: &[u8] = current.as_deref().unwrap_or(raw.as_ref());

        match filter {
            Filter::FlateDecode => {
                let (buf, len) = inflate_bounded(input, hard_cap, cancel, need_buf)?;
                if is_last {
                    return Ok((if keep_output { buf } else { None }, len));
                }
                current = buf;
            }
            Filter::LzwDecode => {
                let early_change = extract_lzw_early_change(stream.dict(), idx);
                let (buf, len) = lzw_decode_bounded(input, early_change, hard_cap, cancel, need_buf)?;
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
            Filter::DctDecode
            | Filter::JpxDecode
            | Filter::Jbig2Decode
            | Filter::CcittFaxDecode => {
                // Image codec output pixels are bounded by `Width * Height <= max_image_pixels`.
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

fn extract_lzw_early_change(dict: &Dict<'_>, stage_idx: usize) -> bool {
    if let Some(dp) = dict
        .get::<Dict<'_>>(b"DecodeParms")
        .or_else(|| dict.get::<Dict<'_>>(b"DP"))
    {
        return dp.get::<u8>(b"EarlyChange").map(|v| v != 0).unwrap_or(true);
    }
    if let Some(arr) = dict
        .get::<Array<'_>>(b"DecodeParms")
        .or_else(|| dict.get::<Array<'_>>(b"DP"))
    {
        if let Some(Object::Dict(dp)) = arr.iter::<Object<'_>>().nth(stage_idx) {
            return dp.get::<u8>(b"EarlyChange").map(|v| v != 0).unwrap_or(true);
        }
    }
    true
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

fn inflate_bounded(
    input: &[u8],
    cap: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    let mut data = zlib_body(input).unwrap_or(input);
    let mut decompressor = Box::<DecompressorOxide>::default();

    if !keep_output {
        // Fixed 32 KiB wrapping ring buffer: verifies arbitrarily large flate bombs in O(1) RAM.
        let mut ring = vec![0u8; RING_BUF_SIZE];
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
            out_pos = (out_pos + produced) & (RING_BUF_SIZE - 1);
            data = data.get(consumed..).unwrap_or_default();
            if status != TINFLStatus::HasMoreOutput || (consumed == 0 && produced == 0) {
                return Ok((None, total));
            }
        }
    }

    let max_buf = cap.saturating_add(1);
    let initial = data.len().clamp(512, RING_BUF_SIZE).min(max_buf).max(1);
    let mut out = Vec::new();
    let mut written = 0usize;

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StreamDecodeErr::Cancelled);
        }
        let next_len = if out.is_empty() {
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
        data = data.get(consumed..).unwrap_or_default();
        if written > cap {
            return Err(StreamDecodeErr::BudgetExceeded);
        }
        match status {
            TINFLStatus::HasMoreOutput => {
                if out.len() >= max_buf {
                    return Err(StreamDecodeErr::BudgetExceeded);
                }
                if consumed == 0 && produced == 0 {
                    out.truncate(written);
                    return Ok((Some(out), written));
                }
            }
            _ => {
                out.truncate(written);
                return Ok((Some(out), written));
            }
        }
    }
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
    table.push(Vec::new()); // 256 CLEAR
    table.push(Vec::new()); // 257 EOD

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

fn ascii85_bounded(
    data: &[u8],
    cap: usize,
    cancel: Option<&AtomicBool>,
    keep_output: bool,
) -> std::result::Result<(Option<Vec<u8>>, usize), StreamDecodeErr> {
    let mut out = Vec::new();
    let mut total = 0usize;
    let mut group = [0u32; 5];
    let mut g_len = 0usize;
    let mut i = 0usize;

    while i < data.len() {
        if i.is_multiple_of(4096) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StreamDecodeErr::Cancelled);
        }
        let b = data[i];
        i += 1;
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'~' {
            break;
        }
        if b == b'z' && g_len == 0 {
            total = total.saturating_add(4);
            if total > cap {
                return Err(StreamDecodeErr::BudgetExceeded);
            }
            if keep_output {
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            return Err(StreamDecodeErr::Malformed);
        }
        group[g_len] = (b - b'!') as u32;
        g_len += 1;
        if g_len == 5 {
            let val = group
                .iter()
                .try_fold(0u32, |acc, &d| acc.checked_mul(85)?.checked_add(d))
                .ok_or(StreamDecodeErr::Malformed)?;
            total = total.saturating_add(4);
            if total > cap {
                return Err(StreamDecodeErr::BudgetExceeded);
            }
            if keep_output {
                out.extend_from_slice(&val.to_be_bytes());
            }
            g_len = 0;
        }
    }

    if g_len >= 2 {
        for slot in group.iter_mut().skip(g_len) {
            *slot = 84;
        }
        let val = group
            .iter()
            .try_fold(0u32, |acc, &d| acc.checked_mul(85)?.checked_add(d))
            .ok_or(StreamDecodeErr::Malformed)?;
        let emit = g_len - 1;
        total = total.saturating_add(emit);
        if total > cap {
            return Err(StreamDecodeErr::BudgetExceeded);
        }
        if keep_output {
            out.extend_from_slice(&val.to_be_bytes()[..emit]);
        }
    }

    Ok((if keep_output { Some(out) } else { None }, total))
}

#[cfg(test)]
mod preflight_unit_tests {
    use super::*;
    use crate::Document;
    use pdf_writer::{Name as WName, Pdf as WPdf, Rect as WRect, Ref as WRef};

    #[test]
    fn bounded_flate_bomb_rejected_in_single_and_multi_stream_contents() {
        // Compress 200 KiB of spaces -> ~220 bytes (> 900x expansion ratio, > 64 KiB floor).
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

        // 2. Multi-stream /Contents array where each piece is under 64 KiB individually
        //    (40 KiB each), but combined expansion across 2 streams is 80 KiB / ~160 B (> 100x).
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
}
