// SPDX-License-Identifier: MPL-2.0
//! Security inspection, active-content neutralization reporting, and untrusted link classification.

use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::preflight::{decode_raw_bytes_bounded, StreamDecodeErr};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, String as PdfString};
use hayro_syntax::reader::{Reader, ReaderContext, ReaderExt};
use hayro_syntax::xref::XRef;
use hayro_syntax::Pdf;
use std::collections::{HashMap, HashSet};
use std::fmt;
use url::{Host, Url};

/// Active or external PDF actions that Wathaeq permanently blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockedActionKind {
    /// `/JavaScript` or `/JS` script entry.
    JavaScript,
    /// Dynamic `/XFA` form template.
    Xfa,
    /// `/Launch` external program execution.
    Launch,
    /// `/SubmitForm` network form submission.
    SubmitForm,
    /// `/ResetForm` active form mutation.
    ResetForm,
    /// `/ImportData` external form data import.
    ImportData,
    /// `/GoToR` remote cross-document jump.
    GoToRemote,
    /// `/GoToE` embedded-document jump.
    GoToEmbedded,
    /// `/GoTo3DView` 3D camera action.
    GoTo3DView,
    /// `/Sound`, `/Movie`, `/Rendition`, `/RichMedia`, or `/3D` active media.
    ActiveMedia,
    /// External stream reference (`/F` on a stream dictionary).
    ExternalStream,
    /// Open Prepress Interface (`/OPI`) external proxy reference.
    Opi,
    /// Reference XObject (`/Ref`) external PDF inclusion.
    ReferenceXObject,
}

/// Read-only encryption summary.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EncryptionInfo {
    /// Whether the active trailer specifies an `/Encrypt` dictionary.
    pub encrypted: bool,
    /// Whether a legacy/weak cipher (RC4, V <= 3, or legacy V5/R5) was detected.
    pub weak_cipher: bool,
    /// PDF encryption algorithm version (`/V`), if present.
    pub version: Option<i32>,
    /// Standard security handler revision (`/R`), if present.
    pub revision: Option<i32>,
    /// Human-readable cipher label (e.g., `"RC4-40"`, `"RC4-128"`, `"AES-128"`, `"AES-256"`).
    pub cipher: Option<String>,
    /// Raw permissions bitfield (`/P`), if present.
    pub permissions: Option<i32>,
}

/// Summary of a cryptographic signature field found in the document.
///
/// Phase 1 extracts structure and `/ByteRange` coverage only; cryptographic PAdES
/// verification is tracked separately, so `verified` is always `false` until verified.
#[derive(Clone, PartialEq, Eq)]
pub struct SignatureSummary {
    /// Signature field name (`/T`), if present.
    pub field_name: String,
    /// Signer display name (`/Name`), if present (untrusted author metadata until verified).
    pub signer_name: Option<String>,
    /// Claimed reason (`/Reason`), if present.
    pub reason: Option<String>,
    /// Claimed signing date (`/M`), if present.
    pub signing_time: Option<String>,
    /// SubFilter (e.g., `adbe.pkcs7.detached`, `ETSI.CAdES.detached`).
    pub sub_filter: Option<String>,
    /// Whether cryptographic verification succeeded (always `false` in Phase 1).
    pub verified: bool,
    /// Whether `/ByteRange` is structurally valid, covers the entire file, and its gap matches `/Contents`.
    pub covers_whole_document: bool,
    /// Byte length of the signature `/Contents` payload.
    pub contents_len: usize,
}

impl fmt::Debug for SignatureSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignatureSummary")
            .field("has_field_name", &!self.field_name.is_empty())
            .field("has_signer_name", &self.signer_name.is_some())
            .field("has_sub_filter", &self.sub_filter.is_some())
            .field("verified", &self.verified)
            .field("covers_whole_document", &self.covers_whole_document)
            .field("contents_len", &self.contents_len)
            .finish()
    }
}

/// Structured security inspection produced on every `Document::open`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SecurityReport {
    /// Number of `/JS` / `/JavaScript` entries detected and neutralized.
    pub javascript_count: usize,
    /// Whether dynamic `/XFA` was detected and neutralized.
    pub has_xfa: bool,
    /// Distinct blocked active/external feature categories detected.
    pub blocked_actions: Vec<BlockedActionKind>,
    /// Count of external `/URI` links detected.
    pub external_links: usize,
    /// Count of embedded files (`/EmbeddedFiles`) detected.
    pub embedded_files: usize,
    /// Count of image streams whose declared dimensions exceed `Limits::max_image_pixels`.
    pub oversized_images: usize,
    /// Encryption metadata from the active trailer `/Encrypt` entry.
    pub encryption: EncryptionInfo,
    /// Signature fields discovered during inspection.
    pub signatures: Vec<SignatureSummary>,
    /// Whether the document hit a safety budget and was truncated.
    pub truncated: bool,
}

impl SecurityReport {
    /// True if any active content (JS, XFA, Launch, SubmitForm, external streams, etc.) was neutralized.
    pub fn has_neutralized_active_content(&self) -> bool {
        self.javascript_count > 0 || self.has_xfa || !self.blocked_actions.is_empty()
    }

    fn record_blocked(&mut self, kind: BlockedActionKind) {
        if !self.blocked_actions.contains(&kind) {
            self.blocked_actions.push(kind);
        }
    }
}

/// Destination of a PDF link annotation.
#[derive(Clone, PartialEq, Eq)]
pub enum LinkTarget {
    /// Validated zero-based internal page index.
    InternalPage(usize),
    /// External URI string (always run through `classify_link` before exposing).
    ExternalUri(String),
    /// Blocked or unsupported action kind.
    Blocked(BlockedActionKind),
}

impl fmt::Debug for LinkTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InternalPage(p) => f.debug_tuple("InternalPage").field(p).finish(),
            Self::ExternalUri(u) => f.debug_tuple("ExternalUri").field(&u.len()).finish(),
            Self::Blocked(kind) => f.debug_tuple("Blocked").field(kind).finish(),
        }
    }
}

/// Safety classification of an external URI string (matches Bareed's anti-phishing model).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkClass {
    /// Standard web or mailto link (`http`, `https`, `mailto`) with normalized display host.
    Allowed {
        /// Normalized scheme (`http`, `https`, or `mailto`).
        scheme: String,
        /// Hostname (empty for `mailto:`).
        host: String,
        /// True if host uses punycode (`xn--`) or mixed-script suspicious cues.
        punycode_host: bool,
        /// True if URL includes embedded `user@` or `user:pass@` credentials (phishing cue).
        has_userinfo: bool,
        /// True if URL targets a raw IPv4 or IPv6 literal host.
        is_ip_literal: bool,
    },
    /// Rejected dangerous or disallowed scheme (`javascript:`, `file:`, `smb:`, `data:`, etc.).
    Blocked {
        /// Short machine-readable reason.
        reason: &'static str,
    },
}

/// Strictly classify an untrusted URI from a PDF `/URI` action.
///
/// Only `http://`, `https://`, and `mailto:` are allowed; all other schemes
/// (`javascript:`, `file:`, `smb:`, `data:`, `cmd:`, etc.) and malformed URLs
/// are blocked.
pub fn classify_link(raw: &str) -> LinkClass {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
        || trimmed.starts_with("\\\\")
    {
        return LinkClass::Blocked {
            reason: "control-or-unc-path",
        };
    }

    let Ok(parsed) = Url::parse(trimmed) else {
        return LinkClass::Blocked {
            reason: "malformed-url",
        };
    };

    match parsed.scheme() {
        "http" | "https" => {
            let Some(host) = parsed.host_str() else {
                return LinkClass::Blocked {
                    reason: "missing-host",
                };
            };
            let lower_host = host.to_ascii_lowercase();
            let punycode_host = lower_host.split('.').any(|label| label.starts_with("xn--"));
            let has_userinfo = !parsed.username().is_empty() || parsed.password().is_some();
            let is_ip_literal = matches!(parsed.host(), Some(Host::Ipv4(_) | Host::Ipv6(_)));
            LinkClass::Allowed {
                scheme: parsed.scheme().to_string(),
                host: lower_host,
                punycode_host,
                has_userinfo,
                is_ip_literal,
            }
        }
        "mailto" => LinkClass::Allowed {
            scheme: "mailto".to_string(),
            host: String::new(),
            punycode_host: false,
            has_userinfo: false,
            is_ip_literal: false,
        },
        "javascript" => LinkClass::Blocked {
            reason: "javascript-scheme",
        },
        "file" | "smb" => LinkClass::Blocked {
            reason: "local-or-network-file-scheme",
        },
        "data" => LinkClass::Blocked {
            reason: "data-scheme",
        },
        _ => LinkClass::Blocked {
            reason: "disallowed-scheme",
        },
    }
}

/// Validate and normalize an external URL before handing it to an OS URL launcher.
///
/// Returns `Some(normalized_url)` only when `classify_link` allows the URL (`http`, `https`,
/// or `mailto`) AND the normalized string contains no quotes, whitespace, backslashes, ASCII
/// control characters, or shell/command-line metacharacters.
pub fn sanitize_external_url(raw: &str) -> Option<String> {
    let LinkClass::Allowed { .. } = classify_link(raw) else {
        return None;
    };
    let parsed = Url::parse(raw.trim()).ok()?;
    let normalized = parsed.as_str();
    if normalized.is_empty()
        || normalized.bytes().any(|b| {
            b <= 0x20
                || b == 0x7F
                || matches!(b, b'"' | b'\'' | b'\\' | b'`' | b'|' | b';' | b'<' | b'>')
        })
    {
        return None;
    }
    Some(normalized.to_string())
}

/// Decode a PDF text string (UTF-16BE with BOM, UTF-8 with BOM, or ISO 32000 PDFDocEncoding),
/// capping the input slice at `max_bytes` so a shared giant indirect string cannot blow up memory.
pub fn decode_pdf_string_bounded(bytes: &[u8], max_bytes: usize) -> String {
    let cap = max_bytes.max(2);
    let was_truncated = bytes.len() > cap;
    let bounded = if was_truncated { &bytes[..cap] } else { bytes };

    if bounded.starts_with(&[0xFE, 0xFF]) {
        let rest = &bounded[2..];
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[a, b]| u16::from_be_bytes([a, b]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bounded.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let rest = trim_truncated_utf8_suffix(&bounded[3..], was_truncated);
        return String::from_utf8_lossy(rest).into_owned();
    }
    // PDFDocEncoding uses 0x18..=0x1F for diacritics (breve, caron, etc.), so only accept
    // BOM-less UTF-8 when no bytes fall in the PDFDocEncoding 0x18..=0x1F range and there is
    // at least one non-ASCII valid UTF-8 sequence or pure ASCII.
    let has_pdfdoc_ctrl = bounded.iter().any(|&b| (0x18..=0x1F).contains(&b));
    if !has_pdfdoc_ctrl {
        let prefix = trim_incomplete_utf8_tail(bounded, was_truncated);
        if let Ok(s) = std::str::from_utf8(prefix) {
            return s.to_string();
        }
    }
    bounded.iter().map(|&b| pdf_doc_encoding_char(b)).collect()
}

fn trim_incomplete_utf8_tail(bytes: &[u8], was_truncated: bool) -> &[u8] {
    if !was_truncated || bytes.is_empty() {
        return bytes;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes,
        // `error_len().is_none()` distinguishes an incomplete trailing 1..=3 byte multi-byte
        // UTF-8 scalar (including 4-byte scalars cut after 1, 2, or 3 bytes) from an invalid
        // byte sequence elsewhere in the slice.
        Err(err) if err.error_len().is_none() => &bytes[..err.valid_up_to()],
        Err(_) => bytes,
    }
}

/// Trim an incomplete trailing multi-byte UTF-8 sequence at a truncation boundary even when
/// an earlier interior invalid byte is also present (used for UTF-8 BOM strings before lossy decode).
fn trim_truncated_utf8_suffix(bytes: &[u8], was_truncated: bool) -> &[u8] {
    if !was_truncated || bytes.is_empty() {
        return bytes;
    }
    let max_back = 3.min(bytes.len());
    for back in 1..=max_back {
        let lead_idx = bytes.len() - back;
        let lead = bytes[lead_idx];
        let expected_len = if (0xC2..=0xDF).contains(&lead) {
            2
        } else if (0xE0..=0xEF).contains(&lead) {
            3
        } else if (0xF0..=0xF4).contains(&lead) {
            4
        } else {
            continue;
        };
        if expected_len > back
            && bytes[lead_idx + 1..]
                .iter()
                .all(|&b| (0x80..=0xBF).contains(&b))
        {
            return &bytes[..lead_idx];
        }
    }
    bytes
}

/// Decode a PDF text string with a default 16 KiB safety cap.
pub fn decode_pdf_string(bytes: &[u8]) -> String {
    decode_pdf_string_bounded(bytes, 16 * 1024)
}

/// ISO 32000-1 Annex D.2 PDFDocEncoding mapping for `0x00..=0xFF`.
fn pdf_doc_encoding_char(b: u8) -> char {
    match b {
        0x18 => '\u{02D8}', // BREVE
        0x19 => '\u{02C7}', // CARON
        0x1A => '\u{02C6}', // MODIFIER LETTER CIRCUMFLEX ACCENT
        0x1B => '\u{02D9}', // DOT ABOVE
        0x1C => '\u{02DD}', // DOUBLE ACUTE ACCENT
        0x1D => '\u{02DB}', // OGONEK
        0x1E => '\u{02DA}', // RING ABOVE
        0x1F => '\u{02DC}', // SMALL TILDE
        0x7F => '\u{FFFD}',
        0x80 => '\u{2022}', // BULLET
        0x81 => '\u{2020}', // DAGGER
        0x82 => '\u{2021}', // DOUBLE DAGGER
        0x83 => '\u{2026}', // HORIZONTAL ELLIPSIS
        0x84 => '\u{2014}', // EM DASH
        0x85 => '\u{2013}', // EN DASH
        0x86 => '\u{0192}', // LATIN SMALL LETTER F WITH HOOK
        0x87 => '\u{2044}', // FRACTION SLASH
        0x88 => '\u{2039}', // SINGLE LEFT-POINTING ANGLE QUOTATION MARK
        0x89 => '\u{203A}', // SINGLE RIGHT-POINTING ANGLE QUOTATION MARK
        0x8A => '\u{2212}', // MINUS SIGN
        0x8B => '\u{2030}', // PER MILLE SIGN
        0x8C => '\u{201E}', // DOUBLE LOW-9 QUOTATION MARK
        0x8D => '\u{201C}', // LEFT DOUBLE QUOTATION MARK
        0x8E => '\u{201D}', // RIGHT DOUBLE QUOTATION MARK
        0x8F => '\u{2018}', // LEFT SINGLE QUOTATION MARK
        0x90 => '\u{2019}', // RIGHT SINGLE QUOTATION MARK
        0x91 => '\u{201A}', // SINGLE LOW-9 QUOTATION MARK
        0x92 => '\u{2122}', // TRADE MARK SIGN
        0x93 => '\u{FB01}', // LATIN SMALL LIGATURE FI
        0x94 => '\u{FB02}', // LATIN SMALL LIGATURE FL
        0x95 => '\u{0141}', // LATIN CAPITAL LETTER L WITH STROKE
        0x96 => '\u{0152}', // LATIN CAPITAL LIGATURE OE
        0x97 => '\u{0160}', // LATIN CAPITAL LETTER S WITH CARON
        0x98 => '\u{0178}', // LATIN CAPITAL LETTER Y WITH DIAERESIS
        0x99 => '\u{017D}', // LATIN CAPITAL LETTER Z WITH CARON
        0x9A => '\u{0131}', // LATIN SMALL LETTER DOTLESS I
        0x9B => '\u{0142}', // LATIN SMALL LETTER L WITH STROKE
        0x9C => '\u{0153}', // LATIN SMALL LIGATURE OE
        0x9D => '\u{0161}', // LATIN SMALL LETTER S WITH CARON
        0x9E => '\u{017E}', // LATIN SMALL LETTER Z WITH CARON
        0x9F => '\u{FFFD}',
        0xA0 => '\u{20AC}', // EURO SIGN
        other => other as char,
    }
}

/// Inspect a parsed `Pdf` and build a read-only `SecurityReport` without executing any action.
#[tracing::instrument(level = "debug", skip(pdf, raw_bytes), fields(bytes = raw_bytes.len()))]
pub(crate) fn scan_security(pdf: &Pdf, raw_bytes: &[u8], limits: Limits) -> SecurityReport {
    let mut report = SecurityReport::default();
    let xref = pdf.xref();
    let mut seen_sig_ids: HashSet<ObjectIdentifier> = HashSet::new();

    // Parse encryption metadata strictly from the active trailer's `/Encrypt` entry (falling
    // back to repaired-PDF detection and flagging `truncated = true` if the trailer could not
    // be resolved cleanly so the UI never displays a green "clean" shield on incomplete scans).
    let (enc_info, enc_complete) = inspect_trailer_encryption(pdf, xref, raw_bytes, limits);
    report.encryption = enc_info;
    if !enc_complete {
        report.truncated = true;
    }

    // Check catalog-level structures: /Names (/JavaScript) and /AcroForm (/XFA, /Fields).
    if let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) {
        if let Some(names) = catalog.get::<Dict<'_>>(b"Names") {
            if names.contains_key(b"JavaScript") {
                report.javascript_count = report.javascript_count.saturating_add(1);
                report.record_blocked(BlockedActionKind::JavaScript);
            }
        }
        if let Some(acro) = catalog.get::<Dict<'_>>(b"AcroForm") {
            if acro.contains_key(b"XFA") {
                report.has_xfa = true;
                report.record_blocked(BlockedActionKind::Xfa);
            }
            if let Some(fields) = acro.get::<Array<'_>>(b"Fields") {
                let mut visited_fields = HashSet::new();
                let mut visited_nodes = 0usize;
                inspect_form_fields(
                    xref,
                    &fields,
                    raw_bytes,
                    &mut report,
                    &mut seen_sig_ids,
                    &mut visited_fields,
                    &mut visited_nodes,
                    0,
                    limits,
                );
            }
        }
    }

    // Bounded scan of indirect objects (and nested inline dicts/arrays) for hidden scripts,
    // launch/submit actions, external streams, active media, oversized images, and signatures.
    let mut scanned = 0usize;
    let mut total_raw_stream_bytes = 0usize;
    for obj in pdf.objects() {
        scanned += 1;
        if scanned > limits.max_objects {
            report.truncated = true;
            break;
        }
        match obj {
            Object::Dict(dict) => {
                inspect_dict_security(
                    &dict,
                    raw_bytes,
                    &mut report,
                    &mut seen_sig_ids,
                    0,
                    limits,
                );
            }
            Object::Array(arr) => {
                inspect_array_security(
                    &arr,
                    raw_bytes,
                    &mut report,
                    &mut seen_sig_ids,
                    0,
                    limits,
                );
            }
            Object::Stream(stream) => {
                let dict = stream.dict();
                // Check declared raw stream `/Length` against raw input/stream ceilings
                // (actual decoded-stream budgets are enforced during streaming preflight).
                if let Some(len) = dict.get::<i64>(b"Length").and_then(|n| usize::try_from(n).ok()) {
                    total_raw_stream_bytes = total_raw_stream_bytes.saturating_add(len);
                    if len > limits.max_stream_bytes
                        || total_raw_stream_bytes > limits.max_total_decompressed_bytes
                    {
                        report.truncated = true;
                    }
                }
                if dict.get::<PdfString<'_>>(b"F").is_some() || dict.get::<Dict<'_>>(b"F").is_some()
                {
                    report.record_blocked(BlockedActionKind::ExternalStream);
                }
                if dict.contains_key(b"OPI") {
                    report.record_blocked(BlockedActionKind::Opi);
                }
                if dict.contains_key(b"Ref") {
                    report.record_blocked(BlockedActionKind::ReferenceXObject);
                }
                if dict
                    .get::<Name<'_>>(b"Subtype")
                    .is_some_and(|n| n.as_str() == "Image")
                {
                    let iw = dict
                        .get::<i64>(b"W")
                        .unwrap_or(0)
                        .max(dict.get::<i64>(b"Width").unwrap_or(0))
                        .max(0) as u64;
                    let ih = dict
                        .get::<i64>(b"H")
                        .unwrap_or(0)
                        .max(dict.get::<i64>(b"Height").unwrap_or(0))
                        .max(0) as u64;
                    if iw.saturating_mul(ih) > limits.max_image_pixels as u64 {
                        report.oversized_images = report.oversized_images.saturating_add(1);
                    }
                }
                inspect_dict_security(
                    dict,
                    raw_bytes,
                    &mut report,
                    &mut seen_sig_ids,
                    0,
                    limits,
                );
            }
            _ => {}
        }
    }

    tracing::info!(
        js = report.javascript_count,
        xfa = report.has_xfa,
        blocked = report.blocked_actions.len(),
        sigs = report.signatures.len(),
        external_links = report.external_links,
        encrypted = report.encryption.encrypted,
        weak_cipher = report.encryption.weak_cipher,
        "security scan complete"
    );

    report
}

/// Outcome of walking the PDF xref `/Prev` (and `/XRefStm`) chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum XrefChainOutcome {
    /// Full xref chain walked cleanly with `depth` `/Prev` hops (no cycles, within budget).
    Complete(usize),
    /// Xref tail or a trailer section could not be resolved structurally (repaired/malformed PDF);
    /// callers should mark `SecurityReport::truncated = true` so inspection never claims clean.
    Incomplete,
}

/// Locate the active trailer dictionary using structured PDF parsing (no arbitrary tail/window
/// caps or raw substring hacks) and inspect its `/Encrypt` entry. Returns `(info, complete)`.
fn inspect_trailer_encryption(
    pdf: &Pdf,
    xref: &XRef,
    raw_bytes: &[u8],
    limits: Limits,
) -> (EncryptionInfo, bool) {
    let ctx = ReaderContext::dummy();
    if let Some(sx_offset) = find_last_startxref_offset(raw_bytes) {
        if let Some(trailer) = read_trailer_dict_at(raw_bytes, sx_offset, &ctx) {
            if !trailer.contains_key(b"Encrypt") {
                return (EncryptionInfo::default(), true);
            }
            if let Some(enc_ref) = trailer.get_ref(b"Encrypt") {
                let id: ObjectIdentifier = enc_ref.into();
                if let Some(dict) = xref.get::<Dict<'_>>(id) {
                    return (parse_encrypt_dict(&dict), true);
                }
                return (
                    EncryptionInfo {
                        encrypted: true,
                        weak_cipher: true,
                        cipher: Some("Unknown".to_string()),
                        ..Default::default()
                    },
                    false,
                );
            }
            if let Some(dict) = trailer.get::<Dict<'_>>(b"Encrypt") {
                return (parse_encrypt_dict(&dict), true);
            }
            return (
                EncryptionInfo {
                    encrypted: true,
                    weak_cipher: true,
                    cipher: Some("Unknown".to_string()),
                    ..Default::default()
                },
                false,
            );
        }
    }

    // Active trailer could not be resolved structurally (e.g. hayro opened a repaired PDF via
    // fallback scan). Scan indirect objects bounded by `max_objects` for a Standard `/Encrypt`
    // dictionary so a repaired weak-cipher PDF is never reported as unencrypted, and always mark
    // inspection incomplete (`false`).
    let mut scanned = 0usize;
    for obj in pdf.objects() {
        scanned += 1;
        if scanned > limits.max_objects {
            break;
        }
        if let Object::Dict(dict) = obj {
            let is_std_encrypt = dict
                .get::<Name<'_>>(b"Filter")
                .is_some_and(|n| n.as_str() == "Standard")
                && dict.contains_key(b"V")
                && dict.contains_key(b"R")
                && dict.contains_key(b"O")
                && dict.contains_key(b"U");
            if is_std_encrypt {
                return (parse_encrypt_dict(&dict), false);
            }
        }
    }
    (EncryptionInfo::default(), false)
}

/// Find the byte offset declared by the last `startxref` marker in `raw_bytes` (scanning backwards
/// from EOF without an arbitrary 2048-byte tail cutoff).
pub(crate) fn find_last_startxref_offset(raw_bytes: &[u8]) -> Option<usize> {
    let needle = b"startxref";
    let pos = raw_bytes.windows(needle.len()).rposition(|w| w == needle)?;
    let mut r = Reader::new(raw_bytes);
    r.jump(pos + needle.len());
    r.skip_white_spaces_and_comments();
    let off = r.read_without_context::<i64>()?;
    usize::try_from(off).ok()
}

/// Parse the trailer dictionary at xref section `offset` using `hayro-syntax`'s structured `Reader`
/// (supports both traditional `xref ... trailer <<...>>` tables of arbitrary size AND cross-reference
/// streams `N G obj << ... >> stream`, properly handling literal strings containing `>>` and comments).
pub(crate) fn read_trailer_dict_at<'a>(
    raw_bytes: &'a [u8],
    offset: usize,
    ctx: &ReaderContext<'a>,
) -> Option<Dict<'a>> {
    let mut endstream_cache = EndstreamScanner::new();
    let mut normal_offsets = HashMap::new();
    read_trailer_section_at(
        raw_bytes,
        offset,
        ctx,
        &mut endstream_cache,
        &mut normal_offsets,
        usize::MAX,
    )
    .map(|(dict, _)| dict)
}

/// Monotonic O(N) `endstream` scanner so repeated `parse_fallback` probes never rescan earlier bytes.
struct EndstreamScanner {
    next: Option<usize>,
    exhausted: bool,
}

impl EndstreamScanner {
    fn new() -> Self {
        Self {
            next: None,
            exhausted: false,
        }
    }

    fn find_from(&mut self, raw_bytes: &[u8], start: usize) -> Option<usize> {
        if self.exhausted {
            return None;
        }
        if let Some(pos) = self.next {
            if pos >= start {
                return Some(pos);
            }
        }
        let tail = raw_bytes.get(start..)?;
        match tail
            .windows(b"endstream".len())
            .position(|w| w == b"endstream")
        {
            Some(rel) => {
                let abs = start + rel;
                self.next = Some(abs);
                Some(abs)
            }
            None => {
                self.next = None;
                self.exhausted = true;
                None
            }
        }
    }
}

fn is_pdf_whitespace(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

fn is_pdf_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

struct TrailerStreamBody<'a> {
    body: &'a [u8],
    body_offset: usize,
    is_genuine_xref: bool,
}

/// Like [`read_trailer_dict_at`], also returning [`TrailerStreamBody`] whenever `offset` holds an
/// indirect stream object (matching `hayro-syntax/src/xref.rs:719-728`, which decodes any stream
/// at `startxref`/`/Prev`/`/XRefStm` without requiring `/Type /XRef`).
/// Also populates `normal_offsets` from traditional `xref` tables so type-2 targets can be resolved.
fn read_trailer_section_at<'a>(
    raw_bytes: &'a [u8],
    offset: usize,
    ctx: &ReaderContext<'a>,
    endstream_scanner: &mut EndstreamScanner,
    normal_offsets: &mut HashMap<u32, usize>,
    max_entries: usize,
) -> Option<(Dict<'a>, Option<TrailerStreamBody<'a>>)> {
    if offset >= raw_bytes.len() {
        return None;
    }
    let mut r = Reader::new(raw_bytes);
    r.jump(offset);
    r.skip_white_spaces_and_comments();

    // Case 1: Indirect stream object (`N G obj << ... >> stream ... endstream`).
    // Always extract the stream body even if `/Type /XRef` is omitted so our bounded decoder
    // runs BEFORE Hayro's `populate_from_xref_stream` can inflate it; mark `!is_genuine_xref`
    // so callers still flag `XrefChainOutcome::Incomplete` when `/Type /XRef` is absent.
    let mut probe = r.clone();
    if probe.read_without_context::<u32>().is_some() {
        probe.skip_white_spaces_and_comments();
        if probe.read_without_context::<i32>().is_some() {
            probe.skip_white_spaces_and_comments();
            if probe.forward_tag(b"obj").is_some() {
                probe.skip_white_spaces_and_comments();
                let dict = probe.read_with_context::<Dict<'a>>(ctx)?;
                let (body, body_offset, _) =
                    slice_raw_stream_after_dict(&mut probe, &dict, endstream_scanner)?;
                let is_genuine_xref = dict
                    .get::<Name<'_>>(b"Type")
                    .is_some_and(|n| n.as_str() == "XRef");
                return Some((
                    dict,
                    Some(TrailerStreamBody {
                        body,
                        body_offset,
                        is_genuine_xref,
                    }),
                ));
            }
        }
    }

    // Case 2: Traditional cross-reference table (`xref` subsections followed by `trailer <<...>>`).
    r.forward_tag(b"xref")?;
    r.skip_white_spaces_and_comments();

    let mut total_rows = 0usize;
    loop {
        r.skip_white_spaces_and_comments();
        if r.forward_tag(b"trailer").is_some() {
            r.skip_white_spaces_and_comments();
            let dict = r.read_with_context::<Dict<'a>>(ctx)?;
            return Some((dict, None));
        }
        // Parse subsection header: `<first_obj_num> <entry_count>`.
        let start_obj = r.read_without_context::<u32>()?;
        r.skip_white_spaces();
        let num_entries = r.read_without_context::<u32>()? as usize;
        r.skip_white_spaces();

        // Advance past `num_entries` xref rows line-by-line (handles standard 20-byte
        // ` \n` / `\r\n` / ` \r` rows as well as 19-byte LF and 21-byte ` \r\n` rows).
        for idx in 0..num_entries {
            if r.at_end() {
                return None;
            }
            let row_start = r.offset();
            r.forward_while(|b| b != b'\n' && b != b'\r');
            let row = &raw_bytes[row_start..r.offset()];
            if total_rows < max_entries && row.len() >= 18 && row[17] == b'n' {
                if let Some(obj_off) = std::str::from_utf8(&row[0..10])
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok())
                {
                    if let Some(obj_num) = start_obj.checked_add(idx as u32) {
                        normal_offsets.entry(obj_num).or_insert(obj_off);
                    }
                }
            }
            total_rows = total_rows.saturating_add(1);
            if r.peek_byte() == Some(b'\r') {
                r.forward();
                if r.peek_byte() == Some(b'\n') {
                    r.forward();
                }
            } else if r.peek_byte() == Some(b'\n') {
                r.forward();
            } else {
                return None;
            }
        }
    }
}

/// Extract `(raw_slice, body_start_offset, end_after_endstream)` of a PDF `stream ... endstream`
/// immediately following a parsed stream dictionary in `reader`, matching
/// `hayro-syntax/src/object/stream.rs:321-360` (`parse_proper` requiring `endstream` immediately
/// after `/Length` bytes, else `parse_fallback` scanning to `endstream` + trimming trailing PDF
/// whitespace, and allowing spaces/tabs between `stream` and EOL).
fn slice_raw_stream_after_dict<'a>(
    reader: &mut Reader<'a>,
    dict: &Dict<'a>,
    endstream_scanner: &mut EndstreamScanner,
) -> Option<(&'a [u8], usize, usize)> {
    reader.skip_white_spaces_and_comments();
    reader.forward_tag(b"stream")?;
    // Match `hayro-syntax`'s `skip_blanks_before_eol`.
    while matches!(reader.peek_byte(), Some(b' ' | b'\t')) {
        reader.forward();
    }
    if reader.forward_tag(b"\n").is_none()
        && reader.forward_tag(b"\r\n").is_none()
        && reader.forward_tag(b"\r").is_none()
    {
        return None;
    }
    let start = reader.offset();

    // `parse_proper`: only trust `/Length` when `endstream` immediately follows after whitespace.
    if let Some(len) = dict.get::<u32>(b"Length").map(|n| n as usize) {
        if let Some(end) = start.checked_add(len) {
            if let Some(slice) = reader.data.get(start..end) {
                let mut check = reader.clone();
                check.jump(end);
                check.skip_white_spaces();
                if check.forward_tag(b"endstream").is_some() {
                    return Some((slice, start, check.offset()));
                }
            }
        }
    }

    // `parse_fallback`: scan to the next `endstream` and trim trailing PDF whitespace.
    let end_abs = endstream_scanner.find_from(reader.data, start)?;
    let tail = reader.data.get(start..end_abs)?;
    let mut data_end = tail.len();
    while data_end > 0 && is_pdf_whitespace(tail[data_end - 1]) {
        data_end -= 1;
    }
    let end_after = end_abs.saturating_add(b"endstream".len());
    Some((&tail[..data_end], start, end_after))
}

fn read_be_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    let mut val = 0u64;
    for &b in bytes {
        val = (val << 8) | u64::from(b);
    }
    Some(val)
}

/// Extract type-1 normal offsets and type-2 compressed object-stream target numbers from a
/// bounded-decoded XRef stream, matching `hayro-syntax/src/xref.rs:812-940`.
fn parse_xref_stream_entries(
    dict: &Dict<'_>,
    decoded: &[u8],
    max_entries: usize,
    normal_offsets: &mut HashMap<u32, usize>,
    type2_targets: &mut HashSet<u32>,
) {
    let Some(size) = dict.get::<u32>(b"Size") else {
        return;
    };
    let Some([f1_len, f2_len, f3_len]) = dict.get::<[u8; 3]>(b"W") else {
        return;
    };
    if f1_len > 8 || f2_len == 0 || f2_len > 8 || f3_len > 8 {
        return;
    }
    let entry_len = (f1_len as usize) + (f2_len as usize) + (f3_len as usize);
    if entry_len == 0 {
        return;
    }

    let subsections: Vec<(u32, u32)> = if let Some(arr) = dict.get::<Array<'_>>(b"Index") {
        arr.iter::<(u32, u32)>().collect()
    } else {
        vec![(0, size)]
    };

    let mut pos = 0usize;
    let mut seen = 0usize;
    for (start, count) in subsections {
        for i in 0..count {
            if seen >= max_entries {
                return;
            }
            seen += 1;
            let Some(end) = pos.checked_add(entry_len) else {
                return;
            };
            if end > decoded.len() {
                return;
            }
            let row = &decoded[pos..end];
            pos = end;

            let f_type = if f1_len == 0 {
                1u64
            } else {
                let Some(t) = read_be_u64(&row[..f1_len as usize]) else {
                    return;
                };
                t
            };
            let f2_slice = &row[f1_len as usize..f1_len as usize + f2_len as usize];
            let Some(f2_val) = read_be_u64(f2_slice) else {
                return;
            };
            let Some(obj_num) = start.checked_add(i) else {
                return;
            };
            match f_type {
                0 => {}
                1 => {
                    if let Ok(off) = usize::try_from(f2_val) {
                        normal_offsets.entry(obj_num).or_insert(off);
                    }
                }
                2 => {
                    if let Ok(stm_num) = u32::try_from(f2_val) {
                        type2_targets.insert(stm_num);
                    }
                }
                _ => return,
            }
        }
    }
}

/// True if `dict` declares any stream filter other than empty or `/Crypt` alone, or has an
/// unresolvable indirect `/Filter` / `/DecodeParms` reference.
fn has_non_crypt_or_unresolved_filter(dict: &Dict<'_>) -> bool {
    // External stream file spec (`/F` as String or Dict) is blocked, not compressed.
    let filter_key: Option<&[u8]> = if dict.contains_key(b"Filter") {
        Some(b"Filter")
    } else if dict.contains_key(b"F") {
        if matches!(
            dict.get::<Object<'_>>(b"F"),
            Some(Object::String(_) | Object::Dict(_))
        ) {
            None
        } else {
            Some(b"F")
        }
    } else {
        None
    };

    if let Some(key) = filter_key {
        let Some(obj) = dict.get::<Object<'_>>(key) else {
            // Present key that failed to resolve (e.g. indirect `/Filter 9 0 R` pre-open) -> fail closed.
            return true;
        };
        match obj {
            Object::Name(n) => {
                if n.as_str() != "Crypt" {
                    return true;
                }
            }
            Object::Array(arr) => {
                let raw_count = arr.raw_iter().count();
                let mut resolved = 0usize;
                for item in arr.iter::<Object<'_>>() {
                    resolved += 1;
                    match item {
                        Object::Name(n) if n.as_str() == "Crypt" => {}
                        _ => return true,
                    }
                }
                if resolved != raw_count {
                    return true;
                }
            }
            Object::Null(_) => {}
            _ => return true,
        }
    }
    false
}

fn dict_indicates_encryption(dict: &Dict<'_>) -> bool {
    if dict.contains_key(b"Encrypt") {
        return true;
    }
    dict.get::<Name<'_>>(b"Filter")
        .is_some_and(|n| n.as_str() == "Standard")
        && dict.contains_key(b"V")
        && dict.contains_key(b"R")
        && dict.contains_key(b"O")
        && dict.contains_key(b"U")
}

/// Walk the actual xref `/Prev` (and hybrid `/XRefStm`) trailer chain starting from `startxref`,
/// strictly rejecting cycles, excessive depth (with subtree-height memoization for deeper
/// revisits), and XRef / Object Stream decompression bombs BEFORE `Pdf::new_with_password` runs.
pub(crate) fn verify_xref_prev_chain(raw_bytes: &[u8], limits: Limits) -> Result<XrefChainOutcome> {
    let max_depth = limits.max_xref_prev_depth;
    let mut total_decoded = 0usize;
    let mut has_encrypt = false;
    let mut normal_offsets: HashMap<u32, usize> = HashMap::new();
    let mut type2_targets: HashSet<u32> = HashSet::new();
    let mut checked_bodies: HashSet<(usize, usize)> = HashSet::new();

    let (root_height, incomplete) = match find_last_startxref_offset(raw_bytes) {
        Some(start_offset) if start_offset < raw_bytes.len() => {
            let ctx = ReaderContext::dummy();
            let mut active = HashSet::new();
            let mut memo: HashMap<usize, (usize, bool)> = HashMap::new();
            walk_xref_chain(
                raw_bytes,
                start_offset,
                0,
                max_depth,
                limits,
                &ctx,
                &mut active,
                &mut memo,
                &mut total_decoded,
                &mut has_encrypt,
                &mut normal_offsets,
                &mut type2_targets,
                &mut checked_bodies,
            )?
        }
        _ => (0, true),
    };

    // Single linear O(N) pre-open scan verifying every candidate Object Stream (by `/Type /ObjStm`
    // including hex-escaped `/Obj#53tm`, `/N`+`/First`, or type-2 XRef target) and any XRef
    // streams, plus fail-closed rejection of compressed encrypted Object Streams that cannot be
    // bounded-verified prior to decryption.
    preflight_raw_object_streams(
        raw_bytes,
        limits,
        has_encrypt,
        &normal_offsets,
        &type2_targets,
        &mut checked_bodies,
        &mut total_decoded,
    )?;

    if incomplete {
        Ok(XrefChainOutcome::Incomplete)
    } else {
        Ok(XrefChainOutcome::Complete(root_height))
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_xref_chain(
    raw_bytes: &[u8],
    offset: usize,
    depth: usize,
    max_depth: usize,
    limits: Limits,
    ctx: &ReaderContext<'_>,
    active: &mut HashSet<usize>,
    memo: &mut HashMap<usize, (usize, bool)>,
    total_decoded: &mut usize,
    has_encrypt: &mut bool,
    normal_offsets: &mut HashMap<u32, usize>,
    type2_targets: &mut HashSet<u32>,
    checked_bodies: &mut HashSet<(usize, usize)>,
) -> Result<(usize, bool)> {
    if !active.insert(offset) {
        return Err(Error::BudgetExceeded(
            "PDF xref /Prev chain contains a cycle".to_string(),
        ));
    }
    if depth > max_depth {
        active.remove(&offset);
        return Err(Error::BudgetExceeded(format!(
            "PDF xref /Prev chain depth ({depth}) exceeds limit ({max_depth})"
        )));
    }

    if let Some(&(subtree_height, had_incomplete)) = memo.get(&offset) {
        active.remove(&offset);
        if depth.saturating_add(subtree_height) > max_depth {
            return Err(Error::BudgetExceeded(format!(
                "PDF xref /Prev chain depth ({}) exceeds limit ({max_depth})",
                depth.saturating_add(subtree_height)
            )));
        }
        return Ok((subtree_height, had_incomplete));
    }

    let mut endstream_scanner = EndstreamScanner::new();
    let max_entries = limits.max_objects.saturating_add(4096);
    let Some((trailer, xref_stream_info)) = read_trailer_section_at(
        raw_bytes,
        offset,
        ctx,
        &mut endstream_scanner,
        normal_offsets,
        max_entries,
    ) else {
        active.remove(&offset);
        memo.insert(offset, (0, true));
        return Ok((0, true));
    };

    if dict_indicates_encryption(&trailer) {
        *has_encrypt = true;
    }

    let mut incomplete = false;

    // Bounded decompression check on ANY stream at `startxref` / `/Prev` / `/XRefStm` before
    // Hayro decodes it (even if `/Type /XRef` is omitted, matching Hayro's `populate_from_xref_stream`).
    // Per ISO 32000-1 §7.5.8.2, cross-reference streams are never encrypted.
    if let Some(TrailerStreamBody {
        body,
        body_offset,
        is_genuine_xref,
    }) = xref_stream_info
    {
        if !is_genuine_xref {
            incomplete = true;
        }
        if checked_bodies.insert((body_offset, body.len())) {
            let remaining = limits
                .max_total_decompressed_bytes
                .saturating_sub(*total_decoded);
            match decode_raw_bytes_bounded(body, &trailer, limits, remaining, None, true, None) {
                Ok((decoded_opt, decoded_len)) => {
                    *total_decoded = total_decoded.saturating_add(decoded_len);
                    if *total_decoded > limits.max_total_decompressed_bytes {
                        active.remove(&offset);
                        return Err(Error::BudgetExceeded(
                            "PDF XRef streams exceed total decompression budget".to_string(),
                        ));
                    }
                    if let Some(decoded) = decoded_opt {
                        parse_xref_stream_entries(
                            &trailer,
                            &decoded,
                            max_entries,
                            normal_offsets,
                            type2_targets,
                        );
                    }
                }
                Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
                    active.remove(&offset);
                    return Err(Error::BudgetExceeded(
                        "PDF XRef stream exceeds decompression budget or failed bounded decode"
                            .to_string(),
                    ));
                }
                Err(StreamDecodeErr::ImageTooLarge) => {
                    active.remove(&offset);
                    return Err(Error::BudgetExceeded(
                        "PDF XRef stream uses disallowed image codec".to_string(),
                    ));
                }
                Err(StreamDecodeErr::Cancelled) => {
                    active.remove(&offset);
                    return Err(Error::Cancelled);
                }
            }
        }
    }

    let mut max_child_height = 0usize;

    for key in [b"Prev".as_slice(), b"XRefStm".as_slice()] {
        if !trailer.contains_key(key) {
            continue;
        }
        let Some(next_off) = trailer
            .get::<i64>(key)
            .and_then(|v| usize::try_from(v).ok())
            .filter(|&off| off < raw_bytes.len())
        else {
            // Present `/Prev` or `/XRefStm` that is unreadable or out of range marks incomplete.
            incomplete = true;
            continue;
        };
        let (child_h, child_inc) = walk_xref_chain(
            raw_bytes,
            next_off,
            depth + 1,
            max_depth,
            limits,
            ctx,
            active,
            memo,
            total_decoded,
            has_encrypt,
            normal_offsets,
            type2_targets,
            checked_bodies,
        )?;
        max_child_height = max_child_height.max(child_h.saturating_add(1));
        incomplete |= child_inc;
    }

    active.remove(&offset);
    memo.insert(offset, (max_child_height, incomplete));
    Ok((max_child_height, incomplete))
}

/// Skip a PDF literal string starting at `raw_bytes[pos] == b'('`, honoring backslash escapes and
/// nested parentheses so literal string text is never mistaken for `<<` dictionaries or `obj`.
fn skip_pdf_literal_string(raw_bytes: &[u8], mut pos: usize) -> usize {
    let mut depth = 0usize;
    while pos < raw_bytes.len() {
        match raw_bytes[pos] {
            b'\\' => {
                pos = pos.saturating_add(2);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                pos += 1;
                if depth == 0 {
                    return pos;
                }
                continue;
            }
            _ => {}
        }
        pos += 1;
    }
    raw_bytes.len()
}

/// Single linear O(N) pre-open verification of every candidate Object Stream and XRef stream in
/// `raw_bytes` BEFORE `Pdf::new_with_password` can invoke Hayro's unbounded `ObjectStream::new`
/// or `fallback_xref_map_inner` repair scanner.
fn preflight_raw_object_streams(
    raw_bytes: &[u8],
    limits: Limits,
    initial_has_encrypt: bool,
    normal_offsets: &HashMap<u32, usize>,
    type2_targets: &HashSet<u32>,
    checked_bodies: &mut HashSet<(usize, usize)>,
    total_decoded: &mut usize,
) -> Result<()> {
    let ctx = ReaderContext::dummy();
    let last_dict_close = raw_bytes.windows(2).rposition(|w| w == b">>");
    let mut endstream_scanner = EndstreamScanner::new();
    let mut has_encrypt = initial_has_encrypt;

    // `(body_offset, body_slice, dict, is_objstm_candidate, is_xref_candidate)`
    let mut candidates: Vec<(usize, &[u8], Dict<'_>, bool, bool)> = Vec::new();
    let mut seen_candidate_offsets: HashSet<(usize, usize)> = HashSet::new();

    // 1. Direct offset lookup for every type-2 XRef target whose byte offset was declared in the
    //    XRef stream/table (catches target streams even if they omit `/Type`, `/N`, and `/First`,
    //    or if their `N G obj` header is unusual).
    for &target_obj_num in type2_targets {
        let Some(&off) = normal_offsets.get(&target_obj_num) else {
            continue;
        };
        if off >= raw_bytes.len() {
            continue;
        }
        let mut r = Reader::new(raw_bytes);
        r.jump(off);
        r.skip_white_spaces_and_comments();
        let mut probe = r.clone();
        if probe.read_without_context::<u32>().is_some() {
            probe.skip_white_spaces_and_comments();
            if probe.read_without_context::<i32>().is_some() {
                probe.skip_white_spaces_and_comments();
                if probe.forward_tag(b"obj").is_some() {
                    probe.skip_white_spaces_and_comments();
                    if let Some(dict) = probe.read_with_context::<Dict<'_>>(&ctx) {
                        if dict_indicates_encryption(&dict) {
                            has_encrypt = true;
                        }
                        let mut local_scanner = EndstreamScanner::new();
                        if let Some((body, body_off, _)) =
                            slice_raw_stream_after_dict(&mut probe, &dict, &mut local_scanner)
                        {
                            if seen_candidate_offsets.insert((body_off, body.len())) {
                                let is_xref = dict
                                    .get::<Name<'_>>(b"Type")
                                    .is_some_and(|n| n.as_str() == "XRef");
                                candidates.push((body_off, body, dict, true, is_xref));
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Single linear O(N) forward scan over `raw_bytes` (zero backtracking, zero 4 KiB dict
    //    lookback limit, handles hex-escaped `/Obj#53tm`, decoy streams, and repaired `/Encrypt`).
    let mut pos = 0usize;
    let mut last_obj_num: Option<u32> = None;
    let len = raw_bytes.len();

    while pos < len {
        let b = raw_bytes[pos];
        if is_pdf_whitespace(b) {
            pos += 1;
            continue;
        }
        if b == b'%' {
            while pos < len && raw_bytes[pos] != b'\n' && raw_bytes[pos] != b'\r' {
                pos += 1;
            }
            continue;
        }
        if b == b'(' {
            pos = skip_pdf_literal_string(raw_bytes, pos);
            continue;
        }
        if b.is_ascii_digit() {
            let mut probe = Reader::new(raw_bytes);
            probe.jump(pos);
            if let Some(obj_num) = probe.read_without_context::<u32>() {
                probe.skip_white_spaces_and_comments();
                if probe.read_without_context::<i32>().is_some() {
                    probe.skip_white_spaces_and_comments();
                    if probe.forward_tag(b"obj").is_some()
                        && probe
                            .peek_byte()
                            .is_none_or(|nb| is_pdf_whitespace(nb) || is_pdf_delimiter(nb))
                    {
                        last_obj_num = Some(obj_num);
                        pos = probe.offset();
                        continue;
                    }
                }
            }
            while pos < len && raw_bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            continue;
        }
        if b == b'<' && raw_bytes.get(pos + 1) == Some(&b'<') {
            if last_dict_close.is_none_or(|close_pos| pos >= close_pos) {
                pos += 2;
                continue;
            }
            let mut r = Reader::new(raw_bytes);
            r.jump(pos);
            if let Some(dict) = r.read_with_context::<Dict<'_>>(&ctx) {
                let after_dict = r.offset();
                if dict_indicates_encryption(&dict) {
                    has_encrypt = true;
                }
                let is_objstm_type = dict
                    .get::<Name<'_>>(b"Type")
                    .is_some_and(|n| n.as_str() == "ObjStm");
                let is_xref_type = dict
                    .get::<Name<'_>>(b"Type")
                    .is_some_and(|n| n.as_str() == "XRef");
                let has_objstm_keys = dict.contains_key(b"N") && dict.contains_key(b"First");
                let is_type2_target = last_obj_num.is_some_and(|n| type2_targets.contains(&n));

                let is_objstm_cand =
                    is_objstm_type || is_type2_target || (!is_xref_type && has_objstm_keys);

                if is_objstm_cand || is_xref_type {
                    if let Some((body, body_off, _)) =
                        slice_raw_stream_after_dict(&mut r, &dict, &mut endstream_scanner)
                    {
                        if seen_candidate_offsets.insert((body_off, body.len())) {
                            candidates.push((body_off, body, dict, is_objstm_cand, is_xref_type));
                        }
                    }
                }
                // Always resume right after `>>` (never skip past `endstream`) so a decoy stream
                // with a fake `/Length` or missing `endstream` can never hide a real `ObjStm`.
                pos = after_dict.max(pos + 2);
                last_obj_num = None;
                continue;
            }
            pos += 2;
            continue;
        }
        if is_pdf_delimiter(b) {
            pos += 1;
        } else {
            pos += 1;
            while pos < len && !is_pdf_whitespace(raw_bytes[pos]) && !is_pdf_delimiter(raw_bytes[pos])
            {
                pos += 1;
            }
        }
    }

    // 3. Enforce bounded decompression on every discovered candidate stream now that `has_encrypt`
    //    is known across the entire file (including repaired trailers).
    for (body_off, body, dict, is_objstm_cand, is_xref_cand) in candidates {
        if body.len() > limits.max_stream_bytes {
            return Err(Error::BudgetExceeded(
                "PDF Object/XRef Stream exceeds single-stream size budget".to_string(),
            ));
        }

        if is_objstm_cand && has_encrypt {
            if has_non_crypt_or_unresolved_filter(&dict) {
                return Err(Error::EncryptionUnsupported(
                    "encrypted PDFs with compressed object streams cannot be bounded-verified before decryption"
                        .to_string(),
                ));
            }
            // Uncompressed encrypted ObjStm: decoded byte count equals raw body length.
            if checked_bodies.insert((body_off, body.len())) {
                *total_decoded = total_decoded.saturating_add(body.len());
                if *total_decoded > limits.max_total_decompressed_bytes {
                    return Err(Error::BudgetExceeded(
                        "PDF Object Streams exceed total decompression budget".to_string(),
                    ));
                }
            }
            continue;
        }

        if (is_objstm_cand || is_xref_cand) && checked_bodies.insert((body_off, body.len())) {
            let remaining = limits
                .max_total_decompressed_bytes
                .saturating_sub(*total_decoded);
            match decode_raw_bytes_bounded(body, &dict, limits, remaining, None, false, None) {
                Ok((_, decoded_len)) => {
                    *total_decoded = total_decoded.saturating_add(decoded_len);
                    if *total_decoded > limits.max_total_decompressed_bytes {
                        return Err(Error::BudgetExceeded(
                            "PDF Object/XRef Streams exceed total decompression budget".to_string(),
                        ));
                    }
                }
                Err(StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed) => {
                    return Err(Error::BudgetExceeded(
                        "PDF Object/XRef Stream exceeds decompression budget or failed bounded decode"
                            .to_string(),
                    ));
                }
                Err(StreamDecodeErr::ImageTooLarge) => {
                    return Err(Error::BudgetExceeded(
                        "PDF Object/XRef Stream uses disallowed image codec".to_string(),
                    ));
                }
                Err(StreamDecodeErr::Cancelled) => return Err(Error::Cancelled),
            }
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CfmKind {
    Identity,
    Rc4,
    Aes128,
    Aes256,
    Unknown,
}

fn parse_encrypt_dict(dict: &Dict<'_>) -> EncryptionInfo {
    let version = dict.get::<i64>(b"V").and_then(|v| i32::try_from(v).ok());
    let revision = dict.get::<i64>(b"R").and_then(|r| i32::try_from(r).ok());
    let permissions = dict.get::<i64>(b"P").and_then(|p| i32::try_from(p).ok());
    let key_len = dict.get::<i64>(b"Length").unwrap_or(40);

    let resolve_cfm = |key: &[u8], optional: bool| -> Option<CfmKind> {
        // Distinguish absent keys (spec default) from present-but-unreadable selectors (Unknown).
        if !dict.contains_key(key) {
            return if optional {
                None
            } else {
                Some(CfmKind::Identity)
            };
        }
        let Some(name_obj) = dict.get::<Name<'_>>(key) else {
            return Some(CfmKind::Unknown);
        };
        let name = name_obj.as_str();
        if name == "Identity" {
            return Some(CfmKind::Identity);
        }
        let cfm = dict
            .get::<Dict<'_>>(b"CF")
            .and_then(|cf| cf.get::<Dict<'_>>(name.as_bytes()))
            .and_then(|entry| entry.get::<Name<'_>>(b"CFM"));
        Some(match cfm.as_ref().map(|n| n.as_str()) {
            Some("None") => CfmKind::Identity,
            Some("V2") => CfmKind::Rc4,
            Some("AESV2") => CfmKind::Aes128,
            Some("AESV3") => CfmKind::Aes256,
            _ => CfmKind::Unknown,
        })
    };

    let mut filters = Vec::with_capacity(3);
    if let Some(f) = resolve_cfm(b"StmF", false) {
        filters.push(f);
    }
    if let Some(f) = resolve_cfm(b"StrF", false) {
        filters.push(f);
    }
    if let Some(f) = resolve_cfm(b"EFF", true) {
        filters.push(f);
    }

    let (cipher, weak_cipher) = match version {
        Some(1) => ("RC4-40".to_string(), true),
        Some(2) | Some(3) => {
            if key_len <= 40 {
                ("RC4-40".to_string(), true)
            } else {
                ("RC4-128".to_string(), true)
            }
        }
        Some(4) => {
            if filters.contains(&CfmKind::Unknown) {
                ("Unknown".to_string(), true)
            } else if filters.contains(&CfmKind::Rc4) {
                ("RC4-128".to_string(), true)
            } else if filters.contains(&CfmKind::Aes256) {
                ("AES-256".to_string(), false)
            } else if filters.contains(&CfmKind::Aes128) {
                ("AES-128".to_string(), false)
            } else {
                ("Identity".to_string(), false)
            }
        }
        Some(5) => {
            // PDF 1.7 ExtensionLevel 3 V5/R5 had a known password-hash flaw fixed in R6 (ISO 32000-2).
            let legacy_r5 = revision == Some(5);
            if filters.contains(&CfmKind::Unknown) {
                ("Unknown".to_string(), true)
            } else if filters.contains(&CfmKind::Rc4) {
                ("RC4-128".to_string(), true)
            } else if filters.contains(&CfmKind::Aes256) {
                ("AES-256".to_string(), legacy_r5)
            } else if filters.contains(&CfmKind::Aes128) {
                ("AES-128".to_string(), legacy_r5)
            } else if filters.iter().all(|&f| f == CfmKind::Identity) {
                ("Identity".to_string(), legacy_r5)
            } else {
                ("Unknown".to_string(), true)
            }
        }
        _ => ("Unknown".to_string(), true),
    };

    EncryptionInfo {
        encrypted: true,
        weak_cipher,
        version,
        revision,
        cipher: Some(cipher),
        permissions,
    }
}

fn inspect_array_security(
    arr: &Array<'_>,
    raw_bytes: &[u8],
    report: &mut SecurityReport,
    seen_sig_ids: &mut HashSet<ObjectIdentifier>,
    depth: usize,
    limits: Limits,
) {
    if depth >= limits.max_depth {
        report.truncated = true;
        return;
    }
    for item in arr.raw_iter() {
        if let MaybeRef::NotRef(obj) = item {
            match obj {
                Object::Dict(d) => inspect_dict_security(
                    &d,
                    raw_bytes,
                    report,
                    seen_sig_ids,
                    depth + 1,
                    limits,
                ),
                Object::Array(a) => inspect_array_security(
                    &a,
                    raw_bytes,
                    report,
                    seen_sig_ids,
                    depth + 1,
                    limits,
                ),
                _ => {}
            }
        }
    }
}

fn inspect_dict_security(
    dict: &Dict<'_>,
    raw_bytes: &[u8],
    report: &mut SecurityReport,
    seen_sig_ids: &mut HashSet<ObjectIdentifier>,
    depth: usize,
    limits: Limits,
) {
    if depth >= limits.max_depth {
        report.truncated = true;
        return;
    }
    let has_js_key = dict.contains_key(b"JS");
    let action_s = dict.get::<Name<'_>>(b"S");
    let is_js_action = action_s.as_ref().is_some_and(|n| n.as_str() == "JavaScript");
    if has_js_key || is_js_action {
        report.javascript_count = report.javascript_count.saturating_add(1);
        report.record_blocked(BlockedActionKind::JavaScript);
    }
    if let Some(s) = action_s {
        match s.as_str() {
            "JavaScript" => {}
            "Launch" => report.record_blocked(BlockedActionKind::Launch),
            "SubmitForm" => report.record_blocked(BlockedActionKind::SubmitForm),
            "ResetForm" => report.record_blocked(BlockedActionKind::ResetForm),
            "ImportData" => report.record_blocked(BlockedActionKind::ImportData),
            "GoToR" => report.record_blocked(BlockedActionKind::GoToRemote),
            "GoToE" => report.record_blocked(BlockedActionKind::GoToEmbedded),
            "GoTo3DView" => report.record_blocked(BlockedActionKind::GoTo3DView),
            "Sound" | "Movie" | "Rendition" | "RichMediaExecute" => {
                report.record_blocked(BlockedActionKind::ActiveMedia)
            }
            "URI" => {
                report.external_links = report.external_links.saturating_add(1);
            }
            _ => {}
        }
    }
    if dict.contains_key(b"OPI") {
        report.record_blocked(BlockedActionKind::Opi);
    }
    if dict.contains_key(b"Ref")
        && dict
            .get::<Name<'_>>(b"Subtype")
            .is_some_and(|n| n.as_str() == "Form")
    {
        report.record_blocked(BlockedActionKind::ReferenceXObject);
    }
    if let Some(subtype) = dict.get::<Name<'_>>(b"Subtype") {
        if matches!(subtype.as_str(), "RichMedia" | "3D" | "Movie" | "Sound") {
            report.record_blocked(BlockedActionKind::ActiveMedia);
        }
    }
    // Detect standalone signature dictionaries (/Type /Sig) deduplicated by ObjectIdentifier.
    if dict
        .get::<Name<'_>>(b"Type")
        .is_some_and(|n| n.as_str() == "Sig")
        && dict.contains_key(b"ByteRange")
    {
        let should_push = match dict.obj_id() {
            Some(id) => seen_sig_ids.insert(id),
            None => true,
        };
        if should_push {
            let summary = parse_sig_dict("", dict, raw_bytes, limits.max_string_bytes);
            if dict.obj_id().is_some() || !report.signatures.contains(&summary) {
                report.signatures.push(summary);
            }
        }
    }

    // Recurse into nested inline dictionaries & arrays (indirect refs are visited by `pdf.objects()`).
    for (_, val) in dict.entries() {
        if let MaybeRef::NotRef(obj) = val {
            match obj {
                Object::Dict(child) => {
                    inspect_dict_security(
                        &child,
                        raw_bytes,
                        report,
                        seen_sig_ids,
                        depth + 1,
                        limits,
                    );
                }
                Object::Array(arr) => {
                    inspect_array_security(
                        &arr,
                        raw_bytes,
                        report,
                        seen_sig_ids,
                        depth + 1,
                        limits,
                    );
                }
                _ => {}
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn inspect_form_fields(
    xref: &XRef,
    fields: &Array<'_>,
    raw_bytes: &[u8],
    report: &mut SecurityReport,
    seen_sig_ids: &mut HashSet<ObjectIdentifier>,
    visited_fields: &mut HashSet<ObjectIdentifier>,
    visited_nodes: &mut usize,
    depth: usize,
    limits: Limits,
) {
    if depth >= limits.max_depth {
        report.truncated = true;
        return;
    }
    for item in fields.raw_iter() {
        if *visited_nodes >= limits.max_objects {
            report.truncated = true;
            return;
        }
        *visited_nodes += 1;

        let field = match item {
            MaybeRef::Ref(r) => {
                let id: ObjectIdentifier = r.into();
                if !visited_fields.insert(id) {
                    continue;
                }
                let Some(d) = xref.get::<Dict<'_>>(id) else {
                    continue;
                };
                d
            }
            MaybeRef::NotRef(Object::Dict(d)) => d,
            _ => continue,
        };

        if field
            .get::<Name<'_>>(b"FT")
            .is_some_and(|ft| ft.as_str() == "Sig")
        {
            let field_name = field
                .get::<PdfString<'_>>(b"T")
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), limits.max_string_bytes))
                .unwrap_or_default();
            if let Some(v) = field.get::<Dict<'_>>(b"V") {
                let sig_id = field
                    .get_ref(b"V")
                    .map(ObjectIdentifier::from)
                    .or_else(|| v.obj_id());
                let should_push = match sig_id {
                    Some(id) => seen_sig_ids.insert(id),
                    None => true,
                };
                if should_push {
                    let summary = parse_sig_dict(&field_name, &v, raw_bytes, limits.max_string_bytes);
                    report.signatures.push(summary);
                }
            }
        }
        if let Some(kids) = field.get::<Array<'_>>(b"Kids") {
            inspect_form_fields(
                xref,
                &kids,
                raw_bytes,
                report,
                seen_sig_ids,
                visited_fields,
                visited_nodes,
                depth + 1,
                limits,
            );
        }
    }
}

fn parse_sig_dict(
    field_name: &str,
    v: &Dict<'_>,
    raw_bytes: &[u8],
    max_string_bytes: usize,
) -> SignatureSummary {
    let signer_name = v
        .get::<PdfString<'_>>(b"Name")
        .map(|s| decode_pdf_string_bounded(s.as_bytes(), max_string_bytes));
    let reason = v
        .get::<PdfString<'_>>(b"Reason")
        .map(|s| decode_pdf_string_bounded(s.as_bytes(), max_string_bytes));
    let signing_time = v
        .get::<PdfString<'_>>(b"M")
        .map(|s| decode_pdf_string_bounded(s.as_bytes(), max_string_bytes));
    let sub_filter = v.get::<Name<'_>>(b"SubFilter").map(|n| n.as_str().to_string());
    let contents_bytes = v
        .get::<PdfString<'_>>(b"Contents")
        .map(|s| s.as_bytes().to_vec());
    let contents_len = contents_bytes.as_ref().map(|b| b.len()).unwrap_or(0);

    let file_len = raw_bytes.len();
    let covers_whole_document = v
        .get::<Array<'_>>(b"ByteRange")
        .map(|arr| {
            // Require strictly 4 integer items (do not silently skip non-integer entries).
            let raw_count = arr.raw_iter().count();
            let nums: Vec<i64> = arr.iter::<i64>().collect();
            if raw_count != 4 || nums.len() != 4 || nums.iter().any(|&n| n < 0) {
                return false;
            }
            let (a0, l0, a1, l1) = (
                nums[0] as usize,
                nums[1] as usize,
                nums[2] as usize,
                nums[3] as usize,
            );
            let Some(gap_start) = a0.checked_add(l0) else {
                return false;
            };
            let Some(end) = a1.checked_add(l1) else {
                return false;
            };
            if a0 != 0 || l0 == 0 || gap_start > a1 || end != file_len {
                return false;
            }
            let gap = &raw_bytes[gap_start..a1];
            let Some(expected_contents) = contents_bytes.as_deref() else {
                return false;
            };
            // Verify the excluded ByteRange gap is a PDF hex string `<...>` whose decoded bytes
            // match this signature dictionary's `/Contents` payload.
            decode_pdf_hex_gap(gap).is_some_and(|decoded| decoded == expected_contents)
        })
        .unwrap_or(false);

    SignatureSummary {
        field_name: field_name.to_string(),
        signer_name,
        reason,
        signing_time,
        sub_filter,
        verified: false,
        covers_whole_document,
        contents_len,
    }
}

fn decode_pdf_hex_gap(gap: &[u8]) -> Option<Vec<u8>> {
    if gap.len() < 2 || gap.first() != Some(&b'<') || gap.last() != Some(&b'>') {
        return None;
    }
    let mut nibbles = Vec::with_capacity(gap.len());
    for &b in &gap[1..gap.len() - 1] {
        if b.is_ascii_whitespace() {
            continue;
        }
        let v = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        nibbles.push(v);
    }
    let mut out = Vec::with_capacity(nibbles.len().div_ceil(2));
    let mut i = 0;
    while i < nibbles.len() {
        let hi = nibbles[i];
        let lo = nibbles.get(i + 1).copied().unwrap_or(0);
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

#[cfg(test)]
mod security_unit_tests {
    use super::*;

    fn parse_dict_bytes(bytes: &[u8]) -> Dict<'_> {
        let mut r = Reader::new(bytes);
        let ctx = ReaderContext::dummy();
        r.read_with_context::<Dict<'_>>(&ctx).expect("valid dict")
    }

    #[test]
    fn parse_encrypt_dict_handles_v4_v5_unknown_and_eff_filters() {
        // V4 with unknown CF filter must report Unknown + weak_cipher=true (never collapse to Identity).
        let v4_unknown = parse_dict_bytes(
            b"<< /Filter /Standard /V 4 /R 4 /StmF /MissingCF /StrF /MissingCF >>",
        );
        let info = parse_encrypt_dict(&v4_unknown);
        assert!(info.encrypted);
        assert!(info.weak_cipher);
        assert_eq!(info.cipher.as_deref(), Some("Unknown"));

        // V4 with AESV2 stream filter but V2 (RC4) string filter -> weak RC4-128.
        let v4_mixed = parse_dict_bytes(
            b"<< /Filter /Standard /V 4 /R 4 /StmF /AesCF /StrF /Rc4CF /CF << /AesCF << /CFM /AESV2 >> /Rc4CF << /CFM /V2 >> >> >>",
        );
        let info_mixed = parse_encrypt_dict(&v4_mixed);
        assert!(info_mixed.weak_cipher);
        assert_eq!(info_mixed.cipher.as_deref(), Some("RC4-128"));

        // V4 with weak /EFF embedded file filter -> weak RC4-128.
        let v4_eff = parse_dict_bytes(
            b"<< /Filter /Standard /V 4 /R 4 /StmF /AesCF /StrF /AesCF /EFF /Rc4CF /CF << /AesCF << /CFM /AESV2 >> /Rc4CF << /CFM /V2 >> >> >>",
        );
        let info_eff = parse_encrypt_dict(&v4_eff);
        assert!(info_eff.weak_cipher);
        assert_eq!(info_eff.cipher.as_deref(), Some("RC4-128"));

        // V5/R5 with AESV3 -> AES-256 + weak (legacy R5 flaw); V5/R6 -> strong; V5 unknown -> weak Unknown.
        let v5_r5 = parse_dict_bytes(
            b"<< /Filter /Standard /V 5 /R 5 /StmF /StdCF /StrF /StdCF /CF << /StdCF << /CFM /AESV3 >> >> >>",
        );
        let i55 = parse_encrypt_dict(&v5_r5);
        assert_eq!(i55.cipher.as_deref(), Some("AES-256"));
        assert!(i55.weak_cipher);

        let v5_r6 = parse_dict_bytes(
            b"<< /Filter /Standard /V 5 /R 6 /StmF /StdCF /StrF /StdCF /CF << /StdCF << /CFM /AESV3 >> >> >>",
        );
        let i56 = parse_encrypt_dict(&v5_r6);
        assert_eq!(i56.cipher.as_deref(), Some("AES-256"));
        assert!(!i56.weak_cipher);

        let v5_unknown = parse_dict_bytes(
            b"<< /Filter /Standard /V 5 /R 6 /StmF /Bogus /StrF /Bogus >>",
        );
        let i5u = parse_encrypt_dict(&v5_unknown);
        assert_eq!(i5u.cipher.as_deref(), Some("Unknown"));
        assert!(i5u.weak_cipher);
    }

    #[test]
    fn utf8_truncation_handles_2_3_and_4_byte_scalars_and_bom_interior_invalid() {
        // 2-byte scalar 'é' (C3 A9) cut after 1 byte:
        let s2 = "abé";
        assert_eq!(decode_pdf_string_bounded(s2.as_bytes(), 3), "ab");

        // 3-byte scalar '€' (E2 82 AC) cut after 1 and 2 bytes:
        let s3 = "ab€";
        assert_eq!(decode_pdf_string_bounded(s3.as_bytes(), 3), "ab");
        assert_eq!(decode_pdf_string_bounded(s3.as_bytes(), 4), "ab");

        // 4-byte scalar '😀' (F0 9F 98 80) cut after 1, 2, AND 3 bytes:
        let s4 = "ab😀";
        assert_eq!(decode_pdf_string_bounded(s4.as_bytes(), 3), "ab");
        assert_eq!(decode_pdf_string_bounded(s4.as_bytes(), 4), "ab");
        assert_eq!(decode_pdf_string_bounded(s4.as_bytes(), 5), "ab");
        assert_eq!(decode_pdf_string_bounded(s4.as_bytes(), 6), "ab😀");

        // UTF-8 BOM with an interior invalid byte preserves subsequent valid text (lossy decode)
        // AND trims an incomplete trailing 4-byte scalar at the cap boundary.
        let mut bom_interior = vec![0xEF, 0xBB, 0xBF, b'H', b'i', 0xFF, b'O', b'K'];
        assert_eq!(decode_pdf_string_bounded(&bom_interior, 64), "Hi\u{FFFD}OK");

        bom_interior = vec![0xEF, 0xBB, 0xBF, b'A', 0xF0, 0x9F, 0x98, 0x80];
        assert_eq!(decode_pdf_string_bounded(&bom_interior, 7), "A");
    }

    #[test]
    fn sanitize_external_url_normalizes_and_blocks_injection_chars() {
        assert_eq!(
            sanitize_external_url("  https://EXAMPLE.COM/path with space  ").as_deref(),
            Some("https://example.com/path%20with%20space")
        );
        assert_eq!(
            sanitize_external_url("mailto:user@example.com").as_deref(),
            Some("mailto:user@example.com")
        );
        // Reject unescaped quotes, spaces, backslashes in mailto, and blocked schemes.
        assert!(sanitize_external_url("mailto:a@b.com \" --flag").is_none());
        assert!(sanitize_external_url("mailto:a@b.com\\evil").is_none());
        assert!(sanitize_external_url("javascript:alert(1)").is_none());
        assert!(sanitize_external_url("file:///C:/Windows/win.ini").is_none());
    }

    #[test]
    fn structured_trailer_reader_handles_literal_string_with_double_angle_brackets() {
        let mut pdf = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_vec();
        let xref_off = pdf.len();
        pdf.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \r\n0000000009 00000 n \r\n\
                 trailer\n<< /Size 2 /Root 1 0 R /Info << /Title (a >> b) >> >>\n\
                 startxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        // Append > 4 KiB trailing junk to prove there is no 2048-byte blind tail cutoff.
        pdf.extend_from_slice(&vec![b' '; 4096]);

        assert_eq!(find_last_startxref_offset(&pdf), Some(xref_off));
        let ctx = ReaderContext::dummy();
        let tr = read_trailer_dict_at(&pdf, xref_off, &ctx).expect("must parse trailer cleanly");
        assert!(tr.contains_key(b"Root"));
        assert!(tr.contains_key(b"Info"));
        assert_eq!(
            verify_xref_prev_chain(&pdf, Limits::attachment()).unwrap(),
            XrefChainOutcome::Complete(0)
        );
    }

    #[test]
    fn round5_xref_stream_and_objstm_bombs_unreadable_selectors_and_bom_dual_defect() {
        // 1. Pre-open /Type /XRef Flate bomb rejected with BudgetExceeded BEFORE Pdf::new_with_password.
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![0u8; 200 * 1024], 6);
        let mut xref_bomb = b"%PDF-1.7\n".to_vec();
        let xref_off = xref_bomb.len();
        xref_bomb.extend_from_slice(
            format!(
                "1 0 obj\n<< /Type /XRef /Size 2 /W [1 2 1] /Filter /FlateDecode /Length {} >>\nstream\n",
                bomb.len()
            )
            .as_bytes(),
        );
        xref_bomb.extend_from_slice(&bomb);
        xref_bomb.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
        );
        let err = verify_xref_prev_chain(&xref_bomb, Limits::attachment()).unwrap_err();
        assert!(matches!(err, Error::BudgetExceeded(_)));

        // 2. Pre-open /Type /ObjStm Flate bomb rejected with BudgetExceeded BEFORE Pdf::new_with_password.
        let mut objstm_bomb = b"%PDF-1.7\n".to_vec();
        let o1 = objstm_bomb.len();
        objstm_bomb.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let o2 = objstm_bomb.len();
        objstm_bomb.extend_from_slice(
            format!(
                "2 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Filter /FlateDecode /Length {} >>\nstream\n",
                bomb.len()
            )
            .as_bytes(),
        );
        objstm_bomb.extend_from_slice(&bomb);
        objstm_bomb.extend_from_slice(b"\nendstream\nendobj\n");
        let xoff = objstm_bomb.len();
        objstm_bomb.extend_from_slice(
            format!(
                "xref\n0 3\n0000000000 65535 f \n{o1:010} 00000 n \n{o2:010} 00000 n \n\
                 trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xoff}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let err_os = verify_xref_prev_chain(&objstm_bomb, Limits::attachment()).unwrap_err();
        assert!(matches!(err_os, Error::BudgetExceeded(_)));

        // 3. Non-XRef indirect dict at startxref must NOT be accepted as a valid XRef stream.
        let non_xref = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\nstartxref\n9\n%%EOF\n";
        assert_eq!(
            verify_xref_prev_chain(non_xref, Limits::attachment()).unwrap(),
            XrefChainOutcome::Incomplete
        );

        // 4. Present but unreadable /Prev (bogus) must mark Incomplete, never Complete(0).
        let mut bad_prev = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        let bp_off = bad_prev.len();
        bad_prev.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n0000000009 00000 n \n\
                 trailer\n<< /Size 2 /Root 1 0 R /Prev (bogus) >>\nstartxref\n{bp_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert_eq!(
            verify_xref_prev_chain(&bad_prev, Limits::attachment()).unwrap(),
            XrefChainOutcome::Incomplete
        );

        // 5. Present but unreadable /StmF or /EFF selectors must classify as Unknown + weak_cipher.
        let bad_stmf = parse_dict_bytes(b"<< /Filter /Standard /V 4 /R 4 /StmF 123 /StrF /Identity >>");
        let info_s = parse_encrypt_dict(&bad_stmf);
        assert_eq!(info_s.cipher.as_deref(), Some("Unknown"));
        assert!(info_s.weak_cipher);

        let bad_eff = parse_dict_bytes(
            b"<< /Filter /Standard /V 4 /R 4 /StmF /Aes /StrF /Aes /EFF (bad) /CF << /Aes << /CFM /AESV2 >> >> >>",
        );
        let info_e = parse_encrypt_dict(&bad_eff);
        assert_eq!(info_e.cipher.as_deref(), Some("Unknown"));
        assert!(info_e.weak_cipher);

        // 6. UTF-8 BOM with BOTH an interior invalid byte (0xFF) AND a truncated 4-byte trailing
        //    scalar preserves post-invalid text and omits a trailing replacement char for the cut tail.
        let dual = [0xEF, 0xBB, 0xBF, b'H', 0xFF, b'i', 0xF0, 0x9F, 0x98, 0x80];
        assert_eq!(decode_pdf_string_bounded(&dual, 9), "H\u{FFFD}i");
    }

    #[test]
    fn round6_preopen_xref_and_objstm_hardening() {
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![0u8; 200 * 1024], 6);

        // 1. Stream at startxref WITHOUT `/Type /XRef` + spaces before EOL + wrong `/Length 2`
        //    must still be sliced via `parse_fallback` and rejected pre-open with BudgetExceeded.
        let mut tricky_xref = b"%PDF-1.7\n".to_vec();
        let xoff = tricky_xref.len();
        tricky_xref.extend_from_slice(
            b"1 0 obj\n<< /Size 2 /W [1 2 1] /Filter /FlateDecode /Length 2 >>\nstream  \t \n",
        );
        tricky_xref.extend_from_slice(&bomb);
        tricky_xref.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{xoff}\n%%EOF\n").as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&tricky_xref, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // 2. Hex-escaped `/Type /Obj#53tm` with >5 KiB dict padding and wrong `/Length 2`
        //    hidden after a decoy stream without `endstream` must still be caught pre-open.
        let mut hex_os = b"%PDF-1.7\n".to_vec();
        hex_os.extend_from_slice(b"1 0 obj\n<< /Decoy 1 >>\nstream\nno-endstream-here\n");
        hex_os.extend_from_slice(b"2 0 obj\n<< /Pad (");
        hex_os.extend_from_slice(&vec![b'x'; 5000]);
        hex_os.extend_from_slice(
            b") /Type /Obj#53tm /Filter /FlateDecode /Length 2 >>\nstream \t\n",
        );
        hex_os.extend_from_slice(&bomb);
        hex_os.extend_from_slice(b"\nendstream\nendobj\n");
        assert!(matches!(
            verify_xref_prev_chain(&hex_os, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // 3. Type-2 XRef entry pointing to a stream with NO `/Type`, `/N`, or `/First` is caught!
        let mut t2_pdf = b"%PDF-1.7\n".to_vec();
        let target_off = t2_pdf.len();
        t2_pdf.extend_from_slice(
            format!(
                "5 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n",
                bomb.len()
            )
            .as_bytes(),
        );
        t2_pdf.extend_from_slice(&bomb);
        t2_pdf.extend_from_slice(b"\nendstream\nendobj\n");
        // Build XRef stream declaring: obj 5 = type 1 at `target_off`, obj 6 = type 2 in objstm 5.
        let mut xref_rows = Vec::new();
        xref_rows.extend_from_slice(&[1, (target_off >> 8) as u8, target_off as u8, 0]);
        xref_rows.extend_from_slice(&[2, 0, 5, 0]);
        let xref_off2 = t2_pdf.len();
        t2_pdf.extend_from_slice(
            format!(
                "10 0 obj\n<< /Type /XRef /Size 7 /Index [5 2] /W [1 2 1] /Length {} >>\nstream\n",
                xref_rows.len()
            )
            .as_bytes(),
        );
        t2_pdf.extend_from_slice(&xref_rows);
        t2_pdf.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{xref_off2}\n%%EOF\n").as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&t2_pdf, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // 4. Encrypted PDF with a compressed `/ObjStm` fails closed pre-open with EncryptionUnsupported.
        let mut enc_os = b"%PDF-1.7\n".to_vec();
        let o1 = enc_os.len();
        enc_os.extend_from_slice(
            b"1 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Filter /FlateDecode /Length 4 >>\nstream\nabcd\nendstream\nendobj\n",
        );
        let xoff3 = enc_os.len();
        enc_os.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n{o1:010} 00000 n \n\
                 trailer\n<< /Size 2 /Root 1 0 R /Encrypt << /Filter /Standard /V 4 /R 4 >> >>\n\
                 startxref\n{xoff3}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&enc_os, Limits::attachment()),
            Err(Error::EncryptionUnsupported(_))
        ));
    }
}
