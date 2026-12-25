// SPDX-License-Identifier: MPL-2.0
//! Where lines of text are broken.

use crate::error::Result;

/// Break text into lines no wider than `limit`, measured by `width`.
pub(crate) fn wrap_words(
    text: &str,
    limit: f64,
    mut width: impl FnMut(&str) -> Result<f64>,
) -> Result<Vec<String>> {
    let space = width(" ")?;
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        let mut used = 0.0;
        for (i, word) in paragraph.split(' ').enumerate() {
            let mut wide = width(word)?;
            if i > 0 {
                if used + space + wide <= limit {
                    line.push(' ');
                    used += space;
                } else {
                    out.push(std::mem::take(&mut line));
                    used = 0.0;
                }
            }
            if wide > limit {
                // Longer than a whole line: cut between letters.
                let mut piece = String::new();
                for c in word.chars() {
                    piece.push(c);
                    if width(&piece)? > limit && piece.chars().count() > 1 {
                        piece.pop();
                        line.push_str(&piece);
                        out.push(std::mem::take(&mut line));
                        piece.clear();
                        piece.push(c);
                    }
                }
                wide = width(&piece)?;
                line.push_str(&piece);
                used = wide;
                continue;
            }
            line.push_str(word);
            used += wide;
        }
        out.push(line);
    }
    Ok(out)
}
