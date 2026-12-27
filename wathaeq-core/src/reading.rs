// SPDX-License-Identifier: MPL-2.0
//! How a document asks to be read: which way its pages turn, and whether its first page stands
//! alone.

use crate::document::Document;
use hayro_syntax::object::{Dict as HDict, Name as HName};

/// Pages looked at to tell the language of a document.
const LOOKED_AT: usize = 3;

fn rtl_letter(c: char) -> bool {
    // Hebrew, Arabic and related scripts, including their presentation forms.
    matches!(c, '\u{590}'..='\u{8ff}' | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{feff}' | '\u{1ee00}'..='\u{1eeff}')
}

/// Paragraph alignment follows the first letter. Numbers and punctuation alone have
/// no preferred side, so the reader can fall back to the interface direction.
pub fn paragraph_from_right(text: &str) -> Option<bool> {
    text.chars().find(|c| c.is_alphabetic()).map(rtl_letter)
}

impl Document {
    /// Whether the pages of this document turn from right to left. The file says so, or else
    /// its first pages are mostly in a script written that way.
    pub fn reads_from_right(&self) -> bool {
        let xref = self.raw_pdf().xref();
        let says = xref
            .get::<HDict<'_>>(xref.root_id())
            .and_then(|c| c.get::<HDict<'_>>(b"ViewerPreferences"))
            .and_then(|v| v.get::<HName<'_>>(b"Direction"))
            .and_then(|n| match n.as_ref() {
                b"R2L" => Some(true),
                b"L2R" => Some(false),
                _ => None,
            });
        says.unwrap_or_else(|| {
            let (mut right, mut left) = (0usize, 0usize);
            for page in 0..self.page_count().min(LOOKED_AT) {
                let Ok(text) = self.page_text(page) else {
                    continue;
                };
                for c in text.text.chars().filter(|c| c.is_alphabetic()) {
                    if rtl_letter(c) {
                        right += 1;
                    } else {
                        left += 1;
                    }
                }
            }
            right > left
        })
    }

    /// Whether the first page stands alone when two are shown side by side, like a book cover.
    pub fn first_page_alone(&self) -> bool {
        let xref = self.raw_pdf().xref();
        xref.get::<HDict<'_>>(xref.root_id())
            .and_then(|c| c.get::<HName<'_>>(b"PageLayout"))
            .is_some_and(|n| matches!(n.as_ref(), b"TwoPageRight" | b"TwoColumnRight"))
    }
}
