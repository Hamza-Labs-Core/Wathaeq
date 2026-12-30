// SPDX-License-Identifier: MPL-2.0
//! In-memory publication readers. Archive members are never filesystem paths.
use crate::{Error, Limits, Result};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use zip::{CompressionMethod, ZipArchive};

pub(crate) fn invalid() -> Error {
    Error::InvalidPdf("invalid or unsupported publication".into())
}
pub(crate) fn limit() -> Error {
    Error::BudgetExceeded("publication exceeds reading limits".into())
}

/// Deepest nesting of elements that is read.
const MAX_XML_DEPTH: usize = 256;

/// Bound the nesting of elements and the work of roxmltree's duplicate attribute and namespace checks
/// before it builds the tree. Leave XML grammar and name validation to it.
fn check_attributes(mut input: &str) -> Result<()> {
    let mut depth = 0usize;
    'tags: while let Some((_, mut tag)) = input.split_once('<') {
        for (prefix, end) in [("!--", "-->"), ("![CDATA[", "]]>"), ("?", "?>"), ("/", ">")] {
            if let Some(body) = tag.strip_prefix(prefix) {
                input = body.split_once(end).ok_or_else(invalid)?.1;
                if prefix == "/" {
                    depth = depth.saturating_sub(1);
                }
                continue 'tags;
            }
        }
        if tag.starts_with('!') {
            return Err(invalid());
        }
        let mut attributes = 0;
        let mut namespaces = 0;
        loop {
            let end = tag.find(['=', '>']).ok_or_else(invalid)?;
            if tag.as_bytes()[end] == b'>' {
                if !tag[..end].ends_with('/') {
                    depth += 1;
                    if depth > MAX_XML_DEPTH {
                        return Err(limit());
                    }
                }
                input = &tag[end + 1..];
                break;
            }
            // Before the first '=' the slice also contains the element name.
            let name = tag[..end]
                .split_ascii_whitespace()
                .next_back()
                .ok_or_else(invalid)?;
            attributes += 1;
            if name == "xmlns" || name.starts_with("xmlns:") {
                namespaces += 1;
            }
            if attributes > 4_096 || namespaces > 64 {
                return Err(limit());
            }
            let value = tag[end + 1..].trim_ascii_start();
            let Some(quote @ ('"' | '\'')) = value.chars().next() else {
                return Err(invalid());
            };
            tag = value[1..].split_once(quote).ok_or_else(invalid)?.1;
        }
    }
    Ok(())
}

pub(crate) fn xml(input: &str, nodes_limit: u32) -> Result<roxmltree::Document<'_>> {
    check_attributes(input)?;
    roxmltree::Document::parse_with_options(
        input,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit,
            ..Default::default()
        },
    )
    .map_err(|_| invalid())
}

pub(crate) fn traced<T>(
    format: &'static str,
    operation: &'static str,
    run: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _span = tracing::info_span!("document_format", format, operation).entered();
    let result = run();
    tracing::info!(
        format,
        operation,
        success = result.is_ok(),
        "document format operation finished"
    );
    result
}

/// Convert a non-PDF source before opening the editable session. Unrecognized
/// extensions still go through the regular PDF reader, including encrypted PDFs.
pub fn input_pdf(bytes: Vec<u8>, extension: &str, limits: Limits) -> Result<Vec<u8>> {
    if extension.eq_ignore_ascii_case("epub") {
        crate::epub::open_to_pdf(&bytes, limits)
    } else if extension.eq_ignore_ascii_case("cbz") {
        crate::cbz::open_to_pdf(&bytes, limits)
    } else if extension.eq_ignore_ascii_case("md") {
        crate::markdown::open_to_pdf(&bytes, limits)
    } else {
        Ok(bytes)
    }
}

pub(crate) const MAX_ENTRIES: usize = 8192;
pub(crate) const MAX_MEMBER: usize = 64 << 20;
pub(crate) const MAX_TOTAL: usize = 256 << 20;
pub(crate) type Files = BTreeMap<String, Vec<u8>>;

// Bound the central directory before the ZIP library allocates an index.
// The accepted book sizes fit the regular end-of-directory record. A ZIP64
// archive with real counts in that record is also readable.
fn check_directory(bytes: &[u8]) -> Result<()> {
    let tail = &bytes[bytes.len().saturating_sub(22 + u16::MAX as usize)..];
    let record = tail
        .windows(22)
        .enumerate()
        .rev()
        .find_map(|(offset, header)| {
            (header.starts_with(b"PK\x05\x06")
                && offset + 22 + usize::from(u16::from_le_bytes([header[20], header[21]]))
                    == tail.len())
            .then_some(header)
        })
        .ok_or_else(invalid)?;
    let entries = usize::from(u16::from_le_bytes([record[10], record[11]]));
    let size = u32::from_le_bytes([record[12], record[13], record[14], record[15]]);
    if entries > MAX_ENTRIES || size > 8 << 20 {
        return Err(limit());
    }
    Ok(())
}

pub(crate) fn unpack(bytes: &[u8], limits: Limits) -> Result<Files> {
    if bytes.len() > limits.max_input_bytes.min(MAX_TOTAL) {
        return Err(limit());
    }
    check_directory(bytes)?;
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| invalid())?;
    if zip.len() > MAX_ENTRIES || zip.len() > limits.max_objects {
        return Err(limit());
    }
    if zip.has_duplicate_names() || zip.has_overlapping_entries().map_err(|_| invalid())? {
        return Err(invalid());
    }
    let mut budget = limits.max_total_decompressed_bytes.min(MAX_TOTAL);
    let mut files = Files::new();
    for i in 0..zip.len() {
        let file = zip.by_index(i).map_err(|_| invalid())?;
        let name = std::str::from_utf8(file.name_raw()).map_err(|_| invalid())?;
        let path = name.strip_suffix('/').unwrap_or(name);
        if name.len() > 1024
            || path.contains(['\\', ':', '\0'])
            || path.split('/').any(|s| matches!(s, "" | ".." | "."))
            || file.is_symlink()
            || file.encrypted()
            || !matches!(
                file.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            )
        {
            return Err(invalid());
        }
        let size = usize::try_from(file.size()).map_err(|_| limit())?;
        if size > limits.max_stream_bytes.min(MAX_MEMBER)
            || file.size()
                > file
                    .compressed_size()
                    .saturating_mul(limits.max_stream_expansion_ratio as u64)
        {
            return Err(limit());
        }
        budget = budget.checked_sub(size).ok_or_else(limit)?;
        if file.is_dir() {
            if size != 0 {
                return Err(invalid());
            }
            continue;
        }
        let key = name.to_owned();
        // Central-directory sizes are untrusted. Read one byte past the budget
        // so both an overrun and a premature EOF (including CRC errors) fail.
        let mut data = Vec::new();
        file.take(size as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| invalid())?;
        if data.len() != size {
            return Err(invalid());
        }
        files.insert(key, data);
    }
    Ok(files)
}
