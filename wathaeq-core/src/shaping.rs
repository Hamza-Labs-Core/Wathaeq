// SPDX-License-Identifier: MPL-2.0
//! The order and joining of letters on a line.

#[cfg(feature = "write-text")]
mod letters;
#[cfg(feature = "write-text")]
pub use letters::ARABIC_FONT;
#[cfg(feature = "write-text")]
pub(crate) use letters::{is_sign, shape, shape_with_fallback};

/// There is no font in this build. Whoever asks for text gets [`crate::Error::NoTextWriting`].
#[cfg(not(feature = "write-text"))]
pub(crate) static ARABIC_FONT: &[u8] = &[];

pub(crate) fn is_mark(ch: char) -> bool {
    matches!(ch as u32, 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06ED)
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
