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

pub mod document;
pub mod error;
pub mod export;
pub mod image_io;
pub mod limits;
#[cfg(all(feature = "logging", not(target_arch = "wasm32")))]
pub mod logging;
pub mod outline;
pub mod overlay;
pub mod pages;
pub mod preflight;
pub mod search;
pub mod security;
pub mod signature;
pub mod text;
pub mod visual_sign;
pub mod writer;

pub use document::{Document, Metadata, PageInfo, PageLink, Rect};
pub use error::{Error, Result};
pub use export::{
    compute_booklet_spreads, export_text, export_text_to_writer, extract_embedded_images,
    impose_for_print, ExtractedImage, NUpLayout, PrintOptions, PrintScale, TextExportFormat,
};
pub use image_io::{
    decode_image, encode_jpeg, encode_png, encode_webp_lossless, DecodedImage, ImageColor,
    ImageFormat,
};
pub use limits::Limits;
pub use outline::{EmbeddedFile, OutlineItem};
pub use overlay::{
    apply_bates_batch, count_wathaeq_overlays, expand_overlay_tokens, gregorian_to_hijri,
    strip_wathaeq_overlays, strip_wathaeq_overlays_with_options, BatesConfig, BatesLog,
    BatesLogEntry, BatesPosition, HeaderFooterConfig, OverlayKind, OverlayPlacement,
    WatermarkConfig, WatermarkContent,
};
pub use pages::{
    extract_pages, format_page_label, invert_selection, merge_sources, page_boxes,
    parse_page_list_ordered, parse_page_selection, read_page_labels, select_all, select_even,
    select_odd, split_by_bookmarks, split_by_ranges, split_by_size, split_every_n, to_arabic_indic,
    AtomicInsertSource, BookmarkSpec, CropSpec, EditSession, EditablePageSummary, MergeInput,
    OverlayLayer, PageBoxes, PageLabelRange, PageLabelStyle, PageSize, PdfBox,
};
pub use preflight::{preflight_page, PreflightReport, PreflightViolation};
pub use search::{find_matches, find_matches_bounded, normalize_for_search, SearchMatch};
pub use security::{
    classify_link, decode_pdf_string, decode_pdf_string_bounded, sanitize_external_url,
    BlockedActionKind, EncryptionInfo, LinkClass, LinkTarget, SecurityReport, SignatureSummary,
};
pub use signature::{
    inspect_signatures, verify_signatures, ChangeClassification, CryptoCheckOutcome,
    DocumentVerificationReport, DssEvidence, EvidenceVerifier, PadesProfile,
    RevisionSignatureReport, SignatureKind, SignedSlices, TrustPolicy, TrustStatus,
    VerificationStatus, VriEvidence,
};
pub use text::{Caret, GlyphBox, PageText};
#[cfg(not(target_arch = "wasm32"))]
pub use visual_sign::VisualSignatureStore;
pub use visual_sign::{
    read_visual_signatures, InkStroke, StoredVisualSignature, VisualSignatureRecord,
    VisualSignatureSource, MAX_INK_STROKES, MAX_LOCAL_STORED_SIGNATURES, MAX_POINTS_PER_STROKE,
    MAX_SIGNATURE_IMAGE_BYTES, MAX_VISUAL_SIGNATURES_PER_DOC, VISUAL_SIG_LOCAL_NOTICE_AR,
    VISUAL_SIG_LOCAL_NOTICE_EN, VISUAL_SIG_SUBJ_AR, VISUAL_SIG_SUBJ_EN,
};
#[cfg(not(target_arch = "wasm32"))]
pub use writer::{
    write_atomic, write_atomic_create_new, write_atomic_stream, write_verified_atomic,
};
pub use writer::{
    PdfBuilder, PdfCopier, PdfVal, SaveImpactReport, SaveLossWarning, SaveMode, SaveOptions,
    SourceFingerprint,
};
