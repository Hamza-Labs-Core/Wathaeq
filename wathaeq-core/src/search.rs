// SPDX-License-Identifier: MPL-2.0
//! Arabic-aware and case-folded search preserving exact UTF-8 byte offsets into original page text.

use unicode_casefold::UnicodeCaseFold;

/// A single match inside a page's logical UTF-8 text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    /// Zero-based page index.
    pub page: usize,
    /// Inclusive start byte offset in `PageText::text`.
    pub start: usize,
    /// Exclusive end byte offset in `PageText::text`.
    pub end: usize,
}

/// Normalize text for bilingual EN/AR search while returning a byte-offset map back
/// into the original UTF-8 string.
///
/// Folds:
/// - Unicode case (`unicode-casefold`)
/// - Arabic diacritics (tashkeel `U+064B..=U+065F`, `U+0670`, `U+06D6..=U+06ED`)
/// - Tatweel (`U+0640`)
/// - Common alef/hamza/taa-marbuta/alef-maksura variants (`أ إ آ ٱ` -> `ا`, `ى` -> `ي`, `ة` -> `ه`, `ؤ` -> `و`, `ئ` -> `ي`)
/// - Eastern Arabic-Indic (`٠-٩`) and Persian (`۰-۹`) digits -> ASCII (`0-9`)
pub fn normalize_for_search(input: &str) -> (String, Vec<(usize, usize)>) {
    let mut normalized = String::with_capacity(input.len());
    let mut map: Vec<(usize, usize)> = Vec::with_capacity(input.len());

    for (byte_idx, ch) in input.char_indices() {
        let byte_end = byte_idx + ch.len_utf8();
        if is_ignored_arabic_mark(ch) {
            continue;
        }
        let mapped = fold_arabic_char(ch);
        for folded in mapped.case_fold() {
            let start = normalized.len();
            normalized.push(folded);
            for _ in start..normalized.len() {
                map.push((byte_idx, byte_end));
            }
        }
    }

    (normalized, map)
}

fn is_ignored_arabic_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0640}'              // Tatweel
        | '\u{064B}'..='\u{065F}' // Harakat / tashkeel
        | '\u{0670}'            // Superscript alef
        | '\u{06D6}'..='\u{06ED}' // Quranic annotation marks
    )
}

fn fold_arabic_char(ch: char) -> char {
    match ch {
        '\u{0622}' | '\u{0623}' | '\u{0625}' | '\u{0671}' => '\u{0627}', // آ أ إ ٱ -> ا
        '\u{0649}' | '\u{0626}' => '\u{064A}',                           // ى ئ -> ي
        '\u{0629}' => '\u{0647}',                                        // ة -> ه
        '\u{0624}' => '\u{0648}',                                        // ؤ -> و
        '\u{0660}'..='\u{0669}' => char::from(b'0' + (ch as u32 - 0x0660) as u8),
        '\u{06F0}'..='\u{06F9}' => char::from(b'0' + (ch as u32 - 0x06F0) as u8),
        other => other,
    }
}

/// Find all non-overlapping matches of `query` in `haystack`, returning exact UTF-8 byte ranges
/// in `haystack` (even when Arabic diacritics, tatweel, or Eastern digits appear inside the match).
pub fn find_matches(page: usize, haystack: &str, query: &str) -> Vec<SearchMatch> {
    let (needle, _) = normalize_for_search(query.trim());
    if needle.is_empty() {
        return Vec::new();
    }

    let (norm_haystack, offset_map) = normalize_for_search(haystack);
    if norm_haystack.len() < needle.len() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    let mut cursor = 0usize;
    while cursor <= norm_haystack.len().saturating_sub(needle.len()) {
        let Some(rel) = norm_haystack[cursor..].find(&needle) else {
            break;
        };
        let norm_start = cursor + rel;
        let norm_end = norm_start + needle.len();
        if let (Some(&(orig_start, _)), Some(&(_, orig_end))) =
            (offset_map.get(norm_start), offset_map.get(norm_end - 1))
        {
            matches.push(SearchMatch {
                page,
                start: orig_start,
                end: orig_end,
            });
        }
        cursor = norm_end;
    }

    matches
}
