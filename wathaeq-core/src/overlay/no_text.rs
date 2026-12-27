// SPDX-License-Identifier: MPL-2.0
//! Takes the place of `form_text` in a build without the `write-text` feature. There is no
//! [`TextFont`] and no [`Ruler`] here: whoever asks for one is told so before anything is written.

use super::PreparedText;
use crate::error::{Error, Result};
use crate::writer::{PdfBuilder, PdfVal};
use std::marker::PhantomData;

/// Has no value.
enum Never {}

pub(crate) struct TextFont(Never);

pub(crate) struct Ruler<'a>(Never, PhantomData<&'a [u8]>);

pub(super) fn can_write(_font: &[u8], _text: &str, _rtl: bool) -> Result<bool> {
    Err(Error::NoTextWriting)
}

pub(super) fn count_reading() {}

/// No font is ever read.
pub(crate) fn fonts_read() -> usize {
    0
}

impl<'a> Ruler<'a> {
    pub(crate) fn new(_font: &'a [u8]) -> Result<Self> {
        Err(Error::NoTextWriting)
    }

    pub(crate) fn width(&self, _text: &str) -> Result<f64> {
        match self.0 {}
    }

    pub(crate) fn lacking(&self, _text: &str) -> Vec<char> {
        match self.0 {}
    }
}

impl TextFont {
    pub(crate) fn new(_builder: &mut PdfBuilder, _font: &[u8]) -> Result<Self> {
        Err(Error::NoTextWriting)
    }

    pub(super) fn numbered(
        _builder: &mut PdfBuilder,
        _font: &[u8],
        _slot: &mut usize,
    ) -> Result<Self> {
        Err(Error::NoTextWriting)
    }

    pub(super) fn has(&self, _text: &str, _rtl: bool) -> bool {
        match self.0 {}
    }

    pub(super) fn is(&self, _font: &[u8]) -> bool {
        match self.0 {}
    }

    pub(crate) fn resources(&self) -> PdfVal {
        match self.0 {}
    }

    pub(crate) fn width(&self, _text: &str) -> Result<f64> {
        match self.0 {}
    }

    pub(super) fn prepare(
        &mut self,
        _builder: &mut PdfBuilder,
        _text: &str,
        _size: f32,
        _rtl: bool,
    ) -> Result<PreparedText> {
        match self.0 {}
    }

    pub(crate) fn line(
        &mut self,
        _builder: &mut PdfBuilder,
        _text: &str,
        _size: f64,
        _x: f64,
        _y: f64,
    ) -> Result<String> {
        match self.0 {}
    }

    pub(crate) fn finish(self, _builder: &mut PdfBuilder) -> Result<()> {
        match self.0 {}
    }
}
