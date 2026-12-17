// SPDX-License-Identifier: MPL-2.0
//! Security inspection, active-content neutralization reporting, and untrusted link classification.

use crate::limits::Limits;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, String as PdfString};
use hayro_syntax::reader::ReaderExt;
use hayro_syntax::xref::XRef;
use hayro_syntax::Pdf;
use std::collections::HashSet;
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
        return decode_utf8_prefix(&bounded[3..]);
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
    // Walk back up to 3 trailing continuation bytes if truncation split a multi-byte scalar.
    let mut end = bytes.len();
    for back in 1..=3.min(bytes.len()) {
        if std::str::from_utf8(&bytes[..end]).is_ok() {
            return &bytes[..end];
        }
        end = bytes.len() - back;
    }
    bytes
}

fn decode_utf8_prefix(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(e) => {
            let valid = &bytes[..e.valid_up_to()];
            String::from_utf8_lossy(valid).into_owned()
        }
    }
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

    // Parse encryption metadata strictly from the active trailer's `/Encrypt` entry.
    report.encryption = inspect_trailer_encryption(xref, raw_bytes);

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
    let mut total_stream_bytes = 0usize;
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
                if let Some(len) = dict.get::<i64>(b"Length").and_then(|n| usize::try_from(n).ok()) {
                    total_stream_bytes = total_stream_bytes.saturating_add(len);
                    if len > limits.max_stream_bytes
                        || total_stream_bytes > limits.max_total_decompressed_bytes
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
                    let iw = dict.get::<i64>(b"Width").unwrap_or(0).max(0) as u64;
                    let ih = dict.get::<i64>(b"Height").unwrap_or(0).max(0) as u64;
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

/// Locate the active trailer dictionary (from `startxref`) and inspect its `/Encrypt` entry
/// (either an indirect object reference or an inline dictionary).
fn inspect_trailer_encryption(xref: &XRef, raw_bytes: &[u8]) -> EncryptionInfo {
    let Some(trailer_slice) = find_active_trailer_dict_slice(raw_bytes) else {
        return EncryptionInfo::default();
    };
    let Some(enc_pos) = find_token(trailer_slice, b"/Encrypt") else {
        return EncryptionInfo::default();
    };
    let after = skip_pdf_ws(&trailer_slice[enc_pos + b"/Encrypt".len()..]);

    // Case 1: Indirect reference `N G R` -> resolve via `xref`.
    if let Some((obj_num, gen_num)) = parse_indirect_ref(after) {
        let id = ObjectIdentifier::new(obj_num, gen_num);
        if let Some(dict) = xref.get::<Dict<'_>>(id) {
            return parse_encrypt_dict(&dict);
        }
        return EncryptionInfo {
            encrypted: true,
            ..Default::default()
        };
    }

    // Case 2: Direct inline dictionary `<< ... >>`.
    if after.starts_with(b"<<") {
        let mut r = hayro_syntax::reader::Reader::new(after);
        let ctx = hayro_syntax::reader::ReaderContext::dummy();
        if let Some(dict) = r.read_with_context::<Dict<'_>>(&ctx) {
            return parse_encrypt_dict(&dict);
        }
        return EncryptionInfo {
            encrypted: true,
            ..Default::default()
        };
    }

    EncryptionInfo::default()
}

/// Find the byte slice of the active trailer dictionary (traditional `trailer <<...>>` or xref stream dict).
pub(crate) fn find_active_trailer_dict_slice(raw_bytes: &[u8]) -> Option<&[u8]> {
    let tail_start = raw_bytes.len().saturating_sub(2048);
    let tail = &raw_bytes[tail_start..];
    let sx_rel = rfind_token(tail, b"startxref")?;
    let sx_offset = parse_first_usize(skip_pdf_ws(&tail[sx_rel + b"startxref".len()..]))?;
    if sx_offset >= raw_bytes.len() {
        return None;
    }
    let at_xref = &raw_bytes[sx_offset..];
    // Traditional xref table: look for `trailer` after `sx_offset` (within 1 MiB or EOF).
    let scan_end = at_xref.len().min(1024 * 1024);
    let window = &at_xref[..scan_end];
    if let Some(tr_pos) = find_token(window, b"trailer") {
        let after = skip_pdf_ws(&window[tr_pos + b"trailer".len()..]);
        if after.starts_with(b"<<") {
            return extract_balanced_dict(after);
        }
    }
    // Cross-reference stream object (`N G obj << ... >> stream`): find first `<<`.
    let head = &at_xref[..at_xref.len().min(4096)];
    if let Some(dict_pos) = find_token(head, b"<<") {
        return extract_balanced_dict(&head[dict_pos..]);
    }
    None
}

/// Walk the actual xref `/Prev` chain starting from `startxref`, bounded by `max_depth`.
/// Returns `Ok(depth)` or `Err(depth)` if the chain exceeds `max_depth`.
pub(crate) fn verify_xref_prev_chain(raw_bytes: &[u8], max_depth: usize) -> std::result::Result<usize, usize> {
    let tail_start = raw_bytes.len().saturating_sub(2048);
    let tail = &raw_bytes[tail_start..];
    let Some(sx_rel) = rfind_token(tail, b"startxref") else {
        return Ok(0);
    };
    let Some(mut offset) = parse_first_usize(skip_pdf_ws(&tail[sx_rel + b"startxref".len()..])) else {
        return Ok(0);
    };
    let mut visited = HashSet::new();
    let mut depth = 0usize;

    while offset < raw_bytes.len() && visited.insert(offset) {
        let at = &raw_bytes[offset..];
        let dict_slice = if let Some(tr_pos) = find_token(&at[..at.len().min(256 * 1024)], b"trailer") {
            let after = skip_pdf_ws(&at[tr_pos + b"trailer".len()..]);
            extract_balanced_dict(after)
        } else if let Some(d_pos) = find_token(&at[..at.len().min(4096)], b"<<") {
            extract_balanced_dict(&at[d_pos..])
        } else {
            None
        };
        let Some(dict) = dict_slice else {
            break;
        };
        let Some(prev_pos) = find_token(dict, b"/Prev") else {
            break;
        };
        let Some(next_off) = parse_first_usize(skip_pdf_ws(&dict[prev_pos + b"/Prev".len()..])) else {
            break;
        };
        depth += 1;
        if depth > max_depth {
            return Err(depth);
        }
        offset = next_off;
    }
    Ok(depth)
}

fn extract_balanced_dict(slice: &[u8]) -> Option<&[u8]> {
    if !slice.starts_with(b"<<") {
        return None;
    }
    let mut depth = 0usize;
    let mut i = 0usize;
    let limit = slice.len().min(64 * 1024);
    while i + 1 < limit {
        if slice[i] == b'<' && slice[i + 1] == b'<' {
            depth += 1;
            i += 2;
        } else if slice[i] == b'>' && slice[i + 1] == b'>' {
            depth = depth.saturating_sub(1);
            i += 2;
            if depth == 0 {
                return Some(&slice[..i]);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn find_token(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind_token(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn skip_pdf_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00) {
            s = &s[1..];
        } else {
            break;
        }
    }
    s
}

fn parse_first_usize(s: &[u8]) -> Option<usize> {
    let end = s.iter().take_while(|b| b.is_ascii_digit()).count();
    if end == 0 {
        return None;
    }
    std::str::from_utf8(&s[..end]).ok()?.parse::<usize>().ok()
}

fn parse_indirect_ref(s: &[u8]) -> Option<(u32, i32)> {
    let n_len = s.iter().take_while(|b| b.is_ascii_digit()).count();
    if n_len == 0 {
        return None;
    }
    let obj_num = std::str::from_utf8(&s[..n_len]).ok()?.parse::<u32>().ok()?;
    let rest = skip_pdf_ws(&s[n_len..]);
    let g_len = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if g_len == 0 {
        return None;
    }
    let gen_num = std::str::from_utf8(&rest[..g_len]).ok()?.parse::<i32>().ok()?;
    let rest2 = skip_pdf_ws(&rest[g_len..]);
    if rest2.first() == Some(&b'R') {
        Some((obj_num, gen_num))
    } else {
        None
    }
}

fn parse_encrypt_dict(dict: &Dict<'_>) -> EncryptionInfo {
    let version = dict.get::<i64>(b"V").and_then(|v| i32::try_from(v).ok());
    let revision = dict.get::<i64>(b"R").and_then(|r| i32::try_from(r).ok());
    let permissions = dict.get::<i64>(b"P").and_then(|p| i32::try_from(p).ok());
    let key_len = dict.get::<i64>(b"Length").unwrap_or(40);

    let resolve_cfm = |key: &[u8]| -> Option<String> {
        let name = dict
            .get::<Name<'_>>(key)
            .map(|n| n.as_str().to_string())
            .unwrap_or_else(|| "Identity".to_string());
        if name == "Identity" {
            return Some("Identity".to_string());
        }
        dict.get::<Dict<'_>>(b"CF")
            .and_then(|cf| cf.get::<Dict<'_>>(name.as_bytes()))
            .and_then(|entry| entry.get::<Name<'_>>(b"CFM"))
            .map(|n| n.as_str().to_string())
    };

    let stm_cfm = resolve_cfm(b"StmF");
    let str_cfm = resolve_cfm(b"StrF");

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
            let filters = [stm_cfm.as_deref(), str_cfm.as_deref()];
            let any_rc4 = filters.iter().any(|f| matches!(f, Some("V2")));
            let any_aes = filters.iter().any(|f| matches!(f, Some("AESV2")));
            if any_rc4 {
                ("RC4-128".to_string(), true)
            } else if any_aes {
                ("AES-128".to_string(), false)
            } else {
                ("Identity".to_string(), false)
            }
        }
        Some(5) => {
            // PDF 1.7 ExtensionLevel 3 V5/R5 had a known password-hash flaw fixed in R6 (ISO 32000-2).
            let legacy_r5 = revision == Some(5);
            ("AES-256".to_string(), legacy_r5)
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
