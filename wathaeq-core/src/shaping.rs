// SPDX-License-Identifier: MPL-2.0
//! One line of text as placed letters: joined, in the order they are seen, and with marks where
//! the font wants them. Everything Wathaeq writes with a font of its own goes through here.

use crate::error::{Error, Result};
use harfrust::{BufferClusterLevel, Direction, ShaperData, UnicodeBuffer};
use skrifa::FontRef;
use unicode_bidi::{BidiInfo, Level};

/// Alexandria (SIL Open Font License), for text the standard PDF fonts cannot write.
pub static ARABIC_FONT: &[u8] =
    include_bytes!("../../wathaeq-slint/assets/fonts/Alexandria-UI.ttf");

/// Stands for "part of the letter before": readers drop it.
const NOTHING: &str = "\u{feff}";

/// One shape of the font. Lengths are in font units, from the start of the baseline.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Letter {
    pub(crate) glyph: u16,
    /// What it stands for in the typed text.
    pub(crate) text: String,
    pub(crate) x: f32,
    pub(crate) y: f32,
}

pub(crate) fn is_mark(ch: char) -> bool {
    matches!(ch as u32, 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06ED)
}

/// Place `text` and measure it. `base` is the direction of the whole line, or `None` to take
/// it from the first letter. Fails when the font lacks a letter.
pub(crate) fn shape(
    font: &FontRef<'_>,
    data: &ShaperData,
    text: &str,
    base: Option<Level>,
) -> Result<(Vec<Letter>, f32)> {
    let shaper = data.shaper(font).build();
    let mut letters = Vec::new();
    let mut at = 0.0;
    let bidi = BidiInfo::new(text, base);
    for paragraph in &bidi.paragraphs {
        let (levels, runs) = bidi.visual_runs(paragraph, paragraph.range.clone());
        for run in runs {
            let piece = &text[run.clone()];
            let rtl = levels[run.start].is_rtl();
            let mut buffer = UnicodeBuffer::new();
            buffer.push_str(piece);
            buffer.set_cluster_level(BufferClusterLevel::MonotoneCharacters);
            buffer.set_direction(if rtl {
                Direction::RightToLeft
            } else {
                Direction::LeftToRight
            });
            buffer.guess_segment_properties();
            let shaped = shaper.shape(buffer, Default::default());
            let mut placed: Vec<(usize, Letter)> = Vec::new();
            for (info, pos) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
                let glyph = u16::try_from(info.glyph_id)
                    .ok()
                    .filter(|&g| g != 0)
                    .ok_or_else(|| Error::InvalidPdf("the font lacks a letter".into()))?;
                placed.push((
                    info.cluster as usize,
                    Letter {
                        glyph,
                        text: String::new(),
                        x: at + pos.x_offset as f32,
                        y: pos.y_offset as f32,
                    },
                ));
                at += pos.x_advance as f32;
            }
            // Give each shape its part of the typed text, in reading order.
            if rtl {
                placed.reverse();
            }
            for i in 0..placed.len() {
                let start = placed[i].0;
                placed[i].1.text = if i > 0 && placed[i - 1].0 == start {
                    NOTHING.into()
                } else {
                    let end = placed[i..]
                        .iter()
                        .map(|p| p.0)
                        .find(|&next| next > start)
                        .unwrap_or(piece.len());
                    piece.get(start..end).unwrap_or(NOTHING).into()
                };
            }
            // From left to right, with marks still after their letter.
            if rtl {
                reverse_rtl_clusters(&mut placed, |(_, l)| {
                    l.text == NOTHING || l.text.starts_with(is_mark)
                });
            }
            letters.extend(placed.into_iter().map(|(_, l)| l));
        }
    }
    Ok((letters, at))
}

// Reverse the clusters, preserving the logical order of marks on each base.
pub(crate) fn reverse_rtl_clusters<T>(run: &mut [T], is_mark: impl Fn(&T) -> bool) {
    run.reverse();
    let mut start = 0;
    for i in 0..run.len() {
        if !is_mark(&run[i]) {
            run[start..=i].reverse();
            start = i + 1;
        }
    }
    run[start..].reverse();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> (Vec<Letter>, f32) {
        let font = FontRef::new(ARABIC_FONT).unwrap();
        shape(&font, &ShaperData::new(&font), text, Some(Level::rtl())).unwrap()
    }

    #[test]
    fn letters_join_and_keep_their_text() {
        let (joined, _) = line("سري");
        let (apart, _) = line("س\u{200c}ر\u{200c}ي");
        let seen: Vec<_> = joined.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(seen, ["ي", "ر", "س"], "from left to right");
        assert!(joined.windows(2).all(|w| w[0].x < w[1].x));
        let glyph = |letters: &[Letter], text: &str| {
            letters.iter().find(|l| l.text == text).map(|l| l.glyph)
        };
        assert_ne!(
            glyph(&joined, "س"),
            glyph(&apart, "س"),
            "joined to the next"
        );
        assert_eq!(
            glyph(&joined, "ي"),
            glyph(&apart, "ي"),
            "nothing joins after ر"
        );
    }

    #[test]
    fn nothing_typed_is_lost() {
        for text in ["لا", "سِرِّيٌّ للغاية", "نسخة 123 من ١٢٣", "مسودة Draft 2", "بلاَ"]
        {
            let (letters, wide) = line(text);
            assert!(wide > 0.0);
            let mut kept: Vec<char> = letters.iter().flat_map(|l| l.text.chars()).collect();
            kept.retain(|&c| c != '\u{feff}');
            let mut typed: Vec<char> = text.chars().collect();
            kept.sort_unstable();
            typed.sort_unstable();
            assert_eq!(kept, typed, "{text}");
        }
    }

    #[test]
    fn marks_follow_their_letter_and_take_no_room() {
        let (plain, narrow) = line("سر");
        let (marked, wide) = line("سِرّ");
        assert_eq!(narrow, wide);
        assert!(marked.len() > plain.len());
        assert!(!marked[0].text.starts_with(is_mark));
    }

    #[test]
    fn a_missing_letter_is_an_error() {
        let font = FontRef::new(ARABIC_FONT).unwrap();
        assert!(shape(&font, &ShaperData::new(&font), "署", None).is_err());
    }
}
