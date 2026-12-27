// SPDX-License-Identifier: MPL-2.0
//! Security inspection, active-content neutralization reporting, and untrusted link classification.

mod sanitize;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use sanitize::prepare_archive;
pub use sanitize::HiddenInformation;

use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::preflight::{
    decode_raw_bytes_bounded, has_non_crypt_or_unresolved_filter, StreamDecodeErr,
};
use hayro_syntax::object::{
    Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, String as PdfString,
};
use hayro_syntax::reader::{Reader, ReaderContext, ReaderExt};
use hayro_syntax::xref::XRef;
use hayro_syntax::Pdf;
use std::collections::{HashMap, HashSet, VecDeque};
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
    /// The document was opened with the password of its owner, whom the permissions do not bind.
    /// Only known for revision 5 and 6: `false` for the others says nothing.
    pub opened_by_owner: bool,
}

impl EncryptionInfo {
    /// The permissions that bind whoever opened the document, or `None` if everything is allowed.
    pub fn binding(&self) -> Option<i32> {
        self.permissions
            .filter(|_| self.encrypted && !self.opened_by_owner)
    }
}

/// Summary of a cryptographic signature field found in the document.
///
/// Structural metadata only. Use [crate::verify_signatures] for trust decisions.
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
    /// Always false on open. File coverage alone cannot establish trust.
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
    /// Count of files listed in the name tree and page comments.
    pub embedded_files: usize,
    /// Count of image streams whose declared dimensions exceed `Limits::max_image_pixels`.
    pub oversized_images: usize,
    /// Encryption metadata from the active trailer `/Encrypt` entry.
    pub encryption: EncryptionInfo,
    /// Signature fields discovered during inspection.
    pub signatures: Vec<SignatureSummary>,
    /// Whether the document hit a safety budget and was truncated.
    pub truncated: bool,
    /// Whether any parsed object exceeded `Limits::max_depth` during inspection.
    pub(crate) depth_exceeded: bool,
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
                inspect_dict_security(&dict, raw_bytes, &mut report, &mut seen_sig_ids, 0, limits);
            }
            Object::Array(arr) => {
                inspect_array_security(&arr, raw_bytes, &mut report, &mut seen_sig_ids, 0, limits);
            }
            Object::Stream(stream) => {
                let dict = stream.dict();
                // Check declared raw stream `/Length` against raw input/stream ceilings
                // (actual decoded-stream budgets are enforced during streaming preflight).
                if let Some(len) = dict
                    .get::<i64>(b"Length")
                    .and_then(|n| usize::try_from(n).ok())
                {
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
                inspect_dict_security(dict, raw_bytes, &mut report, &mut seen_sig_ids, 0, limits);
            }
            _ => {}
        }
    }

    tracing::info!(
        name: "wathaeq.security_scan",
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

/// Strictly validate the final `startxref <offset> %%EOF` trailer structure at the end of
/// `raw_bytes` for incremental saving (ensuring `startxref` is on a token boundary and followed
/// only by the offset, PDF whitespace/comments, `%%EOF`, and optional trailing whitespace).
pub(crate) fn find_strict_startxref_offset(raw_bytes: &[u8]) -> Option<usize> {
    let mut end = raw_bytes.len();
    while end > 0 && is_pdf_whitespace(raw_bytes[end - 1]) {
        end -= 1;
    }
    let eof_tag = b"%%EOF";
    if end < eof_tag.len() || &raw_bytes[end - eof_tag.len()..end] != eof_tag {
        return None;
    }
    let eof_pos = end - eof_tag.len();
    // Require `%%EOF` to start at BOF or after a line break.
    if eof_pos > 0 && !matches!(raw_bytes[eof_pos - 1], b'\n' | b'\r') {
        return None;
    }
    let search_window = &raw_bytes[..eof_pos];
    let needle = b"startxref";
    let pos = search_window
        .windows(needle.len())
        .rposition(|w| w == needle)?;
    // `startxref` must start on a whitespace/delimiter boundary (or BOF).
    if pos > 0 && !is_pdf_whitespace(raw_bytes[pos - 1]) {
        return None;
    }
    let mut r = Reader::new(&raw_bytes[..end]);
    r.jump(pos + needle.len());
    // Must be followed by PDF whitespace before the offset integer.
    if !r.peek_byte().is_some_and(is_pdf_whitespace) {
        return None;
    }
    r.skip_white_spaces_and_comments();
    let off = r.read_without_context::<i64>()?;
    let off_usize = usize::try_from(off).ok()?;
    if off_usize >= pos {
        return None;
    }
    // Only PDF whitespace/comments may appear between the offset and the final `%%EOF`.
    r.skip_white_spaces_and_comments();
    if r.offset() != end {
        return None;
    }
    Some(off_usize)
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
    let mut endstreams = EndstreamIndex::new(usize::MAX);
    let mut xref_map = HashMap::new();
    let empty_scanned = HashMap::new();
    let mut total_xref_entries = 0usize;
    let mut parse_budget = raw_bytes.len().saturating_mul(8).max(1024 * 1024);
    read_trailer_section_at(
        raw_bytes,
        offset,
        ctx,
        &mut endstreams,
        &mut xref_map,
        &empty_scanned,
        &mut total_xref_entries,
        usize::MAX,
        Limits::standalone().max_depth,
        &mut parse_budget,
        None,
    )
    .ok()
    .flatten()
    .map(|(dict, _)| dict)
}

/// Lazy O(N) memory-bounded index of every `endstream` offset in `raw_bytes` with O(log K) lookup
/// in any order (supports forward scans, backward `/Prev` jumps, and random type-2 offset probes
/// without rescanning `raw_bytes`).
struct EndstreamIndex {
    positions: Option<Vec<usize>>,
    max_markers: usize,
}

impl EndstreamIndex {
    fn new(max_markers: usize) -> Self {
        Self {
            positions: None,
            max_markers,
        }
    }

    fn find_from(&mut self, raw_bytes: &[u8], start: usize) -> Result<Option<usize>> {
        if self.positions.is_none() {
            let needle = b"endstream";
            let mut out = Vec::new();
            let mut pos = 0usize;
            while let Some(rel) = raw_bytes
                .get(pos..)
                .and_then(|s| s.windows(needle.len()).position(|w| w == needle))
            {
                if out.len() >= self.max_markers {
                    return Err(Error::BudgetExceeded(
                        "PDF contains excessive endstream markers".to_string(),
                    ));
                }
                let abs = pos + rel;
                out.push(abs);
                pos = abs + 1;
            }
            self.positions = Some(out);
        }
        let positions = self.positions.as_deref().unwrap_or(&[]);
        let idx = positions.partition_point(|&p| p < start);
        Ok(positions.get(idx).copied())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreopenXrefEntry {
    Normal(usize),
    ObjStream(u32),
}

/// All raw byte slices that Hayro could select for a stream (multiple when an indirect `/Length`
/// has multiple revisions/scanned definitions for the same `(obj_num, gen_num)`).
enum StreamSlices<'a> {
    Slices(Vec<(&'a [u8], usize)>),
    /// Stream declared an indirect `/Length N G R` that could not be verified via `parse_proper`
    /// against an unambiguous top-level integer object; callers must fail closed.
    UnresolvedIndirectLength,
}

struct TrailerStreamBody<'a> {
    body: &'a [u8],
    body_offset: usize,
    is_genuine_xref: bool,
    stream_obj_num: u32,
}

/// Structured cross-reference & trailer metadata extracted by walking the real `startxref` ->
/// `/XRefStm` / `/Prev` chain without raw substring heuristics.
#[derive(Debug, Clone)]
pub(crate) struct BaseXrefInfo {
    pub decoded_xref_bytes: usize,
    /// Byte offset of the newest xref table or XRef stream (`startxref`).
    pub startxref_offset: usize,
    /// True if the newest xref section is an XRef stream (`/Type /XRef`) rather than classic `xref`.
    pub uses_xref_stream: bool,
    /// Highest object number declared by any trailer `/Size`, xref subsection (used or free),
    /// XRef stream object itself, or live xref entry across the entire chain.
    pub max_obj_id: u32,
    /// Active `/Root` indirect reference (including generation number) from the newest trailer.
    pub root_ref: Option<ObjectIdentifier>,
    /// Active `/Info` indirect reference (including generation number) from the newest trailer.
    pub info_ref: Option<ObjectIdentifier>,
    /// Active generation number for each live object number (newest revision wins).
    pub obj_gens: HashMap<u32, u16>,
    /// True if the entire xref chain parsed cleanly without malformed sections.
    pub complete: bool,
    pub ids: Option<TrailerIds>,
    pub encrypted: bool,
    pub ambiguous: bool,
    /// Newest first, including each section's own changed object numbers.
    pub revisions: Vec<XrefRevision>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct XrefRevision {
    pub offset: usize,
    pub size: u32,
    pub root: Option<ObjectIdentifier>,
    pub info: Option<ObjectIdentifier>,
    pub ids: Option<TrailerIds>,
    pub trailer: std::ops::Range<usize>,
    pub changes: Vec<(u32, XrefRow)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum XrefRow {
    Free(u16),
    InUse { offset: usize, generation: u16 },
    Compressed { stream: u32, index: u32 },
}

impl XrefRow {
    pub fn offset(self) -> Option<usize> {
        match self {
            Self::InUse { offset, .. } => Some(offset),
            _ => None,
        }
    }

    pub fn generation(self) -> u16 {
        match self {
            Self::Free(g) | Self::InUse { generation: g, .. } => g,
            Self::Compressed { .. } => 0,
        }
    }
}

/// Exact PDF string tokens, including delimiters, escape sequences and hex case.
/// Keep construction private so only the two validated strings can be emitted.
#[derive(Clone, Debug)]
pub(crate) struct TrailerIds([Vec<u8>; 2]);

impl TrailerIds {
    pub(crate) fn tokens(&self) -> &[Vec<u8>; 2] {
        &self.0
    }
}

pub(crate) fn trailer_ids(dict: &Dict<'_>) -> Option<TrailerIds> {
    let array = dict.get::<Array<'_>>(b"ID")?;
    let mut reader = Reader::new(array.data());
    let ctx = ReaderContext::dummy();
    let mut token = || {
        reader.skip_white_spaces_and_comments();
        let start = reader.offset();
        reader.read_with_context::<PdfString<'_>>(&ctx)?;
        Some(array.data()[start..reader.offset()].to_vec())
    };
    let pair = TrailerIds([token()?, token()?]);
    reader.skip_white_spaces_and_comments();
    reader.at_end().then_some(pair)
}

/// Visit the original tokens in source order. Dict::keys can coalesce duplicate
/// keys, and a parsed Number can lose malformed suffixes such as a trailing minus.
pub(crate) fn visit_dict_tokens(
    data: &[u8],
    mut visit: impl FnMut(&[u8], std::ops::Range<usize>) -> Option<()>,
) -> Option<()> {
    let mut r = Reader::new(data);
    r.forward_tag(b"<<")?;
    loop {
        r.skip_white_spaces_and_comments();
        if r.forward_tag(b">>").is_some() {
            return r.at_end().then_some(());
        }
        let key = r.read_without_context::<Name<'_>>()?;
        r.skip_white_spaces_and_comments();
        let start = r.offset();
        r.skip::<MaybeRef<Object<'_>>>(false)?;
        visit(key.as_ref(), start..r.offset())?;
    }
}

pub(crate) fn strict_dictionary_numbers(dict: &Dict<'_>, keys: &[&[u8]]) -> bool {
    let mut seen = HashSet::new();
    visit_dict_tokens(dict.data(), |key, span| {
        if !seen.insert(key.to_vec()) {
            return None;
        }
        if keys.contains(&key) {
            let raw = &dict.data()[span];
            if raw.is_empty() || !raw.iter().all(u8::is_ascii_digit) {
                return None;
            }
        }
        Some(())
    })
    .is_some()
}

#[derive(Default)]
struct BaseXrefAccum {
    ids: Option<TrailerIds>,
    ambiguous: bool,
    revisions: Vec<XrefRevision>,
    section_ids: HashSet<u32>,
    uses_xref_stream: bool,
    max_obj_id: u32,
    root_ref: Option<ObjectIdentifier>,
    info_ref: Option<ObjectIdentifier>,
    obj_gens: HashMap<u32, u16>,
    /// Tracks every object number already decided by a newer revision (live OR free),
    /// so an older revision cannot resurrect an object freed in a newer revision.
    seen_objs: HashSet<u32>,
    /// Set to `true` if any xref row, generation, or subsection arithmetic is malformed.
    malformed: bool,
}

impl BaseXrefAccum {
    fn note_row(&mut self, number: u32, row: XrefRow) {
        if !self.section_ids.insert(number) {
            self.ambiguous = true;
        }
        if let Some(section) = self.revisions.last_mut() {
            section.changes.push((number, row));
        }
    }

    fn note_obj_id(&mut self, obj_num: u32) {
        if obj_num > self.max_obj_id {
            self.max_obj_id = obj_num;
        }
    }

    fn note_live_obj(&mut self, obj_num: u32, gen_num: i32) {
        self.note_obj_id(obj_num);
        self.ambiguous |= obj_num == 0 || gen_num == 65535;
        match u16::try_from(gen_num) {
            Ok(gen_u16) => {
                if self.seen_objs.insert(obj_num) {
                    self.obj_gens.insert(obj_num, gen_u16);
                }
            }
            Err(_) => {
                self.malformed = true;
            }
        }
    }

    fn note_free_obj(&mut self, obj_num: u32, gen_num: i32) {
        self.note_obj_id(obj_num);
        if u16::try_from(gen_num).is_err() {
            self.malformed = true;
            return;
        }
        self.note_row(obj_num, XrefRow::Free(gen_num as u16));
        // Mark decided by this newer revision so older revisions' live entries are ignored.
        self.seen_objs.insert(obj_num);
    }
}

fn charge_preopen_budget(parse_budget: &mut usize, bytes: usize) -> Result<()> {
    if bytes == 0 {
        return Ok(());
    }
    *parse_budget = parse_budget.saturating_sub(bytes);
    if *parse_budget == 0 {
        Err(Error::BudgetExceeded(
            "PDF pre-open scan budget exceeded".to_string(),
        ))
    } else {
        Ok(())
    }
}

/// Charge EVERY byte of a leading numeric token (`+`, `-`, `.`, `0..=9`) up front before
/// invoking `hayro-syntax`'s `Number::read` (which resets its reader offset on failure).
fn charge_number_token(reader: &Reader<'_>, parse_budget: &mut usize) -> Result<()> {
    let mut probe = reader.clone();
    let mut n = 0usize;
    while let Some(b) = probe.peek_byte() {
        if b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.') {
            charge_preopen_budget(parse_budget, 1)?;
            probe.forward();
            n += 1;
        } else {
            break;
        }
    }
    if n == 0 {
        charge_preopen_budget(parse_budget, 1)?;
    }
    Ok(())
}

fn read_u32_budgeted(reader: &mut Reader<'_>, parse_budget: &mut usize) -> Result<Option<u32>> {
    charge_number_token(reader, parse_budget)?;
    Ok(reader.read_without_context::<u32>())
}

fn read_i32_budgeted(reader: &mut Reader<'_>, parse_budget: &mut usize) -> Result<Option<i32>> {
    charge_number_token(reader, parse_budget)?;
    Ok(reader.read_without_context::<i32>())
}

/// Byte-by-byte budgeted mirror of `hayro-syntax`'s `Reader::skip_white_spaces_and_comments`,
/// deducting EVERY traversed byte immediately so overlapping comment/whitespace scans cannot go
/// quadratic.
fn skip_ws_and_comments_budgeted(reader: &mut Reader<'_>, parse_budget: &mut usize) -> Result<()> {
    while let Some(b) = reader.peek_byte() {
        if is_pdf_whitespace(b) {
            charge_preopen_budget(parse_budget, 1)?;
            reader.forward();
        } else if b == b'%' {
            while let Some(cb) = reader.peek_byte() {
                charge_preopen_budget(parse_budget, 1)?;
                reader.forward();
                if cb == b'\n' || cb == b'\r' {
                    break;
                }
            }
        } else {
            break;
        }
    }
    Ok(())
}

/// Like [`read_trailer_dict_at`], also returning [`TrailerStreamBody`] whenever `offset` holds an
/// indirect stream object (matching `hayro-syntax/src/xref.rs:719-728`, which decodes any stream
/// at `startxref`/`/Prev`/`/XRefStm` without requiring `/Type /XRef`, using dummy-context fallback
/// slicing just like Hayro). Returns `Err(Error::BudgetExceeded)` if cumulative xref entries or
/// `xref_map` exceed `max_entries`, or if `parse_budget` / `max_depth` is exhausted.
#[allow(clippy::too_many_arguments)]
fn read_trailer_section_at<'a>(
    raw_bytes: &'a [u8],
    offset: usize,
    ctx: &ReaderContext<'a>,
    endstreams: &mut EndstreamIndex,
    xref_map: &mut HashMap<ObjectIdentifier, PreopenXrefEntry>,
    scanned_obj_offsets: &HashMap<ObjectIdentifier, Vec<usize>>,
    total_xref_entries: &mut usize,
    max_entries: usize,
    max_depth: usize,
    parse_budget: &mut usize,
    mut accum: Option<&mut BaseXrefAccum>,
) -> Result<Option<(Dict<'a>, Option<TrailerStreamBody<'a>>)>> {
    if offset >= raw_bytes.len() {
        return Ok(None);
    }
    let mut r = Reader::new(raw_bytes);
    r.jump(offset);
    skip_ws_and_comments_budgeted(&mut r, parse_budget)?;

    // Case 1: Indirect stream object (`N G obj << ... >> stream ... endstream`).
    // Always extract the stream body even if `/Type /XRef` is omitted so our bounded decoder
    // runs BEFORE Hayro's `populate_from_xref_stream` can inflate it; mark `!is_genuine_xref`
    // so callers still flag `XrefChainOutcome::Incomplete` when `/Type /XRef` is absent.
    let mut probe = r.clone();
    if let Some(stream_obj_num) = read_u32_budgeted(&mut probe, parse_budget)? {
        skip_ws_and_comments_budgeted(&mut probe, parse_budget)?;
        if let Some(stream_gen_num) = read_i32_budgeted(&mut probe, parse_budget)? {
            skip_ws_and_comments_budgeted(&mut probe, parse_budget)?;
            if probe.forward_tag(b"obj").is_some() {
                skip_ws_and_comments_budgeted(&mut probe, parse_budget)?;
                let dict_pos = probe.offset();
                let Some((dict, after_dict)) =
                    read_dict_budgeted(raw_bytes, dict_pos, ctx, max_depth, parse_budget)?
                else {
                    return Ok(None);
                };
                probe.jump(after_dict);
                // Hayro parses XRef streams in dummy context (`xref.rs:805`), so an indirect
                // `/Length` on an XRef stream uses `parse_fallback`.
                let Some(slices) = slice_raw_stream_after_dict(
                    &mut probe,
                    &dict,
                    endstreams,
                    xref_map,
                    scanned_obj_offsets,
                    true,
                    parse_budget,
                )?
                else {
                    return Ok(None);
                };
                let is_genuine_xref = dict
                    .get::<Name<'_>>(b"Type")
                    .is_some_and(|n| n.as_str() == "XRef");
                if let StreamSlices::Slices(mut list) = slices {
                    if let Some((body, body_offset)) = list.pop() {
                        if let Some(acc) = accum.as_deref_mut() {
                            acc.note_live_obj(stream_obj_num, stream_gen_num);
                            if let Some(section) = acc.revisions.last_mut() {
                                section.trailer = dict_pos..after_dict;
                            }
                        }
                        return Ok(Some((
                            dict,
                            Some(TrailerStreamBody {
                                body,
                                body_offset,
                                is_genuine_xref,
                                stream_obj_num,
                            }),
                        )));
                    }
                }
                return Ok(None);
            }
        }
    }

    // Case 2: Traditional cross-reference table (`xref` subsections followed by `trailer <<...>>`).
    if r.forward_tag(b"xref").is_none() {
        return Ok(None);
    }
    // Signing must agree with Hayro's fixed 20-byte stride. Keep the
    // viewer's tolerant line parser, but flag any noncanonical separators.
    let after_xref = r.offset();
    skip_ws_and_comments_budgeted(&mut r, parse_budget)?;
    if let Some(acc) = accum.as_deref_mut() {
        acc.ambiguous |= !matches!(&raw_bytes[after_xref..r.offset()], b"\r" | b"\n" | b"\r\n");
    }
    loop {
        let separator = r.offset();
        skip_ws_and_comments_budgeted(&mut r, parse_budget)?;
        if let Some(acc) = accum.as_deref_mut() {
            acc.ambiguous |= separator != r.offset();
        }
        if r.forward_tag(b"trailer").is_some() {
            let after_trailer = r.offset();
            skip_ws_and_comments_budgeted(&mut r, parse_budget)?;
            let dict_pos = r.offset();
            if let Some(acc) = accum.as_deref_mut() {
                acc.ambiguous |= raw_bytes[after_trailer..dict_pos].contains(&b'%')
                    || acc.section_ids.is_empty();
            }
            let Some((dict, after_dict)) =
                read_dict_budgeted(raw_bytes, dict_pos, ctx, max_depth, parse_budget)?
            else {
                return Ok(None);
            };
            if let Some(section) = accum
                .as_deref_mut()
                .and_then(|acc| acc.revisions.last_mut())
            {
                section.trailer = dict_pos..after_dict;
            }
            return Ok(Some((dict, None)));
        }
        let start = r.offset();
        let Some(start_obj) = read_u32_budgeted(&mut r, parse_budget)? else {
            return Ok(None);
        };
        let end = r.offset();
        skip_ws_and_comments_budgeted(&mut r, parse_budget)?;
        let count_start = r.offset();
        let Some(num_entries_u32) = read_u32_budgeted(&mut r, parse_budget)? else {
            return Ok(None);
        };
        let count_end = r.offset();
        let num_entries = num_entries_u32 as usize;
        skip_ws_and_comments_budgeted(&mut r, parse_budget)?;
        if let Some(acc) = accum.as_deref_mut() {
            acc.ambiguous |= num_entries == 0
                || !raw_bytes[start..end].iter().all(u8::is_ascii_digit)
                || &raw_bytes[end..count_start] != b" "
                || !raw_bytes[count_start..count_end]
                    .iter()
                    .all(u8::is_ascii_digit)
                || !matches!(&raw_bytes[count_end..r.offset()], b"\r" | b"\n" | b"\r\n");
        }

        // Advance past `num_entries` xref rows line-by-line (handles standard 20-byte
        // ` \n` / `\r\n` / ` \r` rows as well as 19-byte LF and 21-byte ` \r\n` rows).
        if start_obj.checked_add(num_entries_u32).is_none() {
            if let Some(acc) = accum.as_deref_mut() {
                acc.malformed = true;
            }
        }
        for idx in 0..num_entries {
            if *total_xref_entries >= max_entries {
                return Err(Error::BudgetExceeded(
                    "PDF xref tables exceed document object count budget".to_string(),
                ));
            }
            if r.at_end() {
                return Ok(None);
            }
            let row_start = r.offset();
            r.forward_while(|b| b != b'\n' && b != b'\r');
            let row = &raw_bytes[row_start..r.offset()];
            charge_preopen_budget(parse_budget, row.len().saturating_add(1))?;
            let valid_classic_row = row.len() >= 18
                && row[0..10].iter().all(|b| b.is_ascii_digit())
                && row[10] == b' '
                && row[11..16].iter().all(|b| b.is_ascii_digit())
                && row[16] == b' '
                && matches!(row[17], b'n' | b'f')
                && row[18..].iter().all(|b| matches!(b, b' ' | b'\t'));
            if let Some(obj_num) = start_obj.checked_add(idx as u32) {
                if let Some(acc) = accum.as_deref_mut() {
                    acc.note_obj_id(obj_num);
                    if !valid_classic_row {
                        acc.malformed = true;
                    }
                }
                if valid_classic_row {
                    let obj_off = std::str::from_utf8(&row[0..10])
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok());
                    if let Some(acc) = accum.as_deref_mut() {
                        // Hayro decodes even a free-list offset as a u32.
                        acc.ambiguous |= obj_off.is_none_or(|off| u32::try_from(off).is_err());
                    }
                    let gen_u16 = std::str::from_utf8(&row[11..16])
                        .ok()
                        .and_then(|s| s.parse::<u16>().ok());
                    match (obj_off, gen_u16, row[17]) {
                        (Some(obj_off), Some(gen_u16), b'n') => {
                            let gen_num = i32::from(gen_u16);
                            if let Some(acc) = accum.as_deref_mut() {
                                acc.note_row(
                                    obj_num,
                                    XrefRow::InUse {
                                        offset: obj_off,
                                        generation: gen_u16,
                                    },
                                );
                                acc.note_live_obj(obj_num, gen_num);
                            }
                            let id = ObjectIdentifier::new(obj_num, gen_num);
                            if !xref_map.contains_key(&id) {
                                if xref_map.len() >= max_entries {
                                    return Err(Error::BudgetExceeded(
                                        "PDF xref map exceeds document object count budget"
                                            .to_string(),
                                    ));
                                }
                                xref_map.insert(id, PreopenXrefEntry::Normal(obj_off));
                            }
                        }
                        (Some(_), Some(gen_u16), b'f') => {
                            if let Some(acc) = accum.as_deref_mut() {
                                acc.note_free_obj(obj_num, i32::from(gen_u16));
                            }
                        }
                        _ => {
                            if let Some(acc) = accum.as_deref_mut() {
                                acc.malformed = true;
                            }
                        }
                    }
                }
            } else if let Some(acc) = accum.as_deref_mut() {
                acc.malformed = true;
            }
            *total_xref_entries = total_xref_entries.saturating_add(1);
            if r.peek_byte() == Some(b'\r') {
                r.forward();
                if r.peek_byte() == Some(b'\n') || (row.len() == 18 && r.peek_byte() == Some(b' '))
                {
                    r.forward();
                }
            } else if r.peek_byte() == Some(b'\n') {
                r.forward();
            } else {
                return Ok(None);
            }
            if let Some(acc) = accum.as_deref_mut() {
                acc.ambiguous |= r.offset() - row_start != 20
                    || !matches!(
                        &raw_bytes[row_start + 18..r.offset()],
                        b"\r\n" | b" \n" | b"\r " | b" \r"
                    );
            }
        }
    }
}

/// Read an indirect integer object `<obj_num> <gen_num> obj <u32>` at `off`, requiring an EXACT
/// match on both object number AND generation number, budgeted against `parse_budget`.
fn read_indirect_u32_exact(
    raw_bytes: &[u8],
    off: usize,
    expected_id: ObjectIdentifier,
    parse_budget: &mut usize,
) -> Result<Option<usize>> {
    if off >= raw_bytes.len() {
        return Ok(None);
    }
    let mut r = Reader::new(raw_bytes);
    r.jump(off);
    skip_ws_and_comments_budgeted(&mut r, parse_budget)?;
    let Some(parsed_num) = read_u32_budgeted(&mut r, parse_budget)? else {
        return Ok(None);
    };
    if parsed_num != expected_id.obj_number {
        return Ok(None);
    }
    skip_ws_and_comments_budgeted(&mut r, parse_budget)?;
    let Some(parsed_gen) = read_i32_budgeted(&mut r, parse_budget)? else {
        return Ok(None);
    };
    if parsed_gen != expected_id.gen_number {
        return Ok(None);
    }
    skip_ws_and_comments_budgeted(&mut r, parse_budget)?;
    if r.forward_tag(b"obj").is_none() {
        return Ok(None);
    }
    skip_ws_and_comments_budgeted(&mut r, parse_budget)?;
    let Some(len) = read_u32_budgeted(&mut r, parse_budget)? else {
        return Ok(None);
    };
    Ok(Some(len as usize))
}

/// Extract the raw byte slice(s) of a PDF `stream ... endstream` immediately following a parsed
/// stream dictionary in `reader`, matching `hayro-syntax/src/object/stream.rs:321-360`.
///
/// When `allow_indirect_fallback == false` (post-xref ObjStm verification), an indirect
/// `/Length N G R` is resolved by exact `(N, G)` across BOTH `xref_map` and ALL `scanned_obj_offsets`
/// occurrences (verifying every `parse_proper` candidate so neither a generation-mismatched XRef
/// entry nor a multi-revision object can truncate preflight; failing closed if `(N, G)` is inside
/// an ObjStm, unresolvable, or has > 8 conflicting occurrences), AND ALSO includes the `parse_fallback`
/// slice (up to the next `endstream`) in case Hayro's repair scanner evaluates the stream in dummy
/// context where indirect `/Length` cannot resolve.
fn slice_raw_stream_after_dict<'a>(
    reader: &mut Reader<'a>,
    dict: &Dict<'a>,
    endstreams: &mut EndstreamIndex,
    xref_map: &HashMap<ObjectIdentifier, PreopenXrefEntry>,
    scanned_obj_offsets: &HashMap<ObjectIdentifier, Vec<usize>>,
    allow_indirect_fallback: bool,
    parse_budget: &mut usize,
) -> Result<Option<StreamSlices<'a>>> {
    skip_ws_and_comments_budgeted(reader, parse_budget)?;
    if reader.forward_tag(b"stream").is_none() {
        return Ok(None);
    }
    // Match `hayro-syntax`'s `skip_blanks_before_eol`.
    while matches!(reader.peek_byte(), Some(b' ' | b'\t')) {
        charge_preopen_budget(parse_budget, 1)?;
        reader.forward();
    }
    if reader.forward_tag(b"\n").is_none()
        && reader.forward_tag(b"\r\n").is_none()
        && reader.forward_tag(b"\r").is_none()
    {
        return Ok(None);
    }
    let start = reader.offset();

    let try_proper = |len: usize, budget: &mut usize| -> Result<Option<(&'a [u8], usize)>> {
        let Some(end) = start.checked_add(len) else {
            return Ok(None);
        };
        let Some(slice) = reader.data.get(start..end) else {
            return Ok(None);
        };
        let mut check = reader.clone();
        check.jump(end);
        let ws_start = check.offset();
        check.skip_white_spaces();
        charge_preopen_budget(budget, check.offset().saturating_sub(ws_start))?;
        if check.forward_tag(b"endstream").is_some() {
            Ok(Some((slice, start)))
        } else {
            Ok(None)
        }
    };

    let compute_fallback = |endstreams: &mut EndstreamIndex,
                            budget: &mut usize|
     -> Result<Option<(&'a [u8], usize)>> {
        let Some(end_abs) = endstreams.find_from(reader.data, start)? else {
            return Ok(None);
        };
        let Some(tail) = reader.data.get(start..end_abs) else {
            return Ok(None);
        };
        let mut data_end = tail.len();
        while data_end > 0 && is_pdf_whitespace(tail[data_end - 1]) {
            charge_preopen_budget(budget, 1)?;
            data_end -= 1;
        }
        Ok(Some((&tail[..data_end], start)))
    };

    // Case 1: Indirect `/Length N G R`.
    if let Some(len_ref) = dict.get_ref(b"Length") {
        if !allow_indirect_fallback {
            let target_id: ObjectIdentifier = len_ref.into();
            let mut candidate_slices: Vec<(&'a [u8], usize)> = Vec::new();
            let mut seen_lens: HashSet<usize> = HashSet::new();

            if let Some(entry) = xref_map.get(&target_id) {
                match *entry {
                    PreopenXrefEntry::ObjStream(_) => {
                        // Length lives inside an ObjStm -> fail closed.
                        return Ok(Some(StreamSlices::UnresolvedIndirectLength));
                    }
                    PreopenXrefEntry::Normal(off) => {
                        if let Some(len) =
                            read_indirect_u32_exact(reader.data, off, target_id, parse_budget)?
                        {
                            if seen_lens.insert(len) {
                                if let Some(s) = try_proper(len, parse_budget)? {
                                    candidate_slices.push(s);
                                }
                            }
                        }
                    }
                }
            }

            if let Some(offsets) = scanned_obj_offsets.get(&target_id) {
                if offsets.len() > 8 {
                    // Too many ambiguous definitions of the same `(N, G)` -> fail closed.
                    return Ok(Some(StreamSlices::UnresolvedIndirectLength));
                }
                for &off in offsets {
                    if let Some(len) =
                        read_indirect_u32_exact(reader.data, off, target_id, parse_budget)?
                    {
                        if seen_lens.insert(len) {
                            if let Some(s) = try_proper(len, parse_budget)? {
                                candidate_slices.push(s);
                            }
                        }
                    }
                }
            }

            if candidate_slices.is_empty() {
                return Ok(Some(StreamSlices::UnresolvedIndirectLength));
            }
            // Also verify Hayro's `parse_fallback` slice in case repair mode evaluates this
            // stream in dummy context (where indirect `/Length` cannot resolve).
            if let Some(fb) = compute_fallback(endstreams, parse_budget)? {
                if seen_lens.insert(fb.0.len()) {
                    candidate_slices.push(fb);
                }
            }
            return Ok(Some(StreamSlices::Slices(candidate_slices)));
        }
    }

    // Case 2: Direct `/Length <u32>` via `parse_proper`.
    if let Some(len) = dict.get::<u32>(b"Length").map(|n| n as usize) {
        if let Some(ok) = try_proper(len, parse_budget)? {
            return Ok(Some(StreamSlices::Slices(vec![ok])));
        }
    }

    // Case 3: `parse_fallback` — scan to the next `endstream` and trim trailing PDF whitespace.
    let Some(fb) = compute_fallback(endstreams, parse_budget)? else {
        return Ok(None);
    };
    Ok(Some(StreamSlices::Slices(vec![fb])))
}

/// Parse an XRef stream numeric field matching pinned `hayro-syntax 0.10.0` `xref.rs:852-870`
/// (supports lengths 1, 2, 3, 4, and 8 fitting in `u32`; rejects 0, 5, 6, 7, and > u32::MAX).
fn xref_stream_num_hayro(data: &[u8]) -> Option<u32> {
    Some(match data.len() {
        1 => u32::from(data[0]),
        2 => u32::from(u16::from_be_bytes(data[0..2].try_into().ok()?)),
        3 => u32::from_be_bytes([0, data[0], data[1], data[2]]),
        4 => u32::from_be_bytes(data[0..4].try_into().ok()?),
        8 => u32::try_from(u64::from_be_bytes(data[0..8].try_into().ok()?)).ok()?,
        _ => return None,
    })
}

/// Extract type-1 normal offsets and type-2 compressed object-stream target numbers from a
/// bounded-decoded XRef stream, matching pinned `hayro-syntax 0.10.0` `xref.rs:812-940`.
///
/// Returns `Err(Error::BudgetExceeded)` if the XRef stream declares more entries than `max_entries`
/// (blocking before Hayro opens an unbounded object table). Returns `Ok(true)` only if the entire
/// XRef stream parsed cleanly with Hayro-supported widths, valid `f2`/`f3` values, and no unknown
/// entry types; otherwise returns `Ok(false)` to mark `XrefChainOutcome::Incomplete`.
#[allow(clippy::too_many_arguments)]
fn parse_xref_stream_entries(
    dict: &Dict<'_>,
    decoded: &[u8],
    total_xref_entries: &mut usize,
    max_entries: usize,
    xref_map: &mut HashMap<ObjectIdentifier, PreopenXrefEntry>,
    type2_targets: &mut HashSet<u32>,
    mut accum: Option<&mut BaseXrefAccum>,
) -> Result<bool> {
    let Some(size) = dict.get::<u32>(b"Size") else {
        return Ok(false);
    };
    if size > 0 {
        if let Some(acc) = accum.as_deref_mut() {
            acc.note_obj_id(size - 1);
        }
    }
    let Some([f1_len, f2_len, f3_len]) = dict.get::<[u8; 3]>(b"W") else {
        return Ok(false);
    };
    // Hayro's `xref_stream_num` only accepts widths 1, 2, 3, 4, 8 for numeric fields (0 allowed for f3).
    if !matches!(f2_len, 1 | 2 | 3 | 4 | 8) || !matches!(f3_len, 0 | 1 | 2 | 3 | 4 | 8) {
        return Ok(false);
    }
    // Pinned `hayro-syntax 0.10.0` `xref.rs:881-887` consumes 1 byte for any nonzero `f1_len`.
    let actual_f1_len = usize::from(f1_len != 0);
    let mut complete = f1_len <= 1;
    let entry_len = actual_f1_len + (f2_len as usize) + (f3_len as usize);
    if entry_len == 0 {
        return Ok(false);
    }

    let mut pos = 0usize;
    let mut process_subsection = |start: u32, count: u32| -> Result<Option<()>> {
        for i in 0..count {
            if *total_xref_entries >= max_entries {
                return Err(Error::BudgetExceeded(
                    "PDF XRef streams exceed document object count budget".to_string(),
                ));
            }
            *total_xref_entries = total_xref_entries.saturating_add(1);
            let Some(end) = pos.checked_add(entry_len) else {
                return Ok(None);
            };
            if end > decoded.len() {
                return Ok(None);
            }
            let row = &decoded[pos..end];
            pos = end;

            let f_type = if actual_f1_len == 0 { 1u8 } else { row[0] };
            let f2_end = actual_f1_len + f2_len as usize;
            let f2_slice = &row[actual_f1_len..f2_end];
            let f3_slice = &row[f2_end..];
            let Some(obj_num) = start.checked_add(i) else {
                return Ok(None);
            };
            if let Some(acc) = accum.as_deref_mut() {
                acc.note_obj_id(obj_num);
            }
            match f_type {
                0 => {
                    let f3_val = if f3_len > 0 {
                        xref_stream_num_hayro(f3_slice)
                    } else {
                        Some(0)
                    };
                    if let Some(gen_u32) = f3_val {
                        if let Ok(gen_u16) = u16::try_from(gen_u32) {
                            if let Some(acc) = accum.as_deref_mut() {
                                acc.note_free_obj(obj_num, i32::from(gen_u16));
                            }
                        } else {
                            complete = false;
                            if let Some(acc) = accum.as_deref_mut() {
                                acc.malformed = true;
                            }
                        }
                    } else {
                        complete = false;
                        if let Some(acc) = accum.as_deref_mut() {
                            acc.malformed = true;
                        }
                    }
                }
                1 => {
                    let f2_val = xref_stream_num_hayro(f2_slice);
                    let f3_val = if f3_len > 0 {
                        xref_stream_num_hayro(f3_slice)
                    } else {
                        Some(0)
                    };
                    if let (Some(off), Some(gen_u32)) = (f2_val, f3_val) {
                        if let Ok(gen_u16) = u16::try_from(gen_u32) {
                            let gen_num = i32::from(gen_u16);
                            if let Some(acc) = accum.as_deref_mut() {
                                acc.note_row(
                                    obj_num,
                                    XrefRow::InUse {
                                        offset: off as usize,
                                        generation: gen_u16,
                                    },
                                );
                                acc.note_live_obj(obj_num, gen_num);
                            }
                            let id = ObjectIdentifier::new(obj_num, gen_num);
                            if !xref_map.contains_key(&id) {
                                if xref_map.len() >= max_entries {
                                    return Err(Error::BudgetExceeded(
                                        "PDF xref map exceeds document object count budget"
                                            .to_string(),
                                    ));
                                }
                                xref_map.insert(id, PreopenXrefEntry::Normal(off as usize));
                            }
                        } else {
                            complete = false;
                            if let Some(acc) = accum.as_deref_mut() {
                                acc.malformed = true;
                            }
                        }
                    } else {
                        complete = false;
                        if let Some(acc) = accum.as_deref_mut() {
                            acc.malformed = true;
                        }
                    }
                }
                2 => {
                    if let Some(acc) = accum.as_deref_mut() {
                        acc.note_live_obj(obj_num, 0);
                    }
                    let f2_val = xref_stream_num_hayro(f2_slice);
                    let member = if f3_len > 0 {
                        xref_stream_num_hayro(f3_slice)
                    } else {
                        Some(0)
                    };
                    if let Some(stm_num) = f2_val {
                        if let Some(acc) = accum.as_deref_mut() {
                            if let Some(index) = member {
                                acc.note_row(
                                    obj_num,
                                    XrefRow::Compressed {
                                        stream: stm_num,
                                        index,
                                    },
                                );
                            }
                            acc.note_obj_id(stm_num);
                        }
                        let id = ObjectIdentifier::new(obj_num, 0);
                        if !xref_map.contains_key(&id) {
                            if xref_map.len() >= max_entries {
                                return Err(Error::BudgetExceeded(
                                    "PDF xref map exceeds document object count budget".to_string(),
                                ));
                            }
                            xref_map.insert(id, PreopenXrefEntry::ObjStream(stm_num));
                        }
                        type2_targets.insert(stm_num);
                        if member.is_none() {
                            complete = false;
                        }
                    } else {
                        complete = false;
                    }
                }
                // Unknown entry type: per ISO 32000-1 §7.5.8.3 keep scanning remaining rows so
                // subsequent type-1/type-2 targets are never dropped, while marking incomplete.
                _ => {
                    complete = false;
                }
            }
        }
        Ok(Some(()))
    };

    if let Some(arr) = dict.get::<Array<'_>>(b"Index") {
        let mut subsections_seen = 0usize;
        for (start, count) in arr.iter::<(u32, u32)>() {
            if subsections_seen >= max_entries {
                return Err(Error::BudgetExceeded(
                    "PDF XRef /Index exceeds subsection count budget".to_string(),
                ));
            }
            subsections_seen = subsections_seen.saturating_add(1);
            if process_subsection(start, count)?.is_none() {
                return Ok(false);
            }
        }
    } else if process_subsection(0, size)?.is_none() {
        return Ok(false);
    }
    Ok(complete)
}

fn dict_indicates_encryption(dict: &Dict<'_>) -> bool {
    if dict.contains_key(b"Encrypt")
        && (dict.contains_key(b"Root")
            || dict.contains_key(b"Size")
            || dict.contains_key(b"Prev")
            || dict.contains_key(b"ID"))
    {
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
    let mut total_xref_entries = 0usize;
    let mut parse_budget = raw_bytes.len().saturating_mul(8).max(1024 * 1024);
    let mut has_encrypt = false;
    let mut xref_map: HashMap<ObjectIdentifier, PreopenXrefEntry> = HashMap::new();
    let mut type2_targets: HashSet<u32> = HashSet::new();
    let mut checked_bodies: HashSet<(usize, usize)> = HashSet::new();
    let max_endstreams = limits.max_objects.saturating_mul(2).max(65_536);
    let mut endstreams = EndstreamIndex::new(max_endstreams);
    let empty_scanned = HashMap::new();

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
                &mut total_xref_entries,
                &mut parse_budget,
                &mut has_encrypt,
                &mut endstreams,
                &mut xref_map,
                &empty_scanned,
                &mut type2_targets,
                &mut checked_bodies,
                None,
            )?
        }
        _ => (0, true),
    };

    // Identify a protected file before rejecting any encrypted object streams. The
    // full preflight still runs before the reader can open the unlocked revision.
    #[cfg(not(target_arch = "wasm32"))]
    if has_encrypt {
        if let Some(recipients) = crate::recipients::recipient_count(raw_bytes, limits) {
            return Err(Error::CertificateRequired { recipients });
        }
    }

    // Pre-open strictly O(N)-budgeted scan verifying every candidate Object Stream and XRef stream
    // without string/comment/dict skipping, with exact `(obj_num, gen_num)` indirect `/Length`
    // verification and fail-closed rejection of compressed encrypted Object Streams.
    preflight_raw_object_streams(
        raw_bytes,
        limits,
        has_encrypt,
        &mut endstreams,
        &xref_map,
        &type2_targets,
        &mut checked_bodies,
        &mut total_decoded,
        &mut parse_budget,
    )?;

    if incomplete {
        Ok(XrefChainOutcome::Incomplete)
    } else {
        Ok(XrefChainOutcome::Complete(root_height))
    }
}

/// Structurally inspect the base PDF's `startxref` -> `/XRefStm` / `/Prev` chain to determine
/// exact trailer `/Root` and `/Info` references, XRef format, active object generations, and the
/// highest allocated/declared object number across all revisions (for safe incremental saving).
pub(crate) fn inspect_base_xref(raw_bytes: &[u8], limits: Limits) -> Result<BaseXrefInfo> {
    let mut base = inspect_security_xref(raw_bytes, limits)?;
    // Incremental writing and signature checks cannot interpret encrypted revisions.
    base.ambiguous |= base.encrypted;
    Ok(base)
}

/// The same structural checks when resolving the encryption dictionary itself.
pub(crate) fn inspect_security_xref(raw_bytes: &[u8], limits: Limits) -> Result<BaseXrefInfo> {
    let limits = limits.clamped();
    let startxref_offset = find_strict_startxref_offset(raw_bytes)
        .filter(|&off| off < raw_bytes.len())
        .ok_or_else(|| {
            Error::InvalidPdf(
                "base PDF missing valid startxref/%%EOF for incremental save".to_string(),
            )
        })?;

    let max_depth = limits.max_xref_prev_depth;
    let mut total_decoded = 0usize;
    let mut total_xref_entries = 0usize;
    let mut parse_budget = raw_bytes.len().saturating_mul(8).max(1024 * 1024);
    let mut has_encrypt = false;
    let mut xref_map: HashMap<ObjectIdentifier, PreopenXrefEntry> = HashMap::new();
    let mut type2_targets: HashSet<u32> = HashSet::new();
    let mut checked_bodies: HashSet<(usize, usize)> = HashSet::new();
    let max_endstreams = limits.max_objects.saturating_mul(2).max(65_536);
    let mut endstreams = EndstreamIndex::new(max_endstreams);
    let empty_scanned = HashMap::new();
    let ctx = ReaderContext::dummy();
    let mut active = HashSet::new();
    let mut memo: HashMap<usize, (usize, bool)> = HashMap::new();
    let mut accum = BaseXrefAccum::default();

    let (_root_height, incomplete) = walk_xref_chain(
        raw_bytes,
        startxref_offset,
        0,
        max_depth,
        limits,
        &ctx,
        &mut active,
        &mut memo,
        &mut total_decoded,
        &mut total_xref_entries,
        &mut parse_budget,
        &mut has_encrypt,
        &mut endstreams,
        &mut xref_map,
        &empty_scanned,
        &mut type2_targets,
        &mut checked_bodies,
        Some(&mut accum),
    )?;

    Ok(BaseXrefInfo {
        decoded_xref_bytes: total_decoded,
        startxref_offset,
        uses_xref_stream: accum.uses_xref_stream,
        max_obj_id: accum.max_obj_id,
        root_ref: accum.root_ref,
        info_ref: accum.info_ref,
        obj_gens: accum.obj_gens,
        complete: !incomplete && !accum.malformed,
        ambiguous: accum.ambiguous,
        ids: accum.ids,
        encrypted: has_encrypt,
        revisions: accum.revisions,
    })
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
    total_xref_entries: &mut usize,
    parse_budget: &mut usize,
    has_encrypt: &mut bool,
    endstreams: &mut EndstreamIndex,
    xref_map: &mut HashMap<ObjectIdentifier, PreopenXrefEntry>,
    scanned_obj_offsets: &HashMap<ObjectIdentifier, Vec<usize>>,
    type2_targets: &mut HashSet<u32>,
    checked_bodies: &mut HashSet<(usize, usize)>,
    mut accum: Option<&mut BaseXrefAccum>,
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

    let max_entries = limits.max_objects.saturating_add(4096);
    if let Some(acc) = accum.as_deref_mut() {
        acc.section_ids.clear();
        acc.revisions.push(XrefRevision {
            offset,
            ..Default::default()
        });
    }
    let Some((trailer, xref_stream_info)) = read_trailer_section_at(
        raw_bytes,
        offset,
        ctx,
        endstreams,
        xref_map,
        scanned_obj_offsets,
        total_xref_entries,
        max_entries,
        limits.max_depth,
        parse_budget,
        accum.as_deref_mut(),
    )?
    else {
        active.remove(&offset);
        memo.insert(offset, (0, true));
        return Ok((0, true));
    };

    if let Some(acc) = accum.as_deref_mut() {
        let section = acc.revisions.last_mut().expect("section initialized above");
        section.size = trailer.get::<u32>(b"Size").unwrap_or(0);
        section.root = trailer.get_ref(b"Root").map(ObjectIdentifier::from);
        section.info = trailer.get_ref(b"Info").map(ObjectIdentifier::from);
        acc.ambiguous |= trailer.contains_key(b"XRefStm")
            || section.size == 0
            || section.root.is_none()
            || (trailer.contains_key(b"Info") && section.info.is_none())
            || !strict_dictionary_numbers(&trailer, &[b"Prev", b"Size"]);
        let ids = trailer_ids(&trailer);
        section.ids = ids.clone();
        acc.ambiguous |= trailer.contains_key(b"ID") && ids.is_none();
        if depth == 0 {
            acc.ids = ids;
        }
        if let Some(sz) = trailer.get::<u32>(b"Size") {
            if sz > 0 {
                acc.note_obj_id(sz - 1);
            }
        }
        if depth == 0 {
            acc.uses_xref_stream = xref_stream_info.is_some();
            acc.root_ref = trailer.get_ref(b"Root").map(ObjectIdentifier::from);
            acc.info_ref = trailer.get_ref(b"Info").map(ObjectIdentifier::from);
            if let Some(r) = acc.root_ref {
                acc.note_obj_id(r.obj_number);
            }
            if let Some(i) = acc.info_ref {
                acc.note_obj_id(i.obj_number);
            }
        }
    }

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
        stream_obj_num,
    }) = xref_stream_info
    {
        if let Some(acc) = accum.as_deref_mut() {
            acc.note_obj_id(stream_obj_num);
        }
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
                        if !parse_xref_stream_entries(
                            &trailer,
                            &decoded,
                            total_xref_entries,
                            max_entries,
                            xref_map,
                            type2_targets,
                            accum.as_deref_mut(),
                        )? {
                            incomplete = true;
                        }
                    } else {
                        incomplete = true;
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

    // In hybrid files (`hayro-syntax/src/xref.rs:765-772`), `/XRefStm` overrides `/Prev`;
    // since `xref_map` uses newest-wins `.or_insert`, visit `/XRefStm` before `/Prev`.
    for key in [b"XRefStm".as_slice(), b"Prev".as_slice()] {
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
        if next_off >= offset {
            if let Some(acc) = accum.as_deref_mut() {
                acc.ambiguous = true;
            }
        }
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
            total_xref_entries,
            parse_budget,
            has_encrypt,
            endstreams,
            xref_map,
            scanned_obj_offsets,
            type2_targets,
            checked_bodies,
            accum.as_deref_mut(),
        )?;
        max_child_height = max_child_height.max(child_h.saturating_add(1));
        incomplete |= child_inc;
    }

    active.remove(&offset);
    memo.insert(offset, (max_child_height, incomplete));
    Ok((max_child_height, incomplete))
}

/// Strictly budgeted pre-lexer for either a `<< ... >>` PDF dictionary or a `[ ... ]` PDF array
/// starting at `raw_bytes[start..]`.
///
/// Deducts EVERY scanned byte from `parse_budget` (including on malformed/unclosed literal strings,
/// comments, hex strings, or excessive nesting) and enforces `max_depth` on combined dictionary
/// (`<< >>`) and array (`[ ]`) nesting.
///
/// - When `strict_boundary == true` (established PDF object/trailer/XRef boundaries), exceeding
///   `max_depth` immediately returns `Err(Error::BudgetExceeded)`.
/// - When `strict_boundary == false` (Pass 3 raw repair scan across binary stream payloads),
///   scanning continues up to Hayro's own `MAX_OBJECT_NESTING_DEPTH` (512) without rejecting
///   non-name entries (matching `hayro-syntax/src/object/dict.rs:318-325`) and returns
///   `Ok(Some((end_pos, exceeded_max_depth)))` so Pass 3 only fails closed on actual PDF candidate
///   or stream dictionaries, never on binary raster payloads.
fn scan_container_span(
    raw_bytes: &[u8],
    start: usize,
    expect_array: bool,
    strict_boundary: bool,
    max_depth: usize,
    parse_budget: &mut usize,
) -> Result<Option<(usize, bool)>> {
    const HAYRO_MAX_NESTING: usize = 512;
    let valid_start = if expect_array {
        raw_bytes.get(start) == Some(&b'[')
    } else {
        raw_bytes.get(start..start + 2) == Some(b"<<")
    };
    if !valid_start {
        return Ok(None);
    }

    let mut pos = start;
    let len = raw_bytes.len();
    let mut dict_depth = 0usize;
    let mut array_depth = 0usize;
    let mut exceeded_max_depth = false;

    while pos < len {
        let b = raw_bytes[pos];
        if b == b'<' && raw_bytes.get(pos + 1) == Some(&b'<') {
            charge_preopen_budget(parse_budget, 2)?;
            pos += 2;
            dict_depth = dict_depth.saturating_add(1);
            let combined = dict_depth.saturating_add(array_depth);
            if combined > max_depth {
                if strict_boundary {
                    return Err(Error::BudgetExceeded(
                        "PDF pre-open dictionary/array nesting exceeds depth limit".to_string(),
                    ));
                }
                exceeded_max_depth = true;
                if combined > HAYRO_MAX_NESTING {
                    return Ok(None);
                }
            }
            continue;
        }
        if b == b'>' && raw_bytes.get(pos + 1) == Some(&b'>') {
            charge_preopen_budget(parse_budget, 2)?;
            pos += 2;
            dict_depth = dict_depth.saturating_sub(1);
            if !expect_array && dict_depth == 0 {
                return Ok(Some((pos, exceeded_max_depth)));
            }
            continue;
        }
        if b == b'[' {
            charge_preopen_budget(parse_budget, 1)?;
            pos += 1;
            array_depth = array_depth.saturating_add(1);
            let combined = dict_depth.saturating_add(array_depth);
            if combined > max_depth {
                if strict_boundary {
                    return Err(Error::BudgetExceeded(
                        "PDF pre-open dictionary/array nesting exceeds depth limit".to_string(),
                    ));
                }
                exceeded_max_depth = true;
                if combined > HAYRO_MAX_NESTING {
                    return Ok(None);
                }
            }
            continue;
        }
        if b == b']' {
            charge_preopen_budget(parse_budget, 1)?;
            pos += 1;
            array_depth = array_depth.saturating_sub(1);
            if expect_array && array_depth == 0 {
                return Ok(Some((pos, exceeded_max_depth)));
            }
            continue;
        }
        if b == b'<' {
            // Hex string `<...>`: consume until `>` so `<3E3E>>>` does not close a container early.
            charge_preopen_budget(parse_budget, 1)?;
            pos += 1;
            while pos < len {
                charge_preopen_budget(parse_budget, 1)?;
                let hb = raw_bytes[pos];
                pos += 1;
                if hb == b'>' {
                    break;
                }
            }
            continue;
        }
        if b == b'(' {
            // Literal string `(...)` honoring backslash escapes and balanced nested parens.
            let mut pdepth = 0usize;
            while pos < len {
                charge_preopen_budget(parse_budget, 1)?;
                match raw_bytes[pos] {
                    b'\\' => {
                        pos += 1;
                        if pos < len {
                            charge_preopen_budget(parse_budget, 1)?;
                            pos += 1;
                        }
                    }
                    b'(' => {
                        pdepth += 1;
                        pos += 1;
                    }
                    b')' => {
                        pdepth = pdepth.saturating_sub(1);
                        pos += 1;
                        if pdepth == 0 {
                            break;
                        }
                    }
                    _ => {
                        pos += 1;
                    }
                }
            }
            if pdepth > 0 {
                return Ok(None);
            }
            continue;
        }
        if b == b'%' {
            while pos < len {
                charge_preopen_budget(parse_budget, 1)?;
                let cb = raw_bytes[pos];
                pos += 1;
                if cb == b'\n' || cb == b'\r' {
                    break;
                }
            }
            continue;
        }
        charge_preopen_budget(parse_budget, 1)?;
        pos += 1;
    }

    Ok(None)
}

struct CachedOpenBlock {
    block: usize,
    d_after: [i32; 64],
    /// Precomputed O(1) first same-block close offset `j + 1` (`1..=64`, `0xFF` = none in block)
    /// for every byte `off` in `[0..blen)`.
    same_block_close: [u8; 64],
}

/// Lazy file-wide 4-ary block min-depth index over `raw_bytes` (`BLOCK = 64` bytes).
///
/// Allocated at most ONCE per file (zero bytes on normal PDFs; asymptotically ~14.8% of
/// `raw_bytes.len()` in array payloads — ~9.5 bytes per 64-byte block: 4B `block_start_d`,
/// ~5.33B 4-ary `levels`, 0.125B `escaped_entry` — plus ~400 bytes of fixed inline block caches
/// and small `Vec` headers when a literal string overflows `MAX_PASS3_TEMP_STACK` or an escaped
/// unclosed open reaches EOF).
/// Answers ANY literal-string close query `find_close(query_pos)` — balanced or unclosed, escaped
/// or unescaped, arbitrarily deeply nested across any number of nested spikes or intervening `()`
/// pairs, and in any query order — in O(log_4(N / 64)) time with O(1) same-block lookup and exact
/// Hayro 0.10.0 escape parity.
struct ParenMinTree {
    block_start_d: Vec<i32>,
    escaped_entry: Vec<u8>,
    /// 4-ary min-tree over per-block minimum unescaped-`)` balance (`levels[0]` = leaf blocks,
    /// `levels.last()` = 1-element root). Blocks with no unescaped `)` store `i32::MAX`.
    levels: Vec<Vec<i32>>,
    /// Cached per-byte `d_after` and O(1) `same_block_close` for the most-recent open block.
    cached_open: Option<CachedOpenBlock>,
    /// Cached `drop -> rel_after_close` (`1..=64`, `0xFF` = absent) for the most-recent hit block,
    /// where `drop = block_start_d[b] - target - 1` is always in `0..64`.
    cached_close: Option<(usize, [u8; 64])>,
    /// Memoized last tree search `(start_block, hit_block, min_skipped)` where `min_skipped` is
    /// the exact minimum `block_min_d` across `[start_block, hit_block.unwrap_or(M))`, giving an
    /// O(1) verified fast path for subsequent monotonic queries with `target < min_skipped`.
    last_tree_query: Option<(usize, Option<usize>, i32)>,
}

impl ParenMinTree {
    fn build(raw_bytes: &[u8], parse_budget: &mut usize) -> Result<Self> {
        let len = raw_bytes.len();
        let num_blocks = len.div_ceil(64);
        let mut block_start_d = Vec::with_capacity(num_blocks);
        let mut block_min_d = Vec::with_capacity(num_blocks);
        let mut escaped_entry = vec![0u8; num_blocks.div_ceil(8)];
        let mut d: i32 = 0;
        let mut escape_next = false;

        for b in 0..num_blocks {
            block_start_d.push(d);
            if escape_next {
                escaped_entry[b >> 3] |= 1u8 << (b & 7);
            }
            let base = b << 6;
            let end = (base + 64).min(len);
            let mut min_close = i32::MAX;
            let mut i = base;
            if escape_next && i < end {
                charge_preopen_budget(parse_budget, 1)?;
                escape_next = false;
                i += 1;
            }
            while i < end {
                charge_preopen_budget(parse_budget, 1)?;
                match raw_bytes[i] {
                    b'\\' => {
                        i += 1;
                        if i < end {
                            charge_preopen_budget(parse_budget, 1)?;
                            i += 1;
                        } else {
                            escape_next = true;
                        }
                    }
                    b'(' => {
                        d += 1;
                        i += 1;
                    }
                    b')' => {
                        d -= 1;
                        if d < min_close {
                            min_close = d;
                        }
                        i += 1;
                    }
                    _ => {
                        i += 1;
                    }
                }
            }
            block_min_d.push(min_close);
        }

        let mut levels = Vec::new();
        if !block_min_d.is_empty() {
            let mut cur_row = block_min_d;
            loop {
                let is_root = cur_row.len() <= 1;
                let next_row = if is_root {
                    Vec::new()
                } else {
                    let mut nr = Vec::with_capacity(cur_row.len().div_ceil(4));
                    for chunk in cur_row.chunks(4) {
                        charge_preopen_budget(parse_budget, 1)?;
                        nr.push(chunk.iter().copied().min().unwrap_or(i32::MAX));
                    }
                    nr
                };
                levels.push(cur_row);
                if is_root {
                    break;
                }
                cur_row = next_row;
            }
        }

        Ok(Self {
            block_start_d,
            escaped_entry,
            levels,
            cached_open: None,
            cached_close: None,
            last_tree_query: None,
        })
    }

    fn is_escaped_entry(&self, block: usize) -> bool {
        self.escaped_entry
            .get(block >> 3)
            .is_some_and(|&byte| (byte & (1u8 << (block & 7))) != 0)
    }

    fn ensure_open_block(
        &mut self,
        raw_bytes: &[u8],
        block: usize,
        parse_budget: &mut usize,
    ) -> Result<()> {
        if self.cached_open.as_ref().is_some_and(|c| c.block == block) {
            return Ok(());
        }
        let base = block << 6;
        let blen = raw_bytes.len().saturating_sub(base).min(64);
        let mut d_after = [0i32; 64];
        let mut is_close = [false; 64];
        let start_d = self.block_start_d[block];
        let mut d = start_d;
        let mut off = 0usize;
        if self.is_escaped_entry(block) && blen > 0 {
            charge_preopen_budget(parse_budget, 1)?;
            d_after[0] = d;
            off = 1;
        }
        while off < blen {
            charge_preopen_budget(parse_budget, 1)?;
            match raw_bytes[base + off] {
                b'\\' => {
                    d_after[off] = d;
                    off += 1;
                    if off < blen {
                        charge_preopen_budget(parse_budget, 1)?;
                        d_after[off] = d;
                        off += 1;
                    }
                }
                b'(' => {
                    d += 1;
                    d_after[off] = d;
                    off += 1;
                }
                b')' => {
                    d -= 1;
                    d_after[off] = d;
                    is_close[off] = true;
                    off += 1;
                }
                _ => {
                    d_after[off] = d;
                    off += 1;
                }
            }
        }
        let mut same_block_close = [0xFFu8; 64];
        let mut next_close_for_delta = [0xFFu8; 129];
        for j in (0..blen).rev() {
            let target = d_after[j] - 1;
            if let Ok(slot) = usize::try_from(target - start_d + 64) {
                if slot < 129 {
                    same_block_close[j] = next_close_for_delta[slot];
                }
            }
            if is_close[j] {
                if let Ok(slot) = usize::try_from(d_after[j] - start_d + 64) {
                    if slot < 129 {
                        next_close_for_delta[slot] = (j + 1) as u8;
                    }
                }
            }
        }
        self.cached_open = Some(CachedOpenBlock {
            block,
            d_after,
            same_block_close,
        });
        Ok(())
    }

    fn ensure_close_block(
        &mut self,
        raw_bytes: &[u8],
        block: usize,
        parse_budget: &mut usize,
    ) -> Result<()> {
        if self.cached_close.as_ref().is_some_and(|&(b, _)| b == block) {
            return Ok(());
        }
        let base = block << 6;
        let blen = raw_bytes.len().saturating_sub(base).min(64);
        let start_d = self.block_start_d[block];
        let mut table = [0xFFu8; 64];
        let mut d = start_d;
        let mut off = 0usize;
        if self.is_escaped_entry(block) && blen > 0 {
            charge_preopen_budget(parse_budget, 1)?;
            off = 1;
        }
        while off < blen {
            charge_preopen_budget(parse_budget, 1)?;
            match raw_bytes[base + off] {
                b'\\' => {
                    off += 1;
                    if off < blen {
                        charge_preopen_budget(parse_budget, 1)?;
                        off += 1;
                    }
                }
                b'(' => {
                    d += 1;
                    off += 1;
                }
                b')' => {
                    d -= 1;
                    if d < start_d {
                        if let Ok(drop_idx) = usize::try_from(start_d - d - 1) {
                            if drop_idx < 64 && table[drop_idx] == 0xFF {
                                table[drop_idx] = (off + 1) as u8;
                            }
                        }
                    }
                    off += 1;
                }
                _ => {
                    off += 1;
                }
            }
        }
        self.cached_close = Some((block, table));
        Ok(())
    }

    fn find_first_block_le(
        &mut self,
        start_block: usize,
        target: i32,
        parse_budget: &mut usize,
    ) -> Result<Option<usize>> {
        if let Some((prev_start, prev_hit, prev_min_skipped)) = self.last_tree_query {
            if start_block >= prev_start && target < prev_min_skipped {
                match prev_hit {
                    None => {
                        charge_preopen_budget(parse_budget, 1)?;
                        return Ok(None);
                    }
                    Some(hit) if start_block <= hit => {
                        charge_preopen_budget(parse_budget, 1)?;
                        if self
                            .levels
                            .first()
                            .and_then(|row| row.get(hit))
                            .is_some_and(|&m| m <= target)
                        {
                            return Ok(Some(hit));
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut lvl = 0usize;
        let mut idx = start_block;
        let mut found = false;
        let mut min_skipped = i32::MAX;
        while lvl < self.levels.len() {
            let row = &self.levels[lvl];
            if idx >= row.len() {
                self.last_tree_query = Some((start_block, None, min_skipped));
                return Ok(None);
            }
            if (idx & 3) == 0 && lvl + 1 < self.levels.len() {
                idx >>= 2;
                lvl += 1;
                continue;
            }
            let group_end = if lvl + 1 == self.levels.len() {
                row.len()
            } else {
                ((idx & !3) + 4).min(row.len())
            };
            while idx < group_end {
                charge_preopen_budget(parse_budget, 1)?;
                let val = row[idx];
                if val <= target {
                    found = true;
                    break;
                }
                min_skipped = min_skipped.min(val);
                idx += 1;
            }
            if found {
                break;
            }
            if idx >= row.len() {
                self.last_tree_query = Some((start_block, None, min_skipped));
                return Ok(None);
            }
            idx >>= 2;
            lvl += 1;
        }
        if !found {
            self.last_tree_query = Some((start_block, None, min_skipped));
            return Ok(None);
        }
        while lvl > 0 {
            lvl -= 1;
            idx <<= 2;
            let row = &self.levels[lvl];
            let group_end = (idx + 4).min(row.len());
            let mut child_found = false;
            while idx < group_end {
                charge_preopen_budget(parse_budget, 1)?;
                let val = row[idx];
                if val <= target {
                    child_found = true;
                    break;
                }
                min_skipped = min_skipped.min(val);
                idx += 1;
            }
            if !child_found {
                return Ok(None);
            }
        }
        self.last_tree_query = Some((start_block, Some(idx), min_skipped));
        Ok(Some(idx))
    }

    fn find_close(
        &mut self,
        raw_bytes: &[u8],
        query_pos: usize,
        parse_budget: &mut usize,
    ) -> Result<Option<usize>> {
        let b0 = query_pos >> 6;
        if b0 >= self.block_start_d.len() {
            return Ok(None);
        }
        self.ensure_open_block(raw_bytes, b0, parse_budget)?;
        let rel = query_pos & 63;
        let base = b0 << 6;
        let target = if let Some(ref open) = self.cached_open {
            let rel_close = open.same_block_close[rel];
            if rel_close != 0xFF {
                charge_preopen_budget(parse_budget, 1)?;
                return Ok(Some(base + rel_close as usize));
            }
            open.d_after[rel] - 1
        } else {
            return Ok(None);
        };

        let Some(b_hit) = self.find_first_block_le(b0 + 1, target, parse_budget)? else {
            return Ok(None);
        };
        self.ensure_close_block(raw_bytes, b_hit, parse_budget)?;
        let start_d = self.block_start_d[b_hit];
        let Ok(drop_idx) = usize::try_from(start_d - target - 1) else {
            return Ok(None);
        };
        if let Some((_, ref table)) = self.cached_close {
            if let Some(&rel_after) = table.get(drop_idx) {
                if rel_after != 0xFF {
                    return Ok(Some((b_hit << 6) + rel_after as usize));
                }
            }
        }
        Ok(None)
    }
}

struct Pass3DictCache {
    spans: HashMap<usize, Option<(usize, bool)>>,
    unclosed_parens: HashSet<usize>,
    /// Memoized balanced literal-string spans `open_paren_pos -> after_close_paren` for shallow
    /// literal strings (`depth <= MAX_PASS3_TEMP_STACK`).
    paren_spans: HashMap<usize, usize>,
    /// Lazy file-wide 4-ary block min-depth tree allocated at most ONCE per file when a literal
    /// string overflows `MAX_PASS3_TEMP_STACK` or an escaped unclosed open reaches EOF.
    paren_tree: Option<ParenMinTree>,
    /// Most-recent flat (depth-1, zero nested unescaped `(`) balanced literal string
    /// `(open_pos, after_close)` so escaped `\(` prefixes inside flat strings resolve in O(1).
    last_flat_paren_span: Option<(usize, usize)>,
    /// Memoized continuation results after jumping past a hex `<...>`, balanced `(...)`, or
    /// comment `%...\n` at `dict_depth == 1 && array_depth == 0`, eliminating overlapping re-scans
    /// across repeated incomplete `" << < "` / `" << % "` / `" << ( ... ) "` raster tokens.
    resume_after_skip: HashMap<usize, Option<(usize, bool)>>,
    /// Most-recent resume point `(pos, res)` so arbitrarily long trailing-`)` chains remain O(1)
    /// even if `resume_after_skip` reaches `max_entries`.
    last_resume_close: Option<(usize, Option<(usize, bool)>)>,
    /// Most-recent scanned hex `<...>` interval `(start, after_end)` for O(1) monotonic jumps.
    last_hex_span: Option<(usize, usize)>,
    /// Most-recent scanned `%...\n` comment interval `(start, after_end)` for O(1) monotonic jumps.
    last_comment_span: Option<(usize, usize)>,
    /// Offset of the last `>>` anywhere in `raw_bytes` (precomputed once in O(N)); any `<<`
    /// starting after `last_close_dict` cannot possibly close.
    last_close_dict: Option<usize>,
    /// Offset of the last `)` anywhere in `raw_bytes` (precomputed once in O(N)); any `(`
    /// starting at or after `last_close_paren` cannot possibly close.
    last_close_paren: Option<usize>,
    max_entries: usize,
}

impl Pass3DictCache {
    fn new(raw_bytes: &[u8], max_entries: usize) -> Self {
        let last_close_dict = raw_bytes.windows(2).rposition(|w| w == b">>");
        let last_close_paren = raw_bytes.iter().rposition(|&b| b == b')');
        Self {
            spans: HashMap::new(),
            unclosed_parens: HashSet::new(),
            paren_spans: HashMap::new(),
            paren_tree: None,
            last_flat_paren_span: None,
            resume_after_skip: HashMap::new(),
            last_resume_close: None,
            last_hex_span: None,
            last_comment_span: None,
            last_close_dict,
            last_close_paren,
            max_entries,
        }
    }

    fn insert_span(&mut self, open_pos: usize, val: Option<(usize, bool)>) {
        if self.spans.len() < self.max_entries {
            self.spans.insert(open_pos, val);
        }
    }

    fn insert_unclosed_paren(&mut self, pos: usize) {
        if self.unclosed_parens.len() < self.max_entries {
            self.unclosed_parens.insert(pos);
        }
    }

    fn ensure_paren_tree(
        &mut self,
        raw_bytes: &[u8],
        parse_budget: &mut usize,
    ) -> Result<&mut ParenMinTree> {
        if self.paren_tree.is_none() {
            self.paren_tree = Some(ParenMinTree::build(raw_bytes, parse_budget)?);
        }
        Ok(self.paren_tree.as_mut().expect("paren_tree initialized"))
    }

    fn insert_paren_span(&mut self, open_pos: usize, after_close: usize) {
        if self.paren_spans.len() < self.max_entries {
            self.paren_spans.insert(open_pos, after_close);
        }
    }

    fn insert_resume(&mut self, pos: usize, val: Option<(usize, bool)>) {
        self.last_resume_close = Some((pos, val));
        if self.resume_after_skip.len() < self.max_entries {
            self.resume_after_skip.insert(pos, val);
        }
    }

    fn get_resume(&self, pos: usize) -> Option<Option<(usize, bool)>> {
        if let Some((rp, val)) = self.last_resume_close {
            if rp == pos {
                return Some(val);
            }
        }
        self.resume_after_skip.get(&pos).copied()
    }
}

/// Strictly O(N) stack-cached Pass 3 dictionary pre-lexer with fixed-cap temporary stacks.
///
/// Mirrors Hayro's `dict.rs:318-325` (tolerates non-name entries and caps nesting at Hayro's 512)
/// while bounding temporary `stack` and `paren_stack` to `MAX_PASS3_TEMP_STACK` entries and
/// memoizing matched `<< ... >>`, unclosed `<<` / `(` tokens, and hex `<...>` / comment `%...\n`
/// skip continuations so repeated incomplete raster tokens never trigger quadratic scans or
/// unbounded temporary allocations.
fn scan_dict_span_pass3(
    raw_bytes: &[u8],
    start: usize,
    max_depth: usize,
    parse_budget: &mut usize,
    cache: &mut Pass3DictCache,
) -> Result<Option<(usize, bool)>> {
    const HAYRO_MAX_NESTING: usize = 512;
    const MAX_PASS3_TEMP_STACK: usize = 2048;

    if let Some(&cached) = cache.spans.get(&start) {
        return Ok(cached);
    }
    if raw_bytes.get(start..start + 2) != Some(b"<<") {
        return Ok(None);
    }
    if cache.last_close_dict.is_none_or(|last| start + 2 > last) {
        cache.insert_span(start, None);
        return Ok(None);
    }

    let mut pos = start;
    let len = raw_bytes.len();
    let mut dict_depth = 0usize;
    let mut array_depth = 0usize;
    // Bounded ring stack of `(open_pos, base_combined_depth, max_combined_depth)`.
    // When full (> 2048 >> HAYRO_MAX_NESTING = 512), the oldest front entry has guaranteed
    // standalone depth > 512 and is immediately evicted to `cache.spans` as `None`.
    let mut stack: VecDeque<(usize, usize, usize)> = VecDeque::new();
    let mut evicted_depth = 0usize;
    let mut first_resume: Option<usize> = None;

    let finish = |res: Option<(usize, bool)>,
                  first_resume: Option<usize>,
                  stack: VecDeque<(usize, usize, usize)>,
                  cache: &mut Pass3DictCache| {
        if let Some(rp) = first_resume {
            cache.insert_resume(rp, res);
        }
        if res.is_none() {
            for (open_pos, _, _) in stack {
                cache.insert_span(open_pos, None);
            }
        }
        Ok(res)
    };

    while pos < len {
        let b = raw_bytes[pos];
        if b == b'<' && raw_bytes.get(pos + 1) == Some(&b'<') {
            charge_preopen_budget(parse_budget, 2)?;
            let open_pos = pos;
            pos += 2;
            dict_depth = dict_depth.saturating_add(1);
            let combined = dict_depth.saturating_add(array_depth);
            if let Some(top) = stack.back_mut() {
                top.2 = top.2.max(combined);
            }
            if stack.len() >= MAX_PASS3_TEMP_STACK {
                if let Some((evicted_pos, _, _)) = stack.pop_front() {
                    cache.insert_span(evicted_pos, None);
                    evicted_depth = evicted_depth.saturating_add(1);
                }
            }
            stack.push_back((open_pos, combined, combined));
            continue;
        }
        if b == b'>' && raw_bytes.get(pos + 1) == Some(&b'>') {
            charge_preopen_budget(parse_budget, 2)?;
            pos += 2;
            dict_depth = dict_depth.saturating_sub(1);
            if let Some((open_pos, base_combined, max_combined)) = stack.pop_back() {
                let standalone_depth = max_combined.saturating_sub(base_combined).saturating_add(1);
                let res = if standalone_depth > HAYRO_MAX_NESTING {
                    None
                } else {
                    Some((pos, standalone_depth > max_depth))
                };
                cache.insert_span(open_pos, res);
                if let Some(parent) = stack.back_mut() {
                    parent.2 = parent.2.max(max_combined);
                }
                if stack.is_empty() && evicted_depth == 0 {
                    return finish(res, first_resume, stack, cache);
                }
            } else if evicted_depth > 0 {
                evicted_depth -= 1;
                if evicted_depth == 0 {
                    // The original `start` was evicted because its nesting exceeded 2048 > 512.
                    return finish(None, first_resume, stack, cache);
                }
            }
            continue;
        }
        if b == b'[' {
            charge_preopen_budget(parse_budget, 1)?;
            pos += 1;
            array_depth = array_depth.saturating_add(1);
            let combined = dict_depth.saturating_add(array_depth);
            if let Some(top) = stack.back_mut() {
                top.2 = top.2.max(combined);
            }
            continue;
        }
        if b == b']' {
            charge_preopen_budget(parse_budget, 1)?;
            pos += 1;
            array_depth = array_depth.saturating_sub(1);
            continue;
        }
        if b == b'<' {
            let hex_start = pos;
            if let Some((_, he)) = cache
                .last_hex_span
                .filter(|&(hs, he)| hex_start >= hs && hex_start < he)
            {
                charge_preopen_budget(parse_budget, 1)?;
                pos = he;
            } else {
                charge_preopen_budget(parse_budget, 1)?;
                pos += 1;
                while pos < len {
                    charge_preopen_budget(parse_budget, 1)?;
                    let hb = raw_bytes[pos];
                    pos += 1;
                    if hb == b'>' {
                        break;
                    }
                }
                cache.last_hex_span = Some((hex_start, pos));
            }
            if stack.len() == 1
                && evicted_depth == 0
                && array_depth == 0
                && stack.front().is_some_and(|&(_, base, max_c)| max_c == base)
            {
                if let Some(cached_res) = cache.get_resume(pos) {
                    if let Some((open_pos, _, _)) = stack.front() {
                        cache.insert_span(*open_pos, cached_res);
                    }
                    return finish(cached_res, first_resume, stack, cache);
                }
                if first_resume.is_none() {
                    first_resume = Some(pos);
                }
            }
            continue;
        }
        if b == b'(' {
            if cache.last_close_paren.is_none_or(|last| pos >= last)
                || cache.unclosed_parens.contains(&pos)
            {
                return finish(None, first_resume, stack, cache);
            }
            if let Some(ref mut tree) = cache.paren_tree {
                match tree.find_close(raw_bytes, pos, parse_budget)? {
                    Some(after_paren) => pos = after_paren,
                    None => return finish(None, first_resume, stack, cache),
                }
            } else if let Some(&after_paren) = cache.paren_spans.get(&pos) {
                charge_preopen_budget(parse_budget, 1)?;
                pos = after_paren;
            } else if let Some((_, fe)) = cache
                .last_flat_paren_span
                .filter(|&(fs, fe)| pos > fs && pos + 1 < fe)
            {
                charge_preopen_budget(parse_budget, 1)?;
                pos = fe;
            } else {
                let paren_start = pos;
                let mut paren_stack: Vec<usize> = Vec::new();
                let mut max_paren_depth = 0usize;
                let mut overflowed = false;
                while pos < len {
                    charge_preopen_budget(parse_budget, 1)?;
                    match raw_bytes[pos] {
                        b'\\' => {
                            pos += 1;
                            if pos < len {
                                charge_preopen_budget(parse_budget, 1)?;
                                pos += 1;
                            }
                        }
                        b'(' => {
                            if cache.unclosed_parens.contains(&pos) {
                                if cache
                                    .unclosed_parens
                                    .len()
                                    .saturating_add(paren_stack.len())
                                    > cache.max_entries
                                    || (paren_start > 0 && raw_bytes[paren_start - 1] == b'\\')
                                {
                                    let _ = cache.ensure_paren_tree(raw_bytes, parse_budget)?;
                                } else {
                                    for p in paren_stack {
                                        cache.insert_unclosed_paren(p);
                                    }
                                }
                                return finish(None, first_resume, stack, cache);
                            }
                            if let Some(&after_inner) = cache.paren_spans.get(&pos) {
                                max_paren_depth =
                                    max_paren_depth.max(paren_stack.len().saturating_add(1));
                                pos = after_inner;
                            } else {
                                if paren_stack.len() >= MAX_PASS3_TEMP_STACK {
                                    overflowed = true;
                                    break;
                                }
                                paren_stack.push(pos);
                                max_paren_depth = max_paren_depth.max(paren_stack.len());
                                pos += 1;
                            }
                        }
                        b')' => {
                            pos += 1;
                            if let Some(open_p) = paren_stack.pop() {
                                cache.insert_paren_span(open_p, pos);
                            }
                            if paren_stack.is_empty() {
                                break;
                            }
                        }
                        _ => {
                            pos += 1;
                        }
                    }
                }
                if overflowed {
                    // Exceeded shallow stack cap: build the file-wide O(log_4(N/64)) `ParenMinTree`
                    // ONCE and answer `paren_start` (and all future probes) without rescanning.
                    let tree = cache.ensure_paren_tree(raw_bytes, parse_budget)?;
                    match tree.find_close(raw_bytes, paren_start, parse_budget)? {
                        Some(after_paren) => pos = after_paren,
                        None => return finish(None, first_resume, stack, cache),
                    }
                } else if !paren_stack.is_empty() {
                    if cache
                        .unclosed_parens
                        .len()
                        .saturating_add(paren_stack.len())
                        > cache.max_entries
                        || (paren_start > 0 && raw_bytes[paren_start - 1] == b'\\')
                    {
                        let _ = cache.ensure_paren_tree(raw_bytes, parse_budget)?;
                    } else {
                        for p in paren_stack {
                            cache.insert_unclosed_paren(p);
                        }
                    }
                    return finish(None, first_resume, stack, cache);
                } else if max_paren_depth == 1 {
                    cache.last_flat_paren_span = Some((paren_start, pos));
                }
            }
            if stack.len() == 1
                && evicted_depth == 0
                && array_depth == 0
                && stack.front().is_some_and(|&(_, base, max_c)| max_c == base)
            {
                if let Some(cached_res) = cache.get_resume(pos) {
                    if let Some((open_pos, _, _)) = stack.front() {
                        cache.insert_span(*open_pos, cached_res);
                    }
                    return finish(cached_res, first_resume, stack, cache);
                }
                if first_resume.is_none() {
                    first_resume = Some(pos);
                }
            }
            continue;
        }
        if b == b'%' {
            let pct_start = pos;
            if let Some((_, ce)) = cache
                .last_comment_span
                .filter(|&(cs, ce)| pct_start >= cs && pct_start < ce)
            {
                charge_preopen_budget(parse_budget, 1)?;
                pos = ce;
            } else {
                while pos < len {
                    charge_preopen_budget(parse_budget, 1)?;
                    let cb = raw_bytes[pos];
                    pos += 1;
                    if cb == b'\n' || cb == b'\r' {
                        break;
                    }
                }
                cache.last_comment_span = Some((pct_start, pos));
            }
            if stack.len() == 1
                && evicted_depth == 0
                && array_depth == 0
                && stack.front().is_some_and(|&(_, base, max_c)| max_c == base)
            {
                if let Some(cached_res) = cache.get_resume(pos) {
                    if let Some((open_pos, _, _)) = stack.front() {
                        cache.insert_span(*open_pos, cached_res);
                    }
                    return finish(cached_res, first_resume, stack, cache);
                }
                if first_resume.is_none() {
                    first_resume = Some(pos);
                }
            }
            continue;
        }
        charge_preopen_budget(parse_budget, 1)?;
        pos += 1;
        if b == b')'
            && stack.len() == 1
            && evicted_depth == 0
            && array_depth == 0
            && stack.front().is_some_and(|&(_, base, max_c)| max_c == base)
        {
            if let Some(cached_res) = cache.get_resume(pos) {
                if let Some((open_pos, _, _)) = stack.front() {
                    cache.insert_span(*open_pos, cached_res);
                }
                return finish(cached_res, first_resume, stack, cache);
            }
        }
    }

    finish(None, first_resume, stack, cache)
}

fn read_dict_pass3<'a>(
    raw_bytes: &'a [u8],
    pos: usize,
    ctx: &ReaderContext<'a>,
    max_depth: usize,
    parse_budget: &mut usize,
    cache: &mut Pass3DictCache,
) -> Result<Option<(Dict<'a>, usize, bool)>> {
    let Some((dict_end, exceeded_max_depth)) =
        scan_dict_span_pass3(raw_bytes, pos, max_depth, parse_budget, cache)?
    else {
        return Ok(None);
    };
    let slice = &raw_bytes[pos..dict_end];
    let mut r = Reader::new(slice);
    let dict = r.read_with_context::<Dict<'a>>(ctx);
    Ok(dict.map(|d| (d, pos + r.offset(), exceeded_max_depth)))
}

fn scan_dict_span(
    raw_bytes: &[u8],
    start: usize,
    strict_boundary: bool,
    max_depth: usize,
    parse_budget: &mut usize,
) -> Result<Option<(usize, bool)>> {
    scan_container_span(
        raw_bytes,
        start,
        false,
        strict_boundary,
        max_depth,
        parse_budget,
    )
}

fn scan_array_span(
    raw_bytes: &[u8],
    start: usize,
    max_depth: usize,
    parse_budget: &mut usize,
) -> Result<Option<usize>> {
    Ok(
        scan_container_span(raw_bytes, start, true, true, max_depth, parse_budget)?
            .map(|(end, _)| end),
    )
}

/// Linear O(N) structural nesting check over one bounded PDF object slice.
fn verify_lexical_nesting_slice(slice: &[u8], max_depth: usize) -> Result<()> {
    let mut pos = 0usize;
    let len = slice.len();
    let mut dict_depth = 0usize;
    let mut array_depth = 0usize;

    while pos < len {
        let b = slice[pos];
        if b == b'<' && slice.get(pos + 1) == Some(&b'<') {
            pos += 2;
            dict_depth = dict_depth.saturating_add(1);
            if dict_depth.saturating_add(array_depth) > max_depth {
                return Err(Error::BudgetExceeded(
                    "PDF compressed object stream member exceeds nesting depth limit".to_string(),
                ));
            }
            continue;
        }
        if b == b'>' && slice.get(pos + 1) == Some(&b'>') {
            pos += 2;
            dict_depth = dict_depth.saturating_sub(1);
            continue;
        }
        if b == b'[' {
            pos += 1;
            array_depth = array_depth.saturating_add(1);
            if dict_depth.saturating_add(array_depth) > max_depth {
                return Err(Error::BudgetExceeded(
                    "PDF compressed object stream member exceeds nesting depth limit".to_string(),
                ));
            }
            continue;
        }
        if b == b']' {
            pos += 1;
            array_depth = array_depth.saturating_sub(1);
            continue;
        }
        if b == b'<' {
            pos += 1;
            while pos < len {
                let hb = slice[pos];
                pos += 1;
                if hb == b'>' {
                    break;
                }
            }
            continue;
        }
        if b == b'(' {
            let mut pdepth = 0usize;
            while pos < len {
                match slice[pos] {
                    b'\\' => {
                        pos += 1;
                        if pos < len {
                            pos += 1;
                        }
                    }
                    b'(' => {
                        pdepth += 1;
                        pos += 1;
                    }
                    b')' => {
                        pdepth = pdepth.saturating_sub(1);
                        pos += 1;
                        if pdepth == 0 {
                            break;
                        }
                    }
                    _ => {
                        pos += 1;
                    }
                }
            }
            continue;
        }
        if b == b'%' {
            while pos < len {
                let cb = slice[pos];
                pos += 1;
                if cb == b'\n' || cb == b'\r' {
                    break;
                }
            }
            continue;
        }
        pos += 1;
    }
    Ok(())
}

/// Resolve a direct or indirect integer dictionary entry (`/N` or `/First` on an Object Stream)
/// using exact `(obj_num, gen_num)` pre-open lookup across `xref_map` and `scanned_obj_offsets`.
/// Fails closed with `Error::BudgetExceeded` if an indirect reference points into an Object Stream,
/// has > 8 conflicting definitions, or cannot be resolved cleanly.
fn resolve_direct_or_indirect_usize(
    dict: &Dict<'_>,
    key: &[u8],
    raw_bytes: &[u8],
    xref_map: &HashMap<ObjectIdentifier, PreopenXrefEntry>,
    scanned_obj_offsets: &HashMap<ObjectIdentifier, Vec<usize>>,
    parse_budget: &mut usize,
) -> Result<Option<Vec<usize>>> {
    if let Some(val_ref) = dict.get_ref(key) {
        let target_id: ObjectIdentifier = val_ref.into();
        let mut out = Vec::new();
        if let Some(entry) = xref_map.get(&target_id) {
            match *entry {
                PreopenXrefEntry::ObjStream(_) => {
                    return Err(Error::BudgetExceeded(
                        "PDF Object Stream has indirect metadata stored inside an Object Stream"
                            .to_string(),
                    ));
                }
                PreopenXrefEntry::Normal(off) => {
                    if let Some(v) =
                        read_indirect_u32_exact(raw_bytes, off, target_id, parse_budget)?
                    {
                        out.push(v);
                    }
                }
            }
        }
        if let Some(offsets) = scanned_obj_offsets.get(&target_id) {
            if offsets.len() > 8 {
                return Err(Error::BudgetExceeded(
                    "PDF Object Stream has ambiguous indirect metadata definitions".to_string(),
                ));
            }
            for &off in offsets {
                if let Some(v) = read_indirect_u32_exact(raw_bytes, off, target_id, parse_budget)? {
                    if !out.contains(&v) {
                        out.push(v);
                    }
                }
            }
        }
        if out.is_empty() {
            return Err(Error::BudgetExceeded(
                "PDF Object Stream has unverifiable indirect /N or /First metadata".to_string(),
            ));
        }
        return Ok(Some(out));
    }
    Ok(dict.get::<usize>(key).map(|v| vec![v]))
}

/// Validate nesting depth independently across every bounded member range of a decoded Object
/// Stream (`/Type /ObjStm`), matching `hayro-syntax/src/xref.rs:991-1026`'s exact offset-table
/// slicing (including bounded pre-open resolution of indirect `/N` and `/First`, failing closed on
/// unverifiable indirect metadata) so an unclosed string or comment in one member can never mask
/// a deeply nested object in a subsequent member.
#[allow(clippy::too_many_arguments)]
fn verify_objstm_members_nesting(
    dict: &Dict<'_>,
    decoded: &[u8],
    max_depth: usize,
    max_entries: usize,
    raw_bytes: &[u8],
    xref_map: &HashMap<ObjectIdentifier, PreopenXrefEntry>,
    scanned_obj_offsets: &HashMap<ObjectIdentifier, Vec<usize>>,
    parse_budget: &mut usize,
) -> Result<()> {
    let n_cands = resolve_direct_or_indirect_usize(
        dict,
        b"N",
        raw_bytes,
        xref_map,
        scanned_obj_offsets,
        parse_budget,
    )?;
    let first_cands = resolve_direct_or_indirect_usize(
        dict,
        b"First",
        raw_bytes,
        xref_map,
        scanned_obj_offsets,
        parse_budget,
    )?;

    if let (Some(ns), Some(firsts)) = (n_cands, first_cands) {
        let mut any_header_ok = false;
        for &num_objects in &ns {
            if num_objects > max_entries {
                return Err(Error::BudgetExceeded(
                    "PDF Object Stream declares excessive member count".to_string(),
                ));
            }
            for &first_offset in &firsts {
                if let Some(header) = decoded.get(..first_offset) {
                    let mut r = Reader::new(header);
                    let mut starts: Vec<Option<usize>> = Vec::with_capacity(num_objects);
                    let mut last_start: Option<usize> = None;
                    let mut header_ok = true;

                    for _ in 0..num_objects {
                        r.skip_white_spaces_and_comments();
                        if r.read_without_context::<u32>().is_none() {
                            header_ok = false;
                            break;
                        }
                        r.skip_white_spaces_and_comments();
                        let Some(rel_off) = r.read_without_context::<usize>() else {
                            header_ok = false;
                            break;
                        };
                        let start = first_offset.checked_add(rel_off).filter(|&s| {
                            s < decoded.len() && last_start.is_none_or(|last| s > last)
                        });
                        last_start = start.or(last_start);
                        starts.push(start);
                    }

                    if header_ok {
                        any_header_ok = true;
                        let mut end = decoded.len();
                        for start in starts.into_iter().rev().flatten() {
                            verify_lexical_nesting_slice(&decoded[start..end], max_depth)?;
                            end = start;
                        }
                    }
                }
            }
        }
        if any_header_ok {
            return Ok(());
        }
    }

    let fallback_slice = dict
        .get::<usize>(b"First")
        .and_then(|f| decoded.get(f..))
        .unwrap_or(decoded);
    verify_lexical_nesting_slice(fallback_slice, max_depth)
}

/// Parse a `Dict` at `pos` strictly bounded by [`scan_dict_span`] and `parse_budget`, returning
/// `(dict, after_dict_abs_offset)`.
pub(crate) fn read_dict_budgeted<'a>(
    raw_bytes: &'a [u8],
    pos: usize,
    ctx: &ReaderContext<'a>,
    max_depth: usize,
    parse_budget: &mut usize,
) -> Result<Option<(Dict<'a>, usize)>> {
    Ok(
        read_dict_budgeted_with_mode(raw_bytes, pos, ctx, true, max_depth, parse_budget)?
            .map(|(dict, after, _)| (dict, after)),
    )
}

fn read_dict_budgeted_with_mode<'a>(
    raw_bytes: &'a [u8],
    pos: usize,
    ctx: &ReaderContext<'a>,
    strict_boundary: bool,
    max_depth: usize,
    parse_budget: &mut usize,
) -> Result<Option<(Dict<'a>, usize, bool)>> {
    let Some((dict_end, exceeded_max_depth)) =
        scan_dict_span(raw_bytes, pos, strict_boundary, max_depth, parse_budget)?
    else {
        return Ok(None);
    };
    let slice = &raw_bytes[pos..dict_end];
    let mut r = Reader::new(slice);
    let dict = r.read_with_context::<Dict<'a>>(ctx);
    Ok(dict.map(|d| (d, pos + r.offset(), exceeded_max_depth)))
}

/// Given an index `obj_pos` pointing at `b"obj"` in `raw_bytes`, check whether it is preceded by
/// a valid `hayro-syntax` [`ObjectIdentifier`] (`<obj_num> <gen_num> obj`, including comments or
/// delimiters between/after tokens such as `5%c\n0%c\nobj<<`) within 128 bytes. Returns
/// `(ObjectIdentifier, start)`.
fn parse_obj_header_before(
    raw_bytes: &[u8],
    obj_pos: usize,
    parse_budget: &mut usize,
) -> Result<Option<(ObjectIdentifier, usize)>> {
    // Must be followed by EOF, whitespace, or a PDF delimiter (rejects `object`, etc.).
    if raw_bytes
        .get(obj_pos + 3)
        .is_some_and(|&b| !is_pdf_whitespace(b) && !is_pdf_delimiter(b))
    {
        return Ok(None);
    }
    let lo = obj_pos.saturating_sub(128);
    let mut p = obj_pos;
    while p > lo {
        p -= 1;
        charge_preopen_budget(parse_budget, 1)?;
        if !raw_bytes[p].is_ascii_digit() {
            continue;
        }
        if p > 0 && raw_bytes[p - 1].is_ascii_digit() {
            continue;
        }
        if p > 0 && !is_pdf_whitespace(raw_bytes[p - 1]) && !is_pdf_delimiter(raw_bytes[p - 1]) {
            continue;
        }
        let mut verify = Reader::new(&raw_bytes[p..obj_pos + 3]);
        if let Some(id) = verify.read_without_context::<ObjectIdentifier>() {
            if verify.at_end() {
                return Ok(Some((id, p)));
            }
        }
    }
    Ok(None)
}

struct DiscoveredStreamDict<'a> {
    dict: Dict<'a>,
    after_dict_offset: usize,
    is_objstm_cand: bool,
    is_xref_cand: bool,
}

fn classify_stream_dict(
    dict: &Dict<'_>,
    obj_num: Option<u32>,
    type2_targets: &HashSet<u32>,
) -> (bool, bool) {
    let is_objstm_type = dict
        .get::<Name<'_>>(b"Type")
        .is_some_and(|n| n.as_str() == "ObjStm");
    let is_xref_type = dict
        .get::<Name<'_>>(b"Type")
        .is_some_and(|n| n.as_str() == "XRef");
    let has_unresolved_type =
        dict.contains_key(b"Type") && dict.get::<Object<'_>>(b"Type").is_none();
    let has_objstm_keys = !is_xref_type && dict.contains_key(b"N") && dict.contains_key(b"First");
    let is_type2_target = obj_num.is_some_and(|n| type2_targets.contains(&n));
    let is_objstm_cand =
        is_objstm_type || has_unresolved_type || has_objstm_keys || is_type2_target;
    (is_objstm_cand, is_xref_type)
}

/// Pre-open strictly O(N)-budgeted verification of every candidate Object Stream and XRef stream
/// in `raw_bytes` BEFORE `Pdf::new_with_password` can invoke Hayro's unbounded `ObjectStream::new`
/// or `fallback_xref_map_inner` repair scanner.
#[allow(clippy::too_many_arguments)]
fn preflight_raw_object_streams<'a>(
    raw_bytes: &'a [u8],
    limits: Limits,
    initial_has_encrypt: bool,
    endstreams: &mut EndstreamIndex,
    xref_map: &HashMap<ObjectIdentifier, PreopenXrefEntry>,
    type2_targets: &HashSet<u32>,
    checked_bodies: &mut HashSet<(usize, usize)>,
    total_decoded: &mut usize,
    parse_budget: &mut usize,
) -> Result<()> {
    let ctx = ReaderContext::dummy();
    let max_candidates = limits.max_objects.saturating_add(4096);
    let max_known_dicts = max_candidates.saturating_mul(2);
    let mut has_encrypt = initial_has_encrypt;
    let mut scanned_obj_offsets: HashMap<ObjectIdentifier, Vec<usize>> = HashMap::new();
    let mut discovered: Vec<DiscoveredStreamDict<'a>> = Vec::new();
    let mut seen_dict_positions: HashSet<usize> = HashSet::new();
    let mut known_dict_ends: HashMap<usize, usize> = HashMap::new();

    let push_candidate = |discovered: &mut Vec<DiscoveredStreamDict<'a>>,
                          cand: DiscoveredStreamDict<'a>|
     -> Result<()> {
        if discovered.len() >= max_candidates {
            return Err(Error::BudgetExceeded(
                "PDF exceeds pre-open candidate stream limit".to_string(),
            ));
        }
        discovered.push(cand);
        Ok(())
    };

    let record_known_dict = |known_dict_ends: &mut HashMap<usize, usize>,
                             dict_pos: usize,
                             after_dict: usize|
     -> Result<()> {
        if !known_dict_ends.contains_key(&dict_pos) {
            if known_dict_ends.len() >= max_known_dicts {
                return Err(Error::BudgetExceeded(
                    "PDF exceeds pre-open dictionary index limit".to_string(),
                ));
            }
            known_dict_ends.insert(dict_pos, after_dict);
        }
        Ok(())
    };

    // Pass 1a: Raw `b"obj"` scan with ZERO string/comment/dict skipping (handles `5 0 obj`,
    // `5%c\n0%c\nobj`, and `5 0 obj<<`, and records ALL scanned `(obj_num, gen_num)` offsets).
    let mut scan = 0usize;
    while let Some(rel) = raw_bytes
        .get(scan..)
        .and_then(|s| s.windows(3).position(|w| w == b"obj"))
    {
        let obj_pos = scan + rel;
        scan = obj_pos + 3;
        charge_preopen_budget(parse_budget, 3)?;
        let Some((obj_id, obj_start)) = parse_obj_header_before(raw_bytes, obj_pos, parse_budget)?
        else {
            continue;
        };
        if !scanned_obj_offsets.contains_key(&obj_id) && scanned_obj_offsets.len() >= max_candidates
        {
            return Err(Error::BudgetExceeded(
                "PDF exceeds pre-open indirect object count budget".to_string(),
            ));
        }
        let entry = scanned_obj_offsets.entry(obj_id).or_default();
        if entry.len() <= 9 {
            entry.push(obj_start);
        }

        let mut after_obj = Reader::new(raw_bytes);
        after_obj.jump(obj_pos + 3);
        skip_ws_and_comments_budgeted(&mut after_obj, parse_budget)?;
        let val_pos = after_obj.offset();
        if raw_bytes.get(val_pos..val_pos + 2) == Some(b"<<") {
            if let Some((dict, after_dict)) =
                read_dict_budgeted(raw_bytes, val_pos, &ctx, limits.max_depth, parse_budget)?
            {
                record_known_dict(&mut known_dict_ends, val_pos, after_dict)?;
                if dict_indicates_encryption(&dict) {
                    has_encrypt = true;
                }
                let (is_objstm_cand, is_xref_cand) =
                    classify_stream_dict(&dict, Some(obj_id.obj_number), type2_targets);
                if (is_objstm_cand || is_xref_cand) && seen_dict_positions.insert(val_pos) {
                    push_candidate(
                        &mut discovered,
                        DiscoveredStreamDict {
                            dict,
                            after_dict_offset: after_dict,
                            is_objstm_cand,
                            is_xref_cand,
                        },
                    )?;
                }
            }
        } else if raw_bytes.get(val_pos) == Some(&b'[') {
            if let Some(after_arr) =
                scan_array_span(raw_bytes, val_pos, limits.max_depth, parse_budget)?
            {
                record_known_dict(&mut known_dict_ends, val_pos, after_arr)?;
            }
        }
    }

    // Pass 1b: Raw `b"trailer"` scan for `/Encrypt` in repaired/unlinked trailers.
    let mut tscan = 0usize;
    while let Some(rel) = raw_bytes
        .get(tscan..)
        .and_then(|s| s.windows(7).position(|w| w == b"trailer"))
    {
        let tpos = tscan + rel;
        tscan = tpos + 7;
        charge_preopen_budget(parse_budget, 7)?;
        if tpos > 0
            && !is_pdf_whitespace(raw_bytes[tpos - 1])
            && !is_pdf_delimiter(raw_bytes[tpos - 1])
        {
            continue;
        }
        let mut after_tr = Reader::new(raw_bytes);
        after_tr.jump(tpos + 7);
        skip_ws_and_comments_budgeted(&mut after_tr, parse_budget)?;
        let dict_pos = after_tr.offset();
        if raw_bytes.get(dict_pos..dict_pos + 2) == Some(b"<<") {
            if let Some((dict, after_dict)) =
                read_dict_budgeted(raw_bytes, dict_pos, &ctx, limits.max_depth, parse_budget)?
            {
                record_known_dict(&mut known_dict_ends, dict_pos, after_dict)?;
                if dict_indicates_encryption(&dict) {
                    has_encrypt = true;
                }
            }
        }
    }

    // Pass 2: Direct offset lookup for every type-2 XRef target (both XRef `(target, 0)` and
    // any scanned `(target, 0)` definitions in case Hayro repairs and resolves the last one).
    for &target_obj_num in type2_targets {
        let target_id = ObjectIdentifier::new(target_obj_num, 0);
        let mut offsets_to_check: Vec<usize> = Vec::new();
        if let Some(PreopenXrefEntry::Normal(off)) = xref_map.get(&target_id) {
            offsets_to_check.push(*off);
        }
        if let Some(scanned) = scanned_obj_offsets.get(&target_id) {
            for &off in scanned {
                if !offsets_to_check.contains(&off) {
                    offsets_to_check.push(off);
                }
            }
        }
        for off in offsets_to_check {
            if off >= raw_bytes.len() {
                continue;
            }
            let mut probe = Reader::new(raw_bytes);
            probe.jump(off);
            skip_ws_and_comments_budgeted(&mut probe, parse_budget)?;
            if read_u32_budgeted(&mut probe, parse_budget)?.is_some() {
                skip_ws_and_comments_budgeted(&mut probe, parse_budget)?;
                if read_i32_budgeted(&mut probe, parse_budget)?.is_some() {
                    skip_ws_and_comments_budgeted(&mut probe, parse_budget)?;
                    if probe.forward_tag(b"obj").is_some() {
                        skip_ws_and_comments_budgeted(&mut probe, parse_budget)?;
                        let dict_pos = probe.offset();
                        if raw_bytes.get(dict_pos..dict_pos + 2) == Some(b"<<") {
                            if let Some((dict, after_dict)) = read_dict_budgeted(
                                raw_bytes,
                                dict_pos,
                                &ctx,
                                limits.max_depth,
                                parse_budget,
                            )? {
                                record_known_dict(&mut known_dict_ends, dict_pos, after_dict)?;
                                if dict_indicates_encryption(&dict) {
                                    has_encrypt = true;
                                }
                                if seen_dict_positions.insert(dict_pos) {
                                    let is_xref = dict
                                        .get::<Name<'_>>(b"Type")
                                        .is_some_and(|n| n.as_str() == "XRef");
                                    push_candidate(
                                        &mut discovered,
                                        DiscoveredStreamDict {
                                            dict,
                                            after_dict_offset: after_dict,
                                            is_objstm_cand: true,
                                            is_xref_cand: is_xref,
                                        },
                                    )?;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Pass 3: Exact budgeted mirror of Hayro's `fallback_xref_map_inner` (`xref.rs:84-158`),
    // skipping already-parsed dicts in O(1) via `known_dict_ends` and memoizing matched/unclosed
    // spans across repeated incomplete binary raster tokens via `Pass3DictCache`.
    let mut r = Reader::new(raw_bytes);
    let mut last_obj_num: Option<u32> = None;
    let mut pass3_cache = Pass3DictCache::new(raw_bytes, max_known_dicts);
    while !r.at_end() {
        let cur_pos = r.offset();
        if r.peek_byte().is_some_and(|b| b.is_ascii_digit()) {
            let mut probe = r.clone();
            if let Some(obj_num) = read_u32_budgeted(&mut probe, parse_budget)? {
                skip_ws_and_comments_budgeted(&mut probe, parse_budget)?;
                if read_i32_budgeted(&mut probe, parse_budget)?.is_some() {
                    skip_ws_and_comments_budgeted(&mut probe, parse_budget)?;
                    if probe.forward_tag(b"obj").is_some()
                        && probe
                            .peek_byte()
                            .is_none_or(|nb| is_pdf_whitespace(nb) || is_pdf_delimiter(nb))
                    {
                        last_obj_num = Some(obj_num);
                        r = probe;
                        continue;
                    }
                }
            }
            r.forward_while(|b| !is_pdf_whitespace(b));
            if r.offset() == cur_pos {
                r.forward();
            }
            charge_preopen_budget(parse_budget, r.offset().saturating_sub(cur_pos))?;
        } else if raw_bytes.get(cur_pos..cur_pos + 2) == Some(b"<<") {
            if let Some(&already_end) = known_dict_ends.get(&cur_pos) {
                r.jump(already_end.max(cur_pos + 2));
                continue;
            }
            if let Some((dict, after_dict, exceeded_max_depth)) = read_dict_pass3(
                raw_bytes,
                cur_pos,
                &ctx,
                limits.max_depth,
                parse_budget,
                &mut pass3_cache,
            )? {
                let is_enc = dict_indicates_encryption(&dict);
                if is_enc {
                    has_encrypt = true;
                }
                let (is_objstm_cand, is_xref_cand) =
                    classify_stream_dict(&dict, last_obj_num, type2_targets);
                if exceeded_max_depth {
                    let followed_by_stream = {
                        let mut st = Reader::new(raw_bytes);
                        st.jump(after_dict);
                        skip_ws_and_comments_budgeted(&mut st, parse_budget)?;
                        st.forward_tag(b"stream").is_some()
                    };
                    if is_enc || is_objstm_cand || is_xref_cand || followed_by_stream {
                        return Err(Error::BudgetExceeded(
                            "PDF repair dictionary exceeds nesting depth limit".to_string(),
                        ));
                    }
                }
                if (is_objstm_cand || is_xref_cand) && seen_dict_positions.insert(cur_pos) {
                    push_candidate(
                        &mut discovered,
                        DiscoveredStreamDict {
                            dict,
                            after_dict_offset: after_dict,
                            is_objstm_cand,
                            is_xref_cand,
                        },
                    )?;
                }
                r.jump(after_dict.max(cur_pos + 2));
            } else {
                r.forward_while(|b| !is_pdf_whitespace(b));
                if r.offset() == cur_pos {
                    r.forward();
                }
                charge_preopen_budget(parse_budget, r.offset().saturating_sub(cur_pos))?;
            }
        } else {
            r.forward_while(|b| !is_pdf_whitespace(b));
            if r.offset() == cur_pos {
                r.forward();
            }
            charge_preopen_budget(parse_budget, r.offset().saturating_sub(cur_pos))?;
        }
    }

    // Pass 4: Slice and enforce bounded decompression on every discovered candidate now that
    // `scanned_obj_offsets` and `has_encrypt` are complete across the entire file.
    // Track completed ObjStm member-nesting validation separately from `checked_bodies` so
    // non-XRef streams already decoded during `walk_xref_chain` can never skip member checks.
    let mut verified_objstm_members: HashSet<(usize, usize)> = HashSet::new();
    for cand in discovered {
        let mut sr = Reader::new(raw_bytes);
        sr.jump(cand.after_dict_offset);
        let Some(slices) = slice_raw_stream_after_dict(
            &mut sr,
            &cand.dict,
            endstreams,
            xref_map,
            &scanned_obj_offsets,
            false,
            parse_budget,
        )?
        else {
            continue;
        };

        let slice_list = match slices {
            StreamSlices::Slices(list) => list,
            StreamSlices::UnresolvedIndirectLength => {
                return Err(Error::BudgetExceeded(
                    "PDF Object/XRef Stream has unverifiable indirect /Length".to_string(),
                ));
            }
        };

        for (body, body_off) in slice_list {
            if body.len() > limits.max_stream_bytes {
                return Err(Error::BudgetExceeded(
                    "PDF Object/XRef Stream exceeds single-stream size budget".to_string(),
                ));
            }

            if cand.is_objstm_cand && has_encrypt {
                if has_non_crypt_or_unresolved_filter(&cand.dict) {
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

            if cand.is_objstm_cand || cand.is_xref_cand {
                let first_decode = checked_bodies.insert((body_off, body.len()));
                let needs_member_check =
                    cand.is_objstm_cand && verified_objstm_members.insert((body_off, body.len()));
                if first_decode || needs_member_check {
                    let remaining = if first_decode {
                        limits
                            .max_total_decompressed_bytes
                            .saturating_sub(*total_decoded)
                    } else {
                        limits.max_stream_bytes
                    };
                    match decode_raw_bytes_bounded(
                        body,
                        &cand.dict,
                        limits,
                        remaining,
                        None,
                        needs_member_check,
                        None,
                    ) {
                        Ok((decoded_opt, decoded_len)) => {
                            if first_decode {
                                *total_decoded = total_decoded.saturating_add(decoded_len);
                                if *total_decoded > limits.max_total_decompressed_bytes {
                                    return Err(Error::BudgetExceeded(
                                        "PDF Object/XRef Streams exceed total decompression budget"
                                            .to_string(),
                                    ));
                                }
                            }
                            if needs_member_check {
                                if let Some(decoded) = decoded_opt {
                                    verify_objstm_members_nesting(
                                        &cand.dict,
                                        &decoded,
                                        limits.max_depth,
                                        max_candidates,
                                        raw_bytes,
                                        xref_map,
                                        &scanned_obj_offsets,
                                        parse_budget,
                                    )?;
                                }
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
        opened_by_owner: false,
    }
}

/// Whether `password` is the one of the owner of this file. It is only asked after the file was
/// opened with it, and what cannot be read says no.
pub(crate) fn is_owner(pdf: &Pdf, raw_bytes: &[u8], password: &str) -> bool {
    let ctx = ReaderContext::dummy();
    let trailer = find_last_startxref_offset(raw_bytes)
        .and_then(|offset| read_trailer_dict_at(raw_bytes, offset, &ctx));
    let Some(trailer) = trailer else {
        return false;
    };
    let entries = |dict: &Dict<'_>| {
        let revision = dict.get::<i32>(b"R")?;
        tracing::debug!(revision, "checking PDF owner permissions");
        if (2..=4).contains(&revision) {
            let ids = trailer.get::<Array<'_>>(b"ID")?;
            let id = ids.iter::<PdfString<'_>>().next()?;
            return legacy_owner(dict, revision, id.as_bytes(), password);
        }
        let owner = dict.get::<PdfString<'_>>(b"O")?;
        let user = dict.get::<PdfString<'_>>(b"U")?;
        Some(crate::protect::is_owner_password(
            password,
            revision,
            owner.as_bytes(),
            user.as_bytes(),
        ))
    };
    let found = match trailer.get_ref(b"Encrypt") {
        // Read again as it is in the file: its strings are not encrypted, but would be taken for
        // that.
        Some(id) => {
            let dict = pdf.xref().get::<Dict<'_>>(ObjectIdentifier::from(id));
            dict.and_then(|dict| {
                let raw = ReaderContext::dummy();
                let dict = Reader::new(dict.data()).read_with_context::<Dict<'_>>(&raw)?;
                entries(&dict)
            })
        }
        None => trailer
            .get::<Dict<'_>>(b"Encrypt")
            .and_then(|dict| entries(&dict)),
    };
    found.unwrap_or(false)
}

/// Standard security handler, ISO 32000-1 algorithms 2, 4, 5 and 7.
/// Only a positive match against /U grants owner rights. A missing entry or
/// unsupported key size leaves the author's restrictions in place.
fn legacy_owner(dict: &Dict<'_>, revision: i32, id: &[u8], password: &str) -> Option<bool> {
    use md5::{Digest, Md5};
    const PAD: [u8; 32] = [
        0x28, 0xbf, 0x4e, 0x5e, 0x4e, 0x75, 0x8a, 0x41, 0x64, 0, 0x4e, 0x56, 0xff, 0xfa, 1, 8,
        0x2e, 0x2e, 0, 0xb6, 0xd0, 0x68, 0x3e, 0x80, 0x2f, 0x0c, 0xa9, 0xfe, 0x64, 0x53, 0x69,
        0x7a,
    ];
    let bits = match dict.get::<u8>(b"V")? {
        1 => 40,
        2 => dict.get::<u16>(b"Length").unwrap_or(40),
        4 => dict.get::<u16>(b"Length").unwrap_or(128),
        _ => return None,
    };
    if !(40..=128).contains(&bits) || !bits.is_multiple_of(8) {
        return None;
    }
    let n = usize::from(bits / 8);
    let owner = dict.get::<PdfString<'_>>(b"O")?;
    let user = dict.get::<PdfString<'_>>(b"U")?;
    let permissions = dict.get::<i64>(b"P")? as u32;
    let mut padded = [0; 32];
    let mut chars = password.chars();
    let mut padding = PAD.into_iter();
    for byte in &mut padded {
        *byte = match chars.next() {
            Some(c) => (0..=u8::MAX).find(|&b| pdf_doc_encoding_char(b) == c)?,
            None => padding.next()?,
        };
    }
    let mut digest = Md5::digest(padded);
    if revision >= 3 {
        for _ in 0..50 {
            digest = Md5::digest(digest);
        }
    }
    let last = if revision == 2 { 0 } else { 19 };
    let mut candidate: [u8; 32] = owner.as_bytes().try_into().ok()?;
    for round in (0..=last).rev() {
        legacy_round(
            &digest[..if revision == 2 { 5 } else { n }],
            round,
            &mut candidate,
        )?;
    }
    let mut hash = Md5::new()
        .chain_update(candidate)
        .chain_update(owner.as_bytes())
        .chain_update(permissions.to_le_bytes())
        .chain_update(id);
    if revision == 4 && !dict.get::<bool>(b"EncryptMetadata").unwrap_or(true) {
        hash.update([0xff; 4]);
    }
    digest = hash.finalize();
    if revision >= 3 {
        for _ in 0..50 {
            digest = Md5::digest(&digest[..n]);
        }
    }
    let mut check = if revision == 2 {
        PAD.to_vec()
    } else {
        Md5::new()
            .chain_update(PAD)
            .chain_update(id)
            .finalize()
            .to_vec()
    };
    for round in 0..=last {
        legacy_round(&digest[..n], round, &mut check)?;
    }
    Some(user.as_bytes().get(..check.len())? == check)
}

// RC4 takes its key size as a type. Older PDFs allow every whole byte from 5 to 16.
fn legacy_round(key: &[u8], round: u8, bytes: &mut [u8]) -> Option<()> {
    use rc4::{consts, KeyInit, Rc4, StreamCipher};
    let mut adjusted = [0u8; 16];
    for (out, byte) in adjusted.iter_mut().zip(key) {
        *out = byte ^ round;
    }
    let adjusted = adjusted.get(..key.len())?;
    macro_rules! sizes {
        ($($n:literal => $size:ident),*) => {
            match key.len() {
                $($n => Rc4::<consts::$size>::new_from_slice(adjusted).ok()?.apply_keystream(bytes),)*
                _ => return None,
            }
        };
    }
    sizes!(5 => U5, 6 => U6, 7 => U7, 8 => U8, 9 => U9, 10 => U10,
           11 => U11, 12 => U12, 13 => U13, 14 => U14, 15 => U15, 16 => U16);
    Some(())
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
        report.depth_exceeded = true;
        return;
    }
    for item in arr.raw_iter() {
        if let MaybeRef::NotRef(obj) = item {
            match obj {
                Object::Dict(d) => {
                    inspect_dict_security(&d, raw_bytes, report, seen_sig_ids, depth + 1, limits)
                }
                Object::Array(a) => {
                    inspect_array_security(&a, raw_bytes, report, seen_sig_ids, depth + 1, limits)
                }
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
        report.depth_exceeded = true;
        return;
    }
    let has_js_key = dict.contains_key(b"JS");
    let action_s = dict.get::<Name<'_>>(b"S");
    let is_js_action = action_s
        .as_ref()
        .is_some_and(|n| n.as_str() == "JavaScript");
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
    // Detect standalone signatures and document timestamps deduplicated by ObjectIdentifier.
    if dict
        .get::<Name<'_>>(b"Type")
        .is_some_and(|n| matches!(n.as_str(), "Sig" | "DocTimeStamp"))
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
                    let summary =
                        parse_sig_dict(&field_name, &v, raw_bytes, limits.max_string_bytes);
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
    let sub_filter = v
        .get::<Name<'_>>(b"SubFilter")
        .map(|n| n.as_str().to_string());
    let contents_len = v
        .get::<PdfString<'_>>(b"Contents")
        .map_or(0, |s| s.as_bytes().len());
    let covers_whole_document = signature_range(v)
        .and_then(|range| signed_end(raw_bytes, range, signature_contents(v, raw_bytes)?))
        == Some(raw_bytes.len());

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

// Require a direct string token in this exact dictionary. Equal decoded bytes
// elsewhere (including in another signature) do not identify the signed gap.
pub(crate) fn signature_contents(dict: &Dict<'_>, bytes: &[u8]) -> Option<std::ops::Range<usize>> {
    let mut gap = None;
    visit_dict_tokens(dict.data(), |key, span| {
        if key == b"Contents" {
            let token = &dict.data()[span];
            if gap.is_some() {
                return None;
            }
            match token {
                [b'(', .., b')'] => {}
                [b'<', hex @ .., b'>']
                    if hex
                        .iter()
                        .all(|&b| b.is_ascii_hexdigit() || is_pdf_whitespace(b)) => {}
                _ => return None,
            }
            let start = (token.as_ptr() as usize).checked_sub(bytes.as_ptr() as usize)?;
            let end = start.checked_add(token.len())?;
            if end > bytes.len() {
                return None;
            }
            gap = Some(start..end);
        }
        Some(())
    })?;
    gap
}

pub(crate) fn signed_end(
    bytes: &[u8],
    [start, a, b, c]: [usize; 4],
    gap: std::ops::Range<usize>,
) -> Option<usize> {
    let end = b.checked_add(c)?;
    (start == 0 && a > 0 && a < b && c > 0 && end <= bytes.len() && (a..b) == gap).then_some(end)
}

// Read original integer tokens. Numeric conversions can round fractions or
// truncate oversized offsets on 32-bit targets.
pub(crate) fn signature_range(dict: &Dict<'_>) -> Option<[usize; 4]> {
    let mut result = None;
    visit_dict_tokens(dict.data(), |key, span| {
        if key == b"ByteRange" {
            if result.is_some() {
                return None;
            }
            let data = dict.data()[span].strip_prefix(b"[")?.strip_suffix(b"]")?;
            let mut reader = Reader::new(data);
            let mut numbers = [0; 4];
            for (i, number) in numbers.iter_mut().enumerate() {
                let before = reader.offset();
                reader.skip_white_spaces_and_comments();
                if i != 0 && reader.offset() == before {
                    return None;
                }
                let _ = reader.forward_tag(b"+");
                let start = reader.offset();
                reader.forward_while(|b| b.is_ascii_digit());
                *number = std::str::from_utf8(&data[start..reader.offset()])
                    .ok()?
                    .parse()
                    .ok()?;
            }
            reader.skip_white_spaces_and_comments();
            if !reader.at_end() {
                return None;
            }
            result = Some(numbers);
        }
        Some(())
    })?;
    result
}

pub(crate) fn decode_pdf_hex_gap(gap: &[u8]) -> Option<Vec<u8>> {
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

        let v5_unknown =
            parse_dict_bytes(b"<< /Filter /Standard /V 5 /R 6 /StmF /Bogus /StrF /Bogus >>");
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
        let bad_stmf =
            parse_dict_bytes(b"<< /Filter /Standard /V 4 /R 4 /StmF 123 /StrF /Identity >>");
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
        hex_os
            .extend_from_slice(b") /Type /Obj#53tm /Filter /FlateDecode /Length 2 >>\nstream \t\n");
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

    #[test]
    fn round7_hiding_indirect_length_xref_row_and_encrypted_precedence() {
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![0u8; 200 * 1024], 6);

        // 1. `(` inside a preceding decoy stream must NEVER hide an ObjStm from pre-open scanning.
        let mut paren_hide = b"%PDF-1.7\n".to_vec();
        paren_hide.extend_from_slice(b"1 0 obj\n<< /Decoy 1 >>\nstream\n(no-endstream-here\n");
        paren_hide.extend_from_slice(b"2 0 obj\n<< /Pad (");
        paren_hide.extend_from_slice(&vec![b'x'; 5000]);
        paren_hide
            .extend_from_slice(b") /Type /Obj#53tm /Filter /FlateDecode /Length 2 >>\nstream \t\n");
        paren_hide.extend_from_slice(&bomb);
        paren_hide.extend_from_slice(b"\nendstream\nendobj\n");
        assert!(matches!(
            verify_xref_prev_chain(&paren_hide, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // 2. Wrapping an ObjStm inside `<< /X ( ... ) >>` must NEVER hide it either.
        let mut dict_wrap = b"%PDF-1.7\n<< /X (\n".to_vec();
        dict_wrap.extend_from_slice(
            format!(
                "2 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Filter /FlateDecode /Length {} >>\nstream\n",
                bomb.len()
            )
            .as_bytes(),
        );
        dict_wrap.extend_from_slice(&bomb);
        dict_wrap.extend_from_slice(b"\nendstream\nendobj\n) >>\n");
        assert!(matches!(
            verify_xref_prev_chain(&dict_wrap, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // 3. Indirect `/Length 9 0 R` where the deflate stream starts with a non-final stored
        //    block containing literal `endstream` followed by a 200 KiB raw-deflate bomb!
        let raw_bomb = miniz_oxide::deflate::compress_to_vec(&vec![0u8; 200 * 1024], 6);
        let mut embedded_endstream_deflate = Vec::new();
        // Raw deflate non-final stored block (BFINAL=0, BTYPE=00 -> 0x00), LEN=9, NLEN=!9, payload="endstream".
        embedded_endstream_deflate.push(0x00);
        embedded_endstream_deflate.extend_from_slice(&9u16.to_le_bytes());
        embedded_endstream_deflate.extend_from_slice(&(!9u16).to_le_bytes());
        embedded_endstream_deflate.extend_from_slice(b"endstream");
        embedded_endstream_deflate.extend_from_slice(&raw_bomb);

        let mut ind_len_pdf = b"%PDF-1.7\n".to_vec();
        ind_len_pdf.extend_from_slice(
            b"5 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Filter /FlateDecode /Length 9 0 R >>\nstream\n",
        );
        ind_len_pdf.extend_from_slice(&embedded_endstream_deflate);
        ind_len_pdf.extend_from_slice(
            format!(
                "\nendstream\nendobj\n9 0 obj\n{}\nendobj\n",
                embedded_endstream_deflate.len()
            )
            .as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&ind_len_pdf, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // Unresolvable indirect `/Length 99 0 R` on an ObjStm also fails closed.
        let unres_len = b"%PDF-1.7\n5 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Length 99 0 R >>\nstream\nabc\nendstream\nendobj\n";
        assert!(matches!(
            verify_xref_prev_chain(unres_len, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // 4. XRef stream containing an unknown type-3 row BEFORE a type-2 target row must
        //    continue scanning, catch the type-2 target bomb, and mark Incomplete on benign files.
        let mut t3_bomb = b"%PDF-1.7\n".to_vec();
        let target_off = t3_bomb.len();
        t3_bomb.extend_from_slice(
            format!(
                "5 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n",
                bomb.len()
            )
            .as_bytes(),
        );
        t3_bomb.extend_from_slice(&bomb);
        t3_bomb.extend_from_slice(b"\nendstream\nendobj\n");
        let mut rows = Vec::new();
        rows.extend_from_slice(&[1, (target_off >> 8) as u8, target_off as u8, 0]); // obj 5 normal
        rows.extend_from_slice(&[3, 0, 0, 0]); // obj 6 unknown type 3
        rows.extend_from_slice(&[2, 0, 5, 0]); // obj 7 compressed in obj 5
        let xoff = t3_bomb.len();
        t3_bomb.extend_from_slice(
            format!(
                "10 0 obj\n<< /Type /XRef /Size 8 /Index [5 3] /W [1 2 1] /Length {} >>\nstream\n",
                rows.len()
            )
            .as_bytes(),
        );
        t3_bomb.extend_from_slice(&rows);
        t3_bomb.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{xoff}\n%%EOF\n").as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&t3_bomb, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // Benign XRef stream with a type-3 row must propagate `Incomplete`.
        let mut t3_benign = b"%PDF-1.7\n".to_vec();
        let xoff_b = t3_benign.len();
        let b_rows = [0u8, 0, 0, 0, 3, 0, 0, 0];
        t3_benign.extend_from_slice(
            format!(
                "1 0 obj\n<< /Type /XRef /Size 2 /W [1 2 1] /Length {} >>\nstream\n",
                b_rows.len()
            )
            .as_bytes(),
        );
        t3_benign.extend_from_slice(&b_rows);
        t3_benign.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{xoff_b}\n%%EOF\n").as_bytes(),
        );
        assert_eq!(
            verify_xref_prev_chain(&t3_benign, Limits::attachment()).unwrap(),
            XrefChainOutcome::Incomplete
        );

        // 5. Encrypted ObjStm preferring `/F /FlateDecode` over `/Filter /Crypt`, and unresolved
        //    `/DecodeParms 99 0 R` on an encrypted ObjStm both fail closed with EncryptionUnsupported.
        for dict_hdr in [
            "1 0 obj\n<< /Type /ObjStm /N 1 /First 0 /F /FlateDecode /Filter /Crypt /Length 4 >>\n",
            "1 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Filter /Crypt /DecodeParms 99 0 R /Length 4 >>\n",
        ] {
            let mut enc = b"%PDF-1.7\n".to_vec();
            let o1 = enc.len();
            enc.extend_from_slice(dict_hdr.as_bytes());
            enc.extend_from_slice(b"stream\nabcd\nendstream\nendobj\n");
            let xo = enc.len();
            enc.extend_from_slice(
                format!(
                    "xref\n0 2\n0000000000 65535 f \n{o1:010} 00000 n \n\
                     trailer\n<< /Size 2 /Root 1 0 R /Encrypt << /Filter /Standard /V 4 /R 4 >> >>\n\
                     startxref\n{xo}\n%%EOF\n"
                )
                .as_bytes(),
            );
            assert!(matches!(
                verify_xref_prev_chain(&enc, Limits::attachment()),
                Err(Error::EncryptionUnsupported(_))
            ));
        }
    }

    #[test]
    fn round8_preopen_budget_gen_length_filter_unity_and_xref_caps() {
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![0u8; 200 * 1024], 6);

        // 1. Strengthened indirect `/Length 9 0 R` tests with an independently valid, benign
        //    5-byte decoy slice (`b"hello"` ending right before `\nendstream`) followed by an
        //    8 KiB tail exceeding `tight_stm.max_stream_bytes = 4 KiB`.
        let mut tight_stm = Limits::attachment();
        tight_stm.max_stream_bytes = 4 * 1024;
        let mut split_body = b"hello\nendstream\n".to_vec();
        split_body.extend_from_slice(&vec![b' '; 8 * 1024]);
        let decoy_len = 5usize; // ends immediately before `\nendstream`

        // Control: exact `9 0 obj 5 endobj` resolves the benign 5-byte slice and passes cleanly.
        let mut ctrl_pdf = b"%PDF-1.7\n".to_vec();
        let c_stm = ctrl_pdf.len();
        ctrl_pdf.extend_from_slice(
            b"5 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Length 9 0 R >>\nstream\n",
        );
        ctrl_pdf.extend_from_slice(&split_body);
        ctrl_pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let c_len = ctrl_pdf.len();
        ctrl_pdf.extend_from_slice(format!("9 0 obj\n{decoy_len}\nendobj\n").as_bytes());
        let c_xref = ctrl_pdf.len();
        ctrl_pdf.extend_from_slice(
            format!(
                "xref\n5 1\n{c_stm:010} 00000 n \n9 1\n{c_len:010} 00000 n \n\
                 trailer\n<< /Size 10 >>\nstartxref\n{c_xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert_eq!(
            verify_xref_prev_chain(&ctrl_pdf, tight_stm).unwrap(),
            XrefChainOutcome::Complete(0),
            "benign 5-byte decoy slice must be independently valid"
        );

        // 1a. Generation-mismatched indirect `/Length 9 0 R`: XRef `(9, 0)` points to
        //     `9 1 obj 5 endobj` (wrong generation) while `9 0 obj <full_len> endobj` is elsewhere.
        let mut gen_pdf = b"%PDF-1.7\n".to_vec();
        let off_stm = gen_pdf.len();
        gen_pdf.extend_from_slice(
            b"5 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Length 9 0 R >>\nstream\n",
        );
        gen_pdf.extend_from_slice(&split_body);
        gen_pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let off_gen1 = gen_pdf.len();
        gen_pdf.extend_from_slice(format!("9 1 obj\n{decoy_len}\nendobj\n").as_bytes());
        gen_pdf.extend_from_slice(format!("9 0 obj\n{}\nendobj\n", split_body.len()).as_bytes());
        let xoff = gen_pdf.len();
        gen_pdf.extend_from_slice(
            format!(
                "xref\n5 1\n{off_stm:010} 00000 n \n9 1\n{off_gen1:010} 00000 n \n\
                 trailer\n<< /Size 10 >>\nstartxref\n{xoff}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&gen_pdf, tight_stm),
            Err(Error::BudgetExceeded(_))
        ));

        // 1b. Hybrid `/XRefStm` overriding `/Prev` with type-2 `ObjStream` for indirect `/Length 9 0 R`
        //     must fail closed even though `/Prev` points `(9, 0)` at the benign `9 0 obj 5 endobj`.
        let mut hyb_pdf = b"%PDF-1.7\n".to_vec();
        let h_stm = hyb_pdf.len();
        hyb_pdf.extend_from_slice(
            b"5 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Length 9 0 R >>\nstream\n",
        );
        hyb_pdf.extend_from_slice(&split_body);
        hyb_pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let h_decoy = hyb_pdf.len();
        hyb_pdf.extend_from_slice(format!("9 0 obj\n{decoy_len}\nendobj\n").as_bytes());
        let h_prev = hyb_pdf.len();
        hyb_pdf.extend_from_slice(
            format!("xref\n9 1\n{h_decoy:010} 00000 n \ntrailer\n<< /Size 10 >>\n").as_bytes(),
        );
        let h_xrefstm = hyb_pdf.len();
        let xstm_row = [2u8, 0, 20, 0]; // obj 9 compressed inside ObjStm 20
        hyb_pdf.extend_from_slice(
            format!(
                "10 0 obj\n<< /Type /XRef /Size 10 /Index [9 1] /W [1 2 1] /Length {} >>\nstream\n",
                xstm_row.len()
            )
            .as_bytes(),
        );
        hyb_pdf.extend_from_slice(&xstm_row);
        hyb_pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let h_top = hyb_pdf.len();
        hyb_pdf.extend_from_slice(
            format!(
                "xref\n5 1\n{h_stm:010} 00000 n \n\
                 trailer\n<< /Size 11 /Prev {h_prev} /XRefStm {h_xrefstm} >>\n\
                 startxref\n{h_top}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&hyb_pdf, tight_stm),
            Err(Error::BudgetExceeded(_))
        ));

        // 2. Repeated unclosed `1 0 obj <</A(` must exhaust the strict O(N) pre-lexer parse budget
        //    and reject cleanly instead of scanning quadratically.
        let mut unclosed = b"%PDF-1.7\n".to_vec();
        for _ in 0..2000 {
            unclosed.extend_from_slice(b"1 0 obj <</A(\n");
        }
        assert!(matches!(
            verify_xref_prev_chain(&unclosed, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // 3. Encrypted ObjStm with `/F [/Crypt] /Filter /FlateDecode` resolves to FlateDecode in
        //    Hayro (Name check precedes Array check) and must fail closed with EncryptionUnsupported.
        let mut enc_mixed = b"%PDF-1.7\n".to_vec();
        let o1 = enc_mixed.len();
        enc_mixed.extend_from_slice(
            b"1 0 obj\n<< /Type /ObjStm /N 1 /First 0 /F [/Crypt] /Filter /FlateDecode /Length 4 >>\nstream\nabcd\nendstream\nendobj\n",
        );
        let xo = enc_mixed.len();
        enc_mixed.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n{o1:010} 00000 n \n\
                 trailer\n<< /Size 2 /Root 1 0 R /Encrypt << /Filter /Standard /V 4 /R 4 >> >>\n\
                 startxref\n{xo}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&enc_mixed, Limits::attachment()),
            Err(Error::EncryptionUnsupported(_))
        ));

        // 4. XRef entry-cap exhaustion returns blocking `Err(Error::BudgetExceeded)` in both
        //    XRef streams and traditional XRef tables.
        let mut tight = Limits::attachment();
        tight.max_objects = 10; // max_entries = 4106
        let mut big_xstm = b"%PDF-1.7\n".to_vec();
        let xstm_off = big_xstm.len();
        let big_rows = vec![0u8; 5000 * 2];
        big_xstm.extend_from_slice(
            format!(
                "1 0 obj\n<< /Type /XRef /Size 5000 /W [1 1 0] /Length {} >>\nstream\n",
                big_rows.len()
            )
            .as_bytes(),
        );
        big_xstm.extend_from_slice(&big_rows);
        big_xstm.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{xstm_off}\n%%EOF\n").as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&big_xstm, tight),
            Err(Error::BudgetExceeded(_))
        ));

        let mut big_xtbl = b"%PDF-1.7\n".to_vec();
        let xtbl_off = big_xtbl.len();
        big_xtbl.extend_from_slice(b"xref\n0 4200\n");
        for _ in 0..4200 {
            big_xtbl.extend_from_slice(b"0000000000 65535 f \n");
        }
        big_xtbl.extend_from_slice(
            format!("trailer\n<< /Size 4200 >>\nstartxref\n{xtbl_off}\n%%EOF\n").as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&big_xtbl, tight),
            Err(Error::BudgetExceeded(_))
        ));

        // 5. Comment-separated and delimiter-adjacent Hayro-valid object headers hidden inside
        //    `<< /X ( ... ) >>` (`5 0%comment\nobj`, `5%c1\n0%c2\nobj`, `(%not) 5 0%c\nobj`, `5 0 obj`
        //    immediately followed by `<<` with no space).
        for (hdr, sep) in [
            ("5 0%comment\nobj", "\n"),
            ("5%c1\n0%c2\nobj", "\n"),
            ("(%not-a-comment) 5 0%c\nobj", "\n"),
            ("5 0 obj", ""),
        ] {
            let mut hidden = b"%PDF-1.7\n<< /X (\n".to_vec();
            hidden.extend_from_slice(
                format!(
                    "{hdr}{sep}<< /Type /ObjStm /N 1 /First 0 /Filter /FlateDecode /Length {} >>\nstream\n",
                    bomb.len()
                )
                .as_bytes(),
            );
            hidden.extend_from_slice(&bomb);
            hidden.extend_from_slice(b"\nendstream\nendobj\n) >>\n");
            assert!(
                matches!(
                    verify_xref_prev_chain(&hidden, Limits::attachment()),
                    Err(Error::BudgetExceeded(_))
                ),
                "header `{hdr}` must be caught by raw obj scan"
            );
        }

        // 6. Unsupported XRef width `/W [1 5 1]` marks `XrefChainOutcome::Incomplete`.
        let mut bad_w = b"%PDF-1.7\n".to_vec();
        let bw_off = bad_w.len();
        let bw_row = [1u8, 0, 0, 0, 0, 10, 0];
        bad_w.extend_from_slice(
            format!(
                "1 0 obj\n<< /Type /XRef /Size 1 /W [1 5 1] /Length {} >>\nstream\n",
                bw_row.len()
            )
            .as_bytes(),
        );
        bad_w.extend_from_slice(&bw_row);
        bad_w.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{bw_off}\n%%EOF\n").as_bytes(),
        );
        assert_eq!(
            verify_xref_prev_chain(&bad_w, Limits::attachment()).unwrap(),
            XrefChainOutcome::Incomplete
        );
    }

    #[test]
    fn round9_nesting_budget_fallback_and_aggregate_caps() {
        // 1. Dictionary and array nesting beyond `limits.max_depth` must fail closed with
        //    `BudgetExceeded` (never silently return `Ok(None)` and skip candidate inspection).
        let mut depth_lim = Limits::attachment();
        depth_lim.max_depth = 16;

        let mut deep_dict = b"%PDF-1.7\n1 0 obj\n".to_vec();
        for _ in 0..20 {
            deep_dict.extend_from_slice(b"<< /A ");
        }
        deep_dict.extend_from_slice(b"1");
        for _ in 0..20 {
            deep_dict.extend_from_slice(b" >>");
        }
        deep_dict.extend_from_slice(b"\nendobj\n");
        assert!(matches!(
            verify_xref_prev_chain(&deep_dict, depth_lim),
            Err(Error::BudgetExceeded(_))
        ));

        let mut deep_arr = b"%PDF-1.7\n1 0 obj\n<< /A ".to_vec();
        deep_arr.extend_from_slice(&[b'['; 20]);
        deep_arr.extend_from_slice(&[b']'; 20]);
        deep_arr.extend_from_slice(b" >>\nendobj\n");
        assert!(matches!(
            verify_xref_prev_chain(&deep_arr, depth_lim),
            Err(Error::BudgetExceeded(_))
        ));

        // 2. Overlapping comment traversal from repeated `1 0 obj % ` on one line must charge
        //    against the shared pre-open scan budget and reject instead of scanning quadratically.
        let mut overlap = b"%PDF-1.7\n".to_vec();
        for _ in 0..3000 {
            overlap.extend_from_slice(b"1 0 obj % ");
        }
        overlap.push(b'\n');
        assert!(matches!(
            verify_xref_prev_chain(&overlap, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // 3. Indirect `/Length 9 0 R` where `parse_proper` passes the expansion-ratio limit via
        //    trailing padding AFTER an embedded `endstream`, while Hayro's repair `parse_fallback`
        //    slice (stopping at the embedded `endstream`) exceeds `max_stream_expansion_ratio`.
        let fb_bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![0u8; 200 * 1024], 6);
        let mut padded_body = fb_bomb.clone();
        padded_body.extend_from_slice(b"\nendstream\n");
        padded_body.extend_from_slice(&vec![b'A'; 4096]);
        let mut fb_pdf = b"%PDF-1.7\n".to_vec();
        let fb_stm = fb_pdf.len();
        fb_pdf.extend_from_slice(
            b"5 0 obj\n<< /Type /ObjStm /N 1 /First 0 /Filter /FlateDecode /Length 9 0 R >>\nstream\n",
        );
        fb_pdf.extend_from_slice(&padded_body);
        fb_pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let fb_len_off = fb_pdf.len();
        fb_pdf.extend_from_slice(format!("9 0 obj\n{}\nendobj\n", padded_body.len()).as_bytes());
        let fb_xref = fb_pdf.len();
        fb_pdf.extend_from_slice(
            format!(
                "xref\n5 1\n{fb_stm:010} 00000 n \n9 1\n{fb_len_off:010} 00000 n \n\
                 trailer\n<< /Size 10 >>\nstartxref\n{fb_xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&fb_pdf, Limits::attachment()),
            Err(Error::BudgetExceeded(_))
        ));

        // 4. Document-wide aggregate caps across multiple `/Prev` XRef sections AND across
        //    distinct scanned indirect objects in Pass 1a.
        let mut tight = Limits::attachment();
        tight.max_objects = 10; // max_entries = 4106
        let mut multi_xref = b"%PDF-1.7\n".to_vec();
        let sec1 = multi_xref.len();
        multi_xref.extend_from_slice(b"xref\n0 2500\n");
        for _ in 0..2500 {
            multi_xref.extend_from_slice(b"0000000000 65535 f \n");
        }
        multi_xref.extend_from_slice(b"trailer\n<< /Size 2500 >>\n");
        let sec2 = multi_xref.len();
        multi_xref.extend_from_slice(b"xref\n2500 2500\n");
        for _ in 0..2500 {
            multi_xref.extend_from_slice(b"0000000000 65535 f \n");
        }
        multi_xref.extend_from_slice(
            format!("trailer\n<< /Size 5000 /Prev {sec1} >>\nstartxref\n{sec2}\n%%EOF\n")
                .as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&multi_xref, tight),
            Err(Error::BudgetExceeded(_))
        ));

        let mut many_objs = b"%PDF-1.7\n".to_vec();
        for i in 1u32..=4200 {
            many_objs.extend_from_slice(format!("{i} 0 obj 0 endobj\n").as_bytes());
        }
        assert!(matches!(
            verify_xref_prev_chain(&many_objs, tight),
            Err(Error::BudgetExceeded(_))
        ));
    }

    #[test]
    fn round10_standalone_array_depth_and_streaming_index_subsection_cap() {
        // 1. Standalone indirect array object exceeding `limits.max_depth` (not inside any dict)
        //    must fail closed with `BudgetExceeded`, while exact `max_depth` (16) passes cleanly.
        let mut depth_lim = Limits::attachment();
        depth_lim.max_depth = 16;

        let mut standalone_arr = b"%PDF-1.7\n1 0 obj\n".to_vec();
        standalone_arr.extend_from_slice(&[b'['; 17]);
        standalone_arr.extend_from_slice(&[b']'; 17]);
        standalone_arr.extend_from_slice(b"\nendobj\n");
        assert!(matches!(
            verify_xref_prev_chain(&standalone_arr, depth_lim),
            Err(Error::BudgetExceeded(_))
        ));

        let mut exact_arr = b"%PDF-1.7\n1 0 obj\n".to_vec();
        exact_arr.extend_from_slice(&[b'['; 16]);
        exact_arr.extend_from_slice(&[b']'; 16]);
        exact_arr.extend_from_slice(b"\nendobj\n");
        assert!(verify_xref_prev_chain(&exact_arr, depth_lim).is_ok());

        // 2. XRef `/Index` containing > `max_entries` zero-count subsection pairs `[0 0 0 0 ...]`
        //    must stream without intermediate Vec allocation and hit the subsection count budget.
        let mut tight = Limits::attachment();
        tight.max_objects = 10; // max_entries = 4106
        let mut many_idx = b"%PDF-1.7\n".to_vec();
        let xoff = many_idx.len();
        many_idx.extend_from_slice(b"1 0 obj\n<< /Type /XRef /Size 1 /W [1 1 0] /Index [");
        for _ in 0..4200 {
            many_idx.extend_from_slice(b"0 0 ");
        }
        many_idx.extend_from_slice(b"] /Length 0 >>\nstream\n\nendstream\nendobj\n");
        many_idx.extend_from_slice(format!("startxref\n{xoff}\n%%EOF\n").as_bytes());
        assert!(matches!(
            verify_xref_prev_chain(&many_idx, tight),
            Err(Error::BudgetExceeded(_))
        ));
    }

    #[test]
    fn round11_binary_stream_repair_parity_and_objstm_member_depth() {
        use crate::Document;
        use pdf_writer::{Name as WName, Pdf as WPdf, Rect as WRect, Ref as WRef};

        let mut depth_lim = Limits::attachment();
        depth_lim.max_depth = 16;

        // 1. Valid uncompressed binary image stream whose raw pixel bytes contain whitespace-
        //    delimited `[` runs AND whitespace-separated `<<[[[...70...]]]>>` tokens (forcing
        //    Pass 3 to land directly on `<<`) must open cleanly without false positives.
        let mut pixels = b" ".to_vec();
        pixels.extend_from_slice(&[b'['; 128]);
        pixels.extend_from_slice(b" <<");
        pixels.extend_from_slice(&[b'['; 70]);
        pixels.extend_from_slice(&[b']'; 70]);
        pixels.extend_from_slice(b">> ");
        let mut img_pdf = WPdf::new();
        img_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        img_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = img_pdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
        }
        img_pdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut im = img_pdf.stream(WRef::new(5), &pixels);
            im.pair(WName(b"Type"), WName(b"XObject"));
            im.pair(WName(b"Subtype"), WName(b"Image"));
            im.pair(WName(b"Width"), pixels.len() as i32);
            im.pair(WName(b"Height"), 1i32);
            im.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
            im.pair(WName(b"BitsPerComponent"), 8i32);
        }
        let img_bytes = img_pdf.finish();
        assert!(
            Document::open(img_bytes, depth_lim).is_ok(),
            "valid uncompressed binary image containing spaced `[` and `<<[[[` bytes must not false-positive"
        );

        // 2. Pass 3 repair parity:
        //    (a) An unlinked `[` token preceding a repair-only ObjStm bomb must NOT jump past it.
        //    (b) A repair-only dict starting with a non-Name token (`<< 123 /Type /ObjStm ... >>`,
        //        accepted by Hayro's `dict.rs:318-325`) must ALSO be caught!
        let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&vec![0u8; 200 * 1024], 6);
        for prefix in [
            "5 0 obj 123 endobj\n[ << /Type /ObjStm",
            "5 0 obj 123 endobj\n<< 123 /Type /ObjStm",
        ] {
            let mut repair_cand = format!(
                "%PDF-1.7\n{prefix} /N 1 /First 0 /Filter /FlateDecode /Length {} >>\nstream\n",
                bomb.len()
            )
            .into_bytes();
            repair_cand.extend_from_slice(&bomb);
            repair_cand.extend_from_slice(b"\nendstream ]\n");
            assert!(
                matches!(
                    verify_xref_prev_chain(&repair_cand, Limits::attachment()),
                    Err(Error::BudgetExceeded(_))
                ),
                "Pass 3 repair candidate `{prefix}` must be caught"
            );
        }

        // 3. Compressed `/ObjStm` members enforce `limits.max_depth` independently per bounded
        //    member range: 17-deep fails closed, exact 16-deep succeeds (`Ok`), and an unclosed
        //    literal string `(` in Member 1 cannot mask a 17-deep array in Member 2.
        for (nest, expect_err) in [(17usize, true), (16usize, false)] {
            let mut member = b"10 0 ".to_vec();
            let first = member.len();
            member.extend(std::iter::repeat_n(b'[', nest));
            member.extend(std::iter::repeat_n(b']', nest));
            let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&member, 6);
            let mut ostm_pdf = b"%PDF-1.7\n".to_vec();
            ostm_pdf.extend_from_slice(
                format!(
                    "5 0 obj\n<< /Type /ObjStm /N 1 /First {first} /Filter /FlateDecode /Length {} >>\nstream\n",
                    compressed.len()
                )
                .as_bytes(),
            );
            ostm_pdf.extend_from_slice(&compressed);
            ostm_pdf.extend_from_slice(b"\nendstream\nendobj\n");
            let res = verify_xref_prev_chain(&ostm_pdf, depth_lim);
            if expect_err {
                assert!(
                    matches!(res, Err(Error::BudgetExceeded(_))),
                    "compressed ObjStm member nesting {nest} > max_depth=16 must fail: {res:?}"
                );
            } else {
                assert!(
                    res.is_ok(),
                    "compressed ObjStm member nesting {nest} == max_depth=16 must succeed: {res:?}"
                );
            }
        }

        // Member 1 = unclosed `(`, Member 2 = 17-deep `[[...]]` at relative offset 2.
        let mut two_members = b"10 0 11 2 ".to_vec();
        let first_two = two_members.len();
        two_members.extend_from_slice(b"( ");
        two_members.extend(std::iter::repeat_n(b'[', 17));
        two_members.extend(std::iter::repeat_n(b']', 17));
        let comp_two = miniz_oxide::deflate::compress_to_vec_zlib(&two_members, 6);
        let mut mask_pdf = b"%PDF-1.7\n".to_vec();
        mask_pdf.extend_from_slice(
            format!(
                "5 0 obj\n<< /Type /ObjStm /N 2 /First {first_two} /Filter /FlateDecode /Length {} >>\nstream\n",
                comp_two.len()
            )
            .as_bytes(),
        );
        mask_pdf.extend_from_slice(&comp_two);
        mask_pdf.extend_from_slice(b"\nendstream\nendobj\n");
        assert!(matches!(
            verify_xref_prev_chain(&mask_pdf, depth_lim),
            Err(Error::BudgetExceeded(_))
        ));
    }

    #[test]
    fn round13_indirect_objstm_meta_xref_dedup_and_repeated_raster_tokens() {
        use crate::Document;
        use pdf_writer::{Name as WName, Pdf as WPdf, Rect as WRect, Ref as WRef};

        let mut depth_lim = Limits::attachment();
        depth_lim.max_depth = 16;

        // 1. Indirect `/N` and `/First` on `/ObjStm` still preserve per-member isolation
        //    (Member 1 = unclosed `(`, Member 2 = 17-deep `[[...]]`) AND fail closed when
        //    indirect `/N` cannot be resolved.
        let mut two_members = b"10 0 11 2 ".to_vec();
        let first_two = two_members.len();
        two_members.extend_from_slice(b"( ");
        two_members.extend(std::iter::repeat_n(b'[', 17));
        two_members.extend(std::iter::repeat_n(b']', 17));
        let comp_two = miniz_oxide::deflate::compress_to_vec_zlib(&two_members, 6);

        let mut ind_meta = b"%PDF-1.7\n".to_vec();
        ind_meta.extend_from_slice(
            format!(
                "5 0 obj\n<< /Type /ObjStm /N 20 0 R /First 21 0 R /Filter /FlateDecode /Length {} >>\nstream\n",
                comp_two.len()
            )
            .as_bytes(),
        );
        ind_meta.extend_from_slice(&comp_two);
        ind_meta.extend_from_slice(
            format!("\nendstream\nendobj\n20 0 obj\n2\nendobj\n21 0 obj\n{first_two}\nendobj\n")
                .as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&ind_meta, depth_lim),
            Err(Error::BudgetExceeded(_))
        ));

        let mut unres_meta = b"%PDF-1.7\n".to_vec();
        unres_meta.extend_from_slice(
            format!(
                "5 0 obj\n<< /Type /ObjStm /N 99 0 R /First 5 /Filter /FlateDecode /Length {} >>\nstream\n",
                comp_two.len()
            )
            .as_bytes(),
        );
        unres_meta.extend_from_slice(&comp_two);
        unres_meta.extend_from_slice(b"\nendstream\nendobj\n");
        assert!(matches!(
            verify_xref_prev_chain(&unres_meta, depth_lim),
            Err(Error::BudgetExceeded(_))
        ));

        // 2. XRef `/Prev` pointing directly at an `/ObjStm` (decoded during `walk_xref_chain`
        //    and recorded in `checked_bodies`) must NOT suppress Pass 4 member-nesting validation.
        let mut prev_objstm = b"%PDF-1.7\n".to_vec();
        let ostm_off = prev_objstm.len();
        prev_objstm.extend_from_slice(
            format!(
                "5 0 obj\n<< /Type /ObjStm /N 2 /First {first_two} /Filter /FlateDecode /Length {} >>\nstream\n",
                comp_two.len()
            )
            .as_bytes(),
        );
        prev_objstm.extend_from_slice(&comp_two);
        prev_objstm.extend_from_slice(b"\nendstream\nendobj\n");
        let xoff = prev_objstm.len();
        prev_objstm.extend_from_slice(
            format!(
                "xref\n5 1\n{ostm_off:010} 00000 n \n\
                 trailer\n<< /Size 6 /Prev {ostm_off} >>\nstartxref\n{xoff}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert!(matches!(
            verify_xref_prev_chain(&prev_objstm, depth_lim),
            Err(Error::BudgetExceeded(_))
        ));

        // 3. Valid uncompressed binary raster image containing repeated incomplete `" << "`,
        //    `" << < "` (terminated by `>`), `" << % "` (terminated by `\n`), 3000 consecutive
        //    unclosed `" << "` tokens (exceeding MAX_PASS3_TEMP_STACK = 2048), AND multi-cycle
        //    balanced (10,000 = ~5 overflow cycles) & unclosed (10,000 before a trailing `)` +
        //    5,000 after the last `)`) nested `" << ( "` runs must open cleanly in O(N) with
        //    bounded temporary stacks and zero false positives.
        let mut raster = Vec::with_capacity(288 * 1024);
        for _ in 0..3000 {
            raster.extend_from_slice(b" << ");
        }
        for _ in 0..500 {
            raster.extend_from_slice(b" << < ");
        }
        raster.extend_from_slice(&[0x7F; 8 * 1024]);
        raster.extend_from_slice(b"> ");
        for _ in 0..500 {
            raster.extend_from_slice(b" << % ");
        }
        raster.extend_from_slice(&[0x7F; 8 * 1024]);
        raster.extend_from_slice(b"\n ");
        for _ in 0..10_000 {
            raster.extend_from_slice(b" << ( ");
        }
        raster.extend_from_slice(&[0x7F; 8 * 1024]);
        raster.extend_from_slice(&[b')'; 10_000]);
        for _ in 0..10_000 {
            raster.extend_from_slice(b" << ( ");
        }
        raster.extend_from_slice(b") ");
        for _ in 0..5_000 {
            raster.extend_from_slice(b" << ( ");
        }
        raster.resize(288 * 1024, 0x7F);
        let mut rpdf = WPdf::new();
        rpdf.catalog(WRef::new(1)).pages(WRef::new(2));
        rpdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = rpdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
        }
        rpdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut im = rpdf.stream(WRef::new(5), &raster);
            im.pair(WName(b"Type"), WName(b"XObject"));
            im.pair(WName(b"Subtype"), WName(b"Image"));
            im.pair(WName(b"Width"), 256i32);
            im.pair(WName(b"Height"), (raster.len() / 256) as i32);
            im.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
            im.pair(WName(b"BitsPerComponent"), 8i32);
        }
        assert!(
            Document::open(rpdf.finish(), depth_lim).is_ok(),
            "valid uncompressed raster with repeated incomplete `<<`, `<< <`, `<< %`, `<< (` tokens must open cleanly"
        );

        // 3b. Mixed unclosed-outer wrapping deeply balanced inner runs (1 unclosed outer +
        //     10,000 balanced inner, AND 5,000 unclosed outer + 10,000 balanced inner):
        //     initial outer scan caches only the innermost 2,048 matched pairs; subsequent scans
        //     must still construct `BalancedParenCursor` across proven balanced inner shortcuts
        //     so total scanning stays strictly linear and never trips `parse_budget`.
        let mut mixed_raster = Vec::with_capacity(256 * 1024);
        mixed_raster.extend_from_slice(b" << ( ");
        for _ in 0..10_000 {
            mixed_raster.extend_from_slice(b" << ( ");
        }
        mixed_raster.extend_from_slice(&[0x7F; 8 * 1024]);
        mixed_raster.extend_from_slice(&[b')'; 10_000]);
        for _ in 0..5_000 {
            mixed_raster.extend_from_slice(b" << ( ");
        }
        for _ in 0..10_000 {
            mixed_raster.extend_from_slice(b" << ( ");
        }
        mixed_raster.extend_from_slice(&[0x7F; 8 * 1024]);
        mixed_raster.extend_from_slice(&[b')'; 10_000]);
        mixed_raster.resize(256 * 1024, 0x7F);
        let mut mpdf = WPdf::new();
        mpdf.catalog(WRef::new(1)).pages(WRef::new(2));
        mpdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = mpdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
        }
        mpdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut im = mpdf.stream(WRef::new(5), &mixed_raster);
            im.pair(WName(b"Type"), WName(b"XObject"));
            im.pair(WName(b"Subtype"), WName(b"Image"));
            im.pair(WName(b"Width"), 256i32);
            im.pair(WName(b"Height"), (mixed_raster.len() / 256) as i32);
            im.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
            im.pair(WName(b"BitsPerComponent"), 8i32);
        }
        assert!(
            Document::open(mpdf.finish(), depth_lim).is_ok(),
            "valid uncompressed raster with mixed unclosed-outer + deeply balanced inner `<< (` runs must open cleanly"
        );

        // 3c. Separated unclosed prefixes (`3,000x " << ( () "`) followed by a deep temporary
        //     `3,000x "(" + 3,000x ")"` spike (which would evict and empty a 2,048-entry ring
        //     stack!) plus a 64 KiB tail and a trailing `)` (forcing every uncached probe to
        //     scan the 64 KiB tail -> ~390 MB >> 1.31 MB 8x budget without the O(N) unclosed
        //     bitmap). Also verify directly that `scan_dict_span_pass3` stays strictly linear
        //     (<= 4x input size) across all probes in both mixed and separated-unclosed payloads!
        let mut sep_raster = Vec::with_capacity(160 * 1024);
        for _ in 0..3_000 {
            sep_raster.extend_from_slice(b" << ( () ");
        }
        sep_raster.extend_from_slice(&[b'('; 3_000]);
        sep_raster.extend_from_slice(&[b')'; 3_000]);
        sep_raster.extend_from_slice(&[0x7F; 64 * 1024]);
        sep_raster.extend_from_slice(b") ");
        sep_raster.resize(160 * 1024, 0x7F);
        let mut spdf = WPdf::new();
        spdf.catalog(WRef::new(1)).pages(WRef::new(2));
        spdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut p = spdf.page(WRef::new(3));
            p.media_box(WRect::new(0.0, 0.0, 100.0, 100.0));
            p.parent(WRef::new(2));
            p.contents(WRef::new(4));
            p.resources().x_objects().pair(WName(b"Im"), WRef::new(5));
        }
        spdf.stream(WRef::new(4), b"/Im Do");
        {
            let mut im = spdf.stream(WRef::new(5), &sep_raster);
            im.pair(WName(b"Type"), WName(b"XObject"));
            im.pair(WName(b"Subtype"), WName(b"Image"));
            im.pair(WName(b"Width"), 256i32);
            im.pair(WName(b"Height"), (sep_raster.len() / 256) as i32);
            im.pair(WName(b"ColorSpace"), WName(b"DeviceGray"));
            im.pair(WName(b"BitsPerComponent"), 8i32);
        }
        let spdf_bytes = spdf.finish();
        assert!(
            Document::open(spdf_bytes.clone(), depth_lim).is_ok(),
            "separated unclosed prefixes with deep temporary spike + 64 KiB tail must open cleanly in O(N)"
        );

        // Directly verify strict linear accounting (`<= 5x raw_bytes.len()`) on `scan_dict_span_pass3`
        // across every `<<` probe in ALL five adversarial raster payloads (distinguishing from the
        // `>= 6.8x` multi-sweep rescanning on separated balanced runs and quadratic escaped runs):
        // - separated-unclosed-spike (`3k " << ( () "` + 3k spike + 64 KiB + `)`)
        // - mixed-25k-balanced (unclosed outer wrapping 25k balanced inner)
        // - separated-25k-balanced (`25k " << ( () "` + 8 KiB + 25k `)`)
        // - comment-inverted-paren-order (`<< %` skips earlier probes so a later `paren_start`
        //   builds the bitmap first, then earlier probes run inside the comment)
        // - escaped-unclosed-5k (`5k " << \( "` + 64 KiB + `\)` — repeated escaped prefixes)
        for (label, payload) in [
            ("separated-unclosed-spike", spdf_bytes),
            ("mixed-25k-balanced", {
                let mut buf = Vec::with_capacity(200 * 1024);
                buf.extend_from_slice(b" << ( ");
                for _ in 0..25_000 {
                    buf.extend_from_slice(b" << ( ");
                }
                buf.extend_from_slice(&[0x7F; 8 * 1024]);
                buf.extend_from_slice(&[b')'; 25_000]);
                buf.extend_from_slice(b" >> ");
                buf
            }),
            ("separated-25k-balanced", {
                let mut buf = Vec::with_capacity(280 * 1024);
                for _ in 0..25_000 {
                    buf.extend_from_slice(b" << ( () ");
                }
                buf.extend_from_slice(&[0x7F; 8 * 1024]);
                buf.extend_from_slice(&[b')'; 25_000]);
                buf.extend_from_slice(b" >> ");
                buf
            }),
            ("comment-inverted-paren-order", {
                let mut buf = Vec::with_capacity(200 * 1024);
                // First `<< %` skips over 2,500 earlier separated unclosed probes on the comment
                // line, then hits the post-newline 2,500 separated unclosed probes + spike first,
                // allocating the file-relative bitmap before the comment-internal probes run!
                buf.extend_from_slice(b" << % ");
                for _ in 0..2_500 {
                    buf.extend_from_slice(b" << ( () ");
                }
                buf.extend_from_slice(b"\n ");
                for _ in 0..2_500 {
                    buf.extend_from_slice(b" << ( () ");
                }
                buf.extend_from_slice(&[b'('; 3_000]);
                buf.extend_from_slice(&[b')'; 3_000]);
                buf.extend_from_slice(&[0x7F; 64 * 1024]);
                buf.extend_from_slice(b") >> ");
                buf
            }),
            ("escaped-unclosed-5k", {
                let mut buf = Vec::with_capacity(110 * 1024);
                for _ in 0..5_000 {
                    buf.extend_from_slice(b" << \\( ");
                }
                buf.extend_from_slice(&[0x7F; 64 * 1024]);
                buf.extend_from_slice(b" \\) >> ");
                buf
            }),
            ("outer-cursor-with-nested-10k-spike", {
                let mut buf = Vec::with_capacity(220 * 1024);
                for _ in 0..5_000 {
                    buf.extend_from_slice(b" << ( ");
                }
                for _ in 0..10_000 {
                    buf.extend_from_slice(b" << ( () ");
                }
                buf.extend_from_slice(&[0x7F; 8 * 1024]);
                buf.extend_from_slice(&[b')'; 10_000]);
                for _ in 0..5_000 {
                    buf.extend_from_slice(b" << ( ");
                }
                buf.extend_from_slice(&[0x7F; 8 * 1024]);
                buf.extend_from_slice(&[b')'; 10_000]);
                buf.extend_from_slice(b" >> ");
                buf
            }),
            ("nested-6-level-spikes", {
                // 6 truly nested levels of 4,400-deep balanced spikes (2,200 parent opens before
                // each child spike + 2,200 parent opens after each child spike closes): defeats
                // per-level cursor rescanning (`6 * 2x = 12x > 8x`), while `ParenMinTree` resolves
                // all 6 levels with a single file-wide index within `<= 5x` budget!
                fn push_nested_spike(buf: &mut Vec<u8>, depth: usize) {
                    for _ in 0..2_200 {
                        buf.extend_from_slice(b" << ( ");
                    }
                    if depth > 1 {
                        push_nested_spike(buf, depth - 1);
                    } else {
                        buf.extend_from_slice(&[0x7F; 4 * 1024]);
                    }
                    for _ in 0..2_200 {
                        buf.extend_from_slice(b" << ( ");
                    }
                    buf.extend_from_slice(&[b')'; 4_400]);
                    buf.extend_from_slice(b" >> ");
                }
                let mut buf = Vec::with_capacity(200 * 1024);
                push_nested_spike(&mut buf, 6);
                buf
            }),
            ("comment-inverted-escaped-unclosed", {
                // First `<< %` skips 5,000 escaped `<< \(` probes on the comment line and caches
                // the post-newline unclosed `(` in `unclosed_parens`. Subsequent escaped probes
                // hit that cached unclosed open and MUST promote to `ParenMinTree` instead of
                // rescanning overlapping escaped prefixes!
                let mut buf = Vec::with_capacity(110 * 1024);
                buf.extend_from_slice(b" << % ");
                for _ in 0..5_000 {
                    buf.extend_from_slice(b" << \\( ");
                }
                buf.extend_from_slice(&[0x7F; 64 * 1024]);
                buf.extend_from_slice(b"\n ( \\) >> ");
                buf
            }),
            ("same-block-escaped-12x", {
                // Activate `ParenMinTree` via a 2,500-deep balanced header, then pack 500 blocks
                // of 12 escaped `<<\(` openings sharing a single `)` inside each 64-byte block
                // (`12 * 5 = 60` bytes + `) >>` = 64 bytes/block): O(1) `same_block_close` lookup
                // stays well under `<= 5x` instead of scanning `342` steps per 64-byte block!
                let mut buf = Vec::with_capacity(64 * 1024);
                for _ in 0..2_500 {
                    buf.extend_from_slice(b" << ( ");
                }
                buf.extend_from_slice(&[b')'; 2_500]);
                buf.extend_from_slice(b" >> ");
                while !buf.len().is_multiple_of(64) {
                    buf.push(b' ');
                }
                for _ in 0..500 {
                    for _ in 0..12 {
                        buf.extend_from_slice(b" <<\\(");
                    }
                    buf.extend_from_slice(b") >>");
                }
                buf
            }),
        ] {
            let initial_budget = payload.len() * 5;
            let mut budget = initial_budget;
            let mut cache = Pass3DictCache::new(&payload, depth_lim.max_objects);
            let mut sampled: Vec<(usize, Option<(usize, bool)>)> = Vec::new();
            let mut probe_idx = 0usize;
            for idx in 0..payload.len().saturating_sub(1) {
                if &payload[idx..idx + 2] == b"<<" {
                    let res = scan_dict_span_pass3(
                        &payload,
                        idx,
                        depth_lim.max_depth,
                        &mut budget,
                        &mut cache,
                    )
                    .unwrap_or_else(|e| {
                        panic!(
                            "{label} exceeded strict 5x linear parse_budget at offset {idx}: {e}"
                        )
                    });
                    if probe_idx < 3 || probe_idx.is_multiple_of(2047) {
                        sampled.push((idx, res));
                    }
                    probe_idx += 1;
                }
            }
            let used = initial_budget - budget;
            assert!(
                used <= payload.len() * 5,
                "{label} used {used} bytes (> 5x {} = {})",
                payload.len(),
                payload.len() * 5
            );
            // Assert cached Pass 3 spans match fresh single-probe scans verbatim!
            for (idx, cached_res) in sampled {
                let mut fresh_budget = payload.len() * 8;
                let mut fresh_cache = Pass3DictCache::new(&payload, depth_lim.max_objects);
                let fresh_res = scan_dict_span_pass3(
                    &payload,
                    idx,
                    depth_lim.max_depth,
                    &mut fresh_budget,
                    &mut fresh_cache,
                )
                .unwrap();
                assert_eq!(
                    cached_res, fresh_res,
                    "{label}: cached span diverged from fresh scan at offset {idx}"
                );
            }
        }

        // 3d. Exact parent-child-parent trace (2,049 parent opens + 2,049 child opens +
        //     2,051 remaining parent opens, with distinct `>>` markers after child and parent
        //     closes): cached `Pass3DictCache` must agree with fresh uncached scans at every
        //     boundary (including post-child parent opens and child opens).
        let mut pcp = Vec::with_capacity(64 * 1024);
        for _ in 0..2_049 {
            pcp.extend_from_slice(b" << ( ");
        }
        let child_start = pcp.len();
        for _ in 0..2_049 {
            pcp.extend_from_slice(b" << ( ");
        }
        pcp.extend_from_slice(&[b')'; 2_049]);
        pcp.extend_from_slice(b" >> ");
        let post_child_parent_start = pcp.len();
        for _ in 0..2_051 {
            pcp.extend_from_slice(b" << ( ");
        }
        pcp.extend_from_slice(&[b')'; 4_100]);
        pcp.extend_from_slice(b" >> ");
        let mut pcp_budget = pcp.len() * 5;
        let mut pcp_cache = Pass3DictCache::new(&pcp, depth_lim.max_objects);
        let mut pcp_results = HashMap::new();
        for idx in 0..pcp.len().saturating_sub(1) {
            if &pcp[idx..idx + 2] == b"<<" {
                let res = scan_dict_span_pass3(
                    &pcp,
                    idx,
                    depth_lim.max_depth,
                    &mut pcp_budget,
                    &mut pcp_cache,
                )
                .expect("parent-child-parent trace must stay within 5x budget");
                pcp_results.insert(idx, res);
            }
        }
        for check_idx in [
            1usize,
            child_start + 1,
            post_child_parent_start + 1,
            post_child_parent_start + 1 + 6 * 2_050,
        ] {
            let mut fresh_budget = pcp.len() * 8;
            let mut fresh_cache = Pass3DictCache::new(&pcp, depth_lim.max_objects);
            let fresh = scan_dict_span_pass3(
                &pcp,
                check_idx,
                depth_lim.max_depth,
                &mut fresh_budget,
                &mut fresh_cache,
            )
            .unwrap();
            assert_eq!(
                pcp_results.get(&check_idx).copied(),
                Some(fresh),
                "parent-child-parent cached result diverged from fresh scan at {check_idx}"
            );
        }
    }
}
