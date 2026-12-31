// SPDX-License-Identifier: MPL-2.0
//! Pure-Rust, GUI-free core for Wathaeq (وثائق).
//!
//! Provides hardened PDF opening with strict resource budgets, active-content
//! neutralization and reporting, link safety classification, outline and
//! embedded-file inspection, logical text extraction, Arabic-aware search,
//! lossless PDF writing (Incremental & Compact/GC), full page organization with
//! Undo/Redo, non-destructive overlays (headers/footers, watermarks, Bates),
//! image/text export, and vector-preserving print & booklet imposition.

#![forbid(unsafe_code)]

// First, so that the others have its macro.
#[macro_use]
mod pack;
pub mod accessibility;
#[cfg(not(target_arch = "wasm32"))]
pub mod archive;
mod attached;
pub mod cbz;
pub mod epub;
pub mod markdown;
mod publication;
pub use publication::input_pdf;
#[cfg(not(target_arch = "wasm32"))]
pub mod batch;
mod bookmarks;
pub mod compare;
pub mod create;
mod divided;
pub mod document;
pub mod error;
pub mod export;
pub mod forms;
#[cfg(feature = "write-text")]
mod handwriting;
#[cfg(not(feature = "write-text"))]
#[path = "handwriting/left_out.rs"]
mod handwriting;
#[cfg(not(target_arch = "wasm32"))]
pub mod hub;
pub mod image_io;
pub mod limits;
mod links;
#[cfg(all(feature = "logging", not(target_arch = "wasm32")))]
pub mod logging;
pub mod marks;
pub mod outline;
#[cfg(not(target_arch = "wasm32"))]
pub mod recipients;
// Without a font, much of what puts letters on a page has nothing to do.
#[cfg_attr(not(feature = "write-text"), allow(dead_code))]
pub mod overlay;
mod page_text;
mod paint_shape;
pub use paint_shape::{bounds as paint_bounds, PaintShape};
pub mod content;
mod layers;
pub mod pages;
mod paper;
pub mod parts;
mod png_rows;
pub mod preflight;
pub mod print;
pub mod properties;
mod protect;
mod reading;
pub use layers::{LayerInfo, LayerIntent};
mod left_out;
mod needs;
mod recovery;
pub mod redact;
pub use recovery::RecoveryCopy;
mod flatten;
pub mod search;
pub mod security;
mod shaping;
mod shrink;
pub mod sign_picture;
pub mod signature;
mod stand_in;
pub mod text;
#[cfg(not(target_arch = "wasm32"))]
mod unfinished;
pub mod writer;

pub use attached::{attachment_warning, AttachedFile, AttachedLook, Risk};
pub use bookmarks::BookmarkMove;
pub use compare::{Change, ChangeKind, Comparer, Comparison};
pub use divided::{find_divided, Divided};
pub use document::{Document, Metadata, PageInfo, PageLink, Rect};
pub use error::{Error, Result};
pub use export::{
    compute_booklet_spreads, export_text, export_text_to_writer, extract_embedded_images,
    impose_for_print, impose_for_print_checked, ExtractedImage, NUpLayout, PrintOptions,
    PrintScale, TextExportFormat,
};
pub use forms::{
    read_date, write_date, DesignProblem, FieldDesign, FieldFormat, FieldId, FieldKind,
    FieldProblem, FieldShape, FieldTool, FieldValue, Form, FormField, FormWidget, SignatureSlot,
    MAX_FIELD_TEXT,
};
pub use image_io::{
    decode_image, encode_jpeg, encode_png, encode_webp_lossless, DecodedImage, ImageColor,
    ImageFormat,
};
pub use limits::Limits;
pub use marks::{
    fonts_read, measure_text, typed_text, untypable_letters, EditNotice, Mark, MarkId, MarkKind,
    NewMark, Quad, ReviewState, MAX_MARK_TEXT, NOTE_SIZE, TEXT_SIZES,
};
pub use outline::{EmbeddedFile, OutlineItem};
pub use overlay::{
    apply_bates_batch, count_wathaeq_overlays, expand_overlay_tokens, gregorian_to_hijri,
    strip_wathaeq_overlays, strip_wathaeq_overlays_checked, strip_wathaeq_overlays_with_options,
    BatesConfig, BatesLog, BatesLogEntry, BatesPosition, HeaderFooterConfig, OverlayKind,
    OverlayPlacement, WatermarkConfig, WatermarkContent,
};
pub use pages::{
    extract_pages, extract_pages_checked, format_page_label, invert_selection, merge_sources,
    merge_sources_checked, page_boxes, parse_page_list_ordered, parse_page_selection,
    read_page_labels, select_all, select_even, select_odd, split_by_bookmarks, split_by_ranges,
    split_by_size, split_every_n, to_arabic_indic, AtomicInsertSource, BookmarkSpec, CropSpec,
    EditSession, EditablePageSummary, MergeInput, OverlayLayer, PageBoxes, PageLabelRange,
    PageLabelStyle, PagePlace, PageSize, PdfBox, ResizeSpec,
};
pub use parts::{plan_parts, split_document, Part, SplitBy};
pub use preflight::{preflight_page, PreflightReport, PreflightViolation};
pub use protect::{may_be_refused, Allowed, PasswordProblem, Protection};
pub use reading::paragraph_from_right;
pub use redact::{PendingMarks, RedactArea, RedactError, RedactOptions, Redacted};
pub use search::{find_matches, find_matches_bounded, normalize_for_search, SearchMatch};
pub use security::{
    classify_link, decode_pdf_string, decode_pdf_string_bounded, sanitize_external_url,
    BlockedActionKind, EncryptionInfo, LinkClass, LinkTarget, SecurityReport, SignatureSummary,
};
#[cfg(feature = "write-text")]
pub use shaping::ARABIC_FONT;
pub use shrink::Smaller;
pub use sign_picture::{stroke_commands, SignPicture};
pub use signature::{
    inspect_signatures, verify_signatures, ChangeClassification, CryptoCheckOutcome,
    DocumentVerificationReport, DssEvidence, EvidenceVerifier, PadesProfile,
    RevisionSignatureReport, SignatureClaims, SignatureKind, SignatureStatement, SignedSlices,
    TrustPolicy, TrustStatus, VerificationStatus, VriEvidence,
};
#[cfg(not(target_arch = "wasm32"))]
pub use signature::{
    verify_offline, CertificateChainNode, ChainRole, OfflineVerifier, SignatureDetails,
    StructuredVerificationReport,
};
pub use text::{covers, Caret, GlyphBox, PageText};
#[cfg(not(target_arch = "wasm32"))]
pub use unfinished::abandon_unfinished_files;
#[cfg(not(target_arch = "wasm32"))]
pub use writer::{
    write_atomic, write_atomic_create_new, write_atomic_create_new_with, write_atomic_stream,
    write_atomic_with, write_by_taking_name,
};
pub use writer::{PdfBuilder, PdfCopier, PdfVal, SaveMode, SaveOptions, Written};
