// SPDX-License-Identifier: MPL-2.0
//! Arabic-aware and case-folded search preserving exact UTF-8 byte offsets into original page text.

use crate::error::{Error, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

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
/// - Combining accents / Latin NFC decomposition equivalence
/// - Arabic diacritics (tashkeel `U+064B..=U+065F`, `U+0670`, `U+06D6..=U+06ED`)
/// - Tatweel (`U+0640`)
/// - Common alef/hamza/taa-marbuta/alef-maksura variants (`أ إ آ ٱ` -> `ا`, `ى` -> `ي`, `ة` -> `ه`, `ؤ` -> `و`, `ئ` -> `ي`)
/// - The apostrophes `’ ‘ ʼ` -> `'`, and the hyphens `U+2010 U+2011` -> `-`
/// - The hyphen that only shows at the end of a line (`U+00AD`), which is left out
/// - Latin ligatures such as `ﬁ` -> `fi`
/// - Eastern Arabic-Indic (`٠-٩`) and Persian (`۰-۹`) digits -> ASCII (`0-9`)
pub fn normalize_for_search(input: &str) -> (String, Vec<(usize, usize)>) {
    normalize_for_search_cancellable(input, false, None).unwrap_or_default()
}

fn normalize_for_search_cancellable(
    input: &str,
    exact: bool,
    cancel: Option<&AtomicBool>,
) -> Result<(String, Vec<(usize, usize)>)> {
    let mut normalized = String::with_capacity(input.len());
    let mut map: Vec<(usize, usize)> = Vec::with_capacity(input.len());

    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut i = 0usize;
    let mut steps = 0usize;
    while i < chars.len() {
        steps += 1;
        if steps.is_multiple_of(1024) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(Error::Cancelled);
        }
        let (byte_idx, ch) = chars[i];
        let mut group_end = byte_idx + ch.len_utf8();
        let mut next = i + 1;
        while next < chars.len() && is_combining_mark(chars[next].1) {
            let (nb, nc) = chars[next];
            group_end = nb + nc.len_utf8();
            next += 1;
        }

        let cluster = &input[byte_idx..group_end];
        if exact {
            let start = normalized.len();
            normalized.extend(cluster.nfc());
            map.resize(normalized.len(), (byte_idx, group_end));
            i = next;
            continue;
        }
        let has_pres = cluster
            .chars()
            .any(|c| matches!(c, '\u{FB00}'..='\u{FB06}' | '\u{FB50}'..='\u{FDFF}' | '\u{FE70}'..='\u{FEFF}'));
        let expanded: String = if has_pres {
            let mut buf = String::with_capacity(cluster.len());
            for ch in cluster.chars() {
                if matches!(ch, '\u{FE70}'..='\u{FE7F}' | '\u{FC5E}'..='\u{FC63}') {
                    continue;
                }
                let mut tmp = [0u8; 4];
                for c in ch.encode_utf8(&mut tmp).nfkc() {
                    buf.push(c);
                }
            }
            buf
        } else {
            cluster.nfc().collect()
        };
        for nfc_ch in expanded.chars() {
            if is_ignored_arabic_mark(nfc_ch) {
                continue;
            }
            let mapped = fold_arabic_char(nfc_ch);
            for folded in mapped.case_fold() {
                let start = normalized.len();
                normalized.push(folded);
                for _ in start..normalized.len() {
                    map.push((byte_idx, group_end));
                }
            }
        }
        i = next;
    }

    Ok((normalized, map))
}

/// One space for any spaces and line ends in a row, and where in the original text it all is.
pub(crate) fn with_single_spaces(
    text: &str,
    map: &[(usize, usize)],
) -> (String, Vec<(usize, usize)>) {
    let mut out = String::with_capacity(text.len());
    let mut places: Vec<(usize, usize)> = Vec::with_capacity(map.len());
    for (at, ch) in text.char_indices() {
        if !ch.is_whitespace() {
            out.push(ch);
            places.extend_from_slice(&map[at..at + ch.len_utf8()]);
        } else if let Some(last) = places.last_mut().filter(|_| out.ends_with(' ')) {
            last.1 = map[at].1;
        } else {
            out.push(' ');
            places.push(map[at]);
        }
    }
    (out, places)
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{0300}'..='\u{036F}'
            | '\u{0610}'..='\u{061A}'
            | '\u{064B}'..='\u{065F}'
            | '\u{0670}'
            | '\u{06D6}'..='\u{06ED}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn is_ignored_arabic_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'              // Soft hyphen
        | '\u{0640}'            // Tatweel
        | '\u{0610}'..='\u{061A}' // Arabic honorifics
        | '\u{064B}'..='\u{065F}' // Harakat / tashkeel
        | '\u{0670}'            // Superscript alef
        | '\u{06D6}'..='\u{06ED}' // Quranic annotation marks
        | '\u{200B}'..='\u{200F}' // ZWSP, ZWNJ, ZWJ, LRM, RLM
        | '\u{202A}'..='\u{202E}' // BiDi embeddings/overrides
        | '\u{2066}'..='\u{2069}' // BiDi isolates
        | '\u{FEFF}'            // BOM / ZWNBSP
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
        '\u{2018}' | '\u{2019}' | '\u{02BC}' => '\'', // ‘ ’ ʼ -> '
        '\u{2010}' | '\u{2011}' => '-',
        '\u{00A0}' | '\u{202F}' | '\u{2007}' | '\u{2009}' => ' ',
        other => other,
    }
}

/// Find all non-overlapping matches of `query` in `haystack`, returning exact UTF-8 byte ranges
/// in `haystack` (even when Arabic diacritics, tatweel, Eastern digits, or expanding case folds
/// like `ß` -> `ss` appear inside the match).
pub fn find_matches(page: usize, haystack: &str, query: &str) -> Vec<SearchMatch> {
    find_matches_bounded(page, haystack, query, usize::MAX, None)
        .map(|(m, _)| m)
        .unwrap_or_default()
}

/// Bounded, cancellable variant of [`find_matches`].
///
/// Allocates at most `max_matches` results (never materializing unbounded per-page match lists),
/// cooperatively checks `cancel`, and returns `(matches, capped)` where `capped` is `true` if
/// another valid match existed beyond `max_matches`.
pub fn find_matches_bounded(
    page: usize,
    haystack: &str,
    query: &str,
    max_matches: usize,
    cancel: Option<&AtomicBool>,
) -> Result<(Vec<SearchMatch>, bool)> {
    find_with_options(
        page,
        haystack,
        query,
        max_matches,
        cancel,
        SearchOptions::default(),
    )
}

/// Independent filters for document search.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SearchOptions {
    /// Require boundaries on both sides.
    pub whole_words: bool,
    /// Preserve case, letter variants and marks.
    pub exact: bool,
}

/// A bounded single-line excerpt in the original spelling.
pub fn snippet(text: &str, hit: SearchMatch) -> String {
    let start = text[..hit.start]
        .char_indices()
        .rev()
        .nth(23)
        .map_or(0, |(i, _)| i);
    let end = hit.end
        + text[hit.end..]
            .char_indices()
            .nth(24)
            .map_or(text.len() - hit.end, |(i, _)| i);
    let mut excerpt = String::new();
    if start > 0 {
        excerpt.push('…');
    }
    let mut chars = text[start..end].chars();
    excerpt.extend(chars.by_ref().take(100));
    if end < text.len() || chars.next().is_some() {
        excerpt.push('…');
    }
    excerpt.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || unicode_normalization::char::is_combining_mark(c)
}

/// Bounded and cancellable search with optional filters.
pub fn find_with_options(
    page: usize,
    haystack: &str,
    query: &str,
    max_matches: usize,
    cancel: Option<&AtomicBool>,
    options: SearchOptions,
) -> Result<(Vec<SearchMatch>, bool)> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(Error::Cancelled);
    }
    let needle = normalize_for_search_cancellable(query.trim(), options.exact, cancel)?;
    let (needle, _) = with_single_spaces(&needle.0, &needle.1);
    if needle.is_empty() {
        return Ok((Vec::new(), false));
    }

    // Words that follow each other can stand on two lines.
    let whole = normalize_for_search_cancellable(haystack, options.exact, cancel)?;
    let (norm_haystack, offset_map) = with_single_spaces(&whole.0, &whole.1);
    if norm_haystack.len() < needle.len() {
        return Ok((Vec::new(), false));
    }

    let mut matches = Vec::new();
    let mut cursor = 0usize;
    let mut last_orig_end = 0usize;
    let mut iters = 0usize;

    while cursor <= norm_haystack.len().saturating_sub(needle.len()) {
        iters += 1;
        if iters.is_multiple_of(256) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(Error::Cancelled);
        }
        let Some(rel) = norm_haystack[cursor..].find(&needle) else {
            break;
        };
        let norm_start = cursor + rel;
        let norm_end = norm_start + needle.len();
        if let (Some(&(orig_start, _)), Some(&(_, orig_end))) =
            (offset_map.get(norm_start), offset_map.get(norm_end - 1))
        {
            let boundaries = !options.whole_words
                || (!norm_haystack[..norm_start]
                    .chars()
                    .next_back()
                    .is_some_and(word)
                    && !norm_haystack[norm_end..].chars().next().is_some_and(word));
            // A literal match cannot split a base from its trailing vowel marks.
            let complete = !options.exact
                || (offset_map
                    .get(norm_end)
                    .is_none_or(|next| next.0 >= orig_end)
                    && (norm_start == 0 || offset_map[norm_start - 1].1 <= orig_start));
            if complete && boundaries && orig_start >= last_orig_end && orig_end > orig_start {
                if matches.len() >= max_matches {
                    return Ok((matches, true));
                }
                matches.push(SearchMatch {
                    page,
                    start: orig_start,
                    end: orig_end,
                });
                last_orig_end = orig_end;
                cursor = norm_end;
                continue;
            }
        }
        // On a rejected overlap in original coordinates (e.g., `"sßss"` searched for `"ss"`),
        // advance by just one normalized character so subsequent non-overlapping matches are not skipped.
        let step = norm_haystack[norm_start..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        cursor = norm_start.saturating_add(step);
    }

    Ok((matches, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hits(text: &str, query: &str, exact: bool, whole_words: bool) -> Vec<SearchMatch> {
        find_with_options(
            2,
            text,
            query,
            100,
            None,
            SearchOptions { exact, whole_words },
        )
        .unwrap()
        .0
    }

    #[test]
    fn literal_arabic_variants_and_final_marks() {
        for (text, query, count) in [
            ("أ إ آ ا", "ا", 4),
            ("ة ه", "ه", 2),
            ("ى ي", "ي", 2),
            ("علم عِلْم علمٌ", "علم", 3),
            ("Cat cat CAT", "cat", 3),
        ] {
            assert_eq!(hits(text, query, false, false).len(), count);
            let found = hits(text, query, true, false);
            assert_eq!(found.len(), 1);
            assert_eq!(&text[found[0].start..found[0].end], query);
        }
        assert_eq!(hits("ا\u{654}", "أ", true, true).len(), 1);
        assert!(hits("علمٌ", "علم", true, false).is_empty());
    }

    #[test]
    fn word_edges_use_normalized_neighbors() {
        for exact in [false, true] {
            assert_eq!(
                hits("cat cats bobcat cat_2 (cat) 2cat", "cat", exact, true).len(),
                2
            );
            assert_eq!(
                hits("بيت، البيت بيتنا وبيت «بيت»", "بيت", exact, true).len(),
                2
            );
        }
        assert_eq!(hits("بَيْتٌ، بَيْتان", "بيت", false, true).len(), 1);
        assert!(hits("ß", "s", false, true).is_empty());
        assert_eq!(hits("one\n two!", "one two", true, true).len(), 1);
    }

    #[test]
    fn snippets_preserve_spelling_and_bound_both_sides() {
        let text = "قبل\n  أَمَل بعد";
        assert_eq!(
            snippet(text, hits(text, "امل", false, true)[0]),
            "قبل أَمَل بعد"
        );
        let text = format!("{} Cat {}", "س".repeat(90), "😀".repeat(90));
        let shown = snippet(&text, hits(&text, "cat", false, true)[0]);
        assert!(shown.starts_with('…') && shown.ends_with('…') && shown.contains(" Cat "));
        assert_eq!(shown.chars().count(), 53);
    }
}
