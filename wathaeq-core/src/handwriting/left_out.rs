// SPDX-License-Identifier: MPL-2.0
//! Takes the place of handwriting in a build without the `write-text` feature.

use crate::error::{Error, Result};

#[allow(dead_code)] // Has no value here.
pub(crate) struct Line {
    pub(crate) path: String,
    pub(crate) bounds: [f32; 4],
}

/// Nothing is known about any letter. [`write_line`] says why.
pub(crate) fn lacks(_font: &[u8], _text: &str) -> Option<char> {
    None
}

pub(crate) fn write_line(_font: &[u8], _text: &str, _size: f32) -> Result<Line> {
    Err(Error::NoTextWriting)
}
