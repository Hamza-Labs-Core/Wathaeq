// SPDX-License-Identifier: MPL-2.0
//! Embedded fonts, each shared by everything a save writes with it and cut down to the letters
//! used.

use super::{
    embed_font, glyph_bounds, is_arabic_transparent, EmbeddedFont, ParsedTtf, PreparedText,
    TextLayout, TextSegment,
};
use crate::error::{Error, Result};
use crate::shaping::{is_sign, shape_with_fallback, ARABIC_FONT};

use crate::writer::{PdfBuilder, PdfVal};
use harfrust::ShaperData;
use skrifa::instance::{LocationRef, Size};
use skrifa::{FontRef, GlyphId, MetadataProvider};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use unicode_bidi::Level;

const SIGNS: &[u8] = include_bytes!("../../../wathaeq-slint/assets/fonts/WathaeqSigns.ttf");

/// An embedded TrueType font that grows as lines are written with it.
pub(crate) struct TextFont {
    entry: EmbeddedFont,
    data: Option<ShaperData>,
    cids: HashMap<(u16, String), u16>,
    gids: Vec<u16>,
    mappings: Vec<(u16, String)>,
    /// Refuse a font with damaged outlines, also where the text needs no measuring.
    strict: bool,
    fallback: Option<Box<TextFont>>,
}

fn is_rtl(ch: char) -> bool {
    matches!(ch as u32, 0x0590..=0x08FF | 0xFB1D..=0xFEFC)
}

/// A line in thousandths of an em.
struct Placed {
    /// Shape, what it stands for, and where it goes.
    letters: Vec<(bool, u16, String, f64, f64)>,
    width: f64,
    vertical: [f64; 2],
}

/// `None` when the shaper cannot write the line with this font.
fn placed(font: &[u8], data: Option<&ShaperData>, text: &str, rtl: bool) -> Option<Placed> {
    let face = FontRef::new(font).ok()?;
    let base = if rtl || text.contains(is_rtl) {
        Level::rtl()
    } else {
        Level::ltr()
    };
    let signs = if text.contains(is_sign) && font == ARABIC_FONT {
        let face = FontRef::new(SIGNS).ok()?;
        let data = ShaperData::new(&face);
        Some((face, data))
    } else {
        None
    };
    let (letters, wide) =
        shape_with_fallback(&face, data?, text, Some(base), signs.as_ref()).ok()?;
    let sign_metrics = signs
        .as_ref()
        .map(|(face, _)| face.glyph_metrics(Size::unscaled(), LocationRef::default()));
    let units = face
        .metrics(Size::unscaled(), LocationRef::default())
        .units_per_em;
    let scale = 1000.0 / f64::from(units.max(1));
    let metrics = face.glyph_metrics(Size::unscaled(), LocationRef::default());
    let mut vertical = [0.0f64; 2];
    let letters = letters
        .into_iter()
        .map(|l| {
            let (x, y) = (f64::from(l.x) * scale, f64::from(l.y) * scale);
            let metrics = if l.fallback {
                sign_metrics.as_ref().unwrap_or(&metrics)
            } else {
                &metrics
            };
            if let Some(b) = metrics.bounds(GlyphId::from(l.glyph)) {
                vertical[0] = vertical[0].min(y + f64::from(b.y_min) * scale);
                vertical[1] = vertical[1].max(y + f64::from(b.y_max) * scale);
            }
            (l.fallback, l.glyph, l.text, x, y)
        })
        .collect();
    Some(Placed {
        letters,
        width: f64::from(wide) * scale,
        vertical,
    })
}

/// Whether every letter of `text` can be written with `font`. Fails when it is no usable font.
pub(super) fn can_write(font: &[u8], text: &str, rtl: bool) -> Result<bool> {
    let parsed = ParsedTtf::parse(font)?;
    let data = FontRef::new(font).ok().map(|f| ShaperData::new(&f));
    Ok(placed(font, data.as_ref(), text, rtl).is_some()
        || parsed.shape_and_reorder(text, rtl).is_ok())
}

thread_local! {
    static READ: Cell<usize> = const { Cell::new(0) };
}

/// Called whenever a whole font is read, which takes long.
pub(super) fn count_reading() {
    READ.with(|n| n.set(n.get() + 1));
}

/// How often this thread has read a whole font.
pub(crate) fn fonts_read() -> usize {
    READ.with(Cell::get)
}

/// Width of one line in ems. Fails when the font lacks a letter.
fn width_in(font: &[u8], parsed: &ParsedTtf, data: Option<&ShaperData>, text: &str) -> Result<f64> {
    if let Some(line) = placed(font, data, text, false) {
        return Ok(line.width / 1000.0);
    }
    let shaped = parsed.shape_and_reorder(text, false)?;
    Ok(shaped
        .iter()
        .filter(|(_, logical)| !logical.starts_with(is_arabic_transparent))
        .map(|&(gid, _)| f64::from(parsed.glyph_width_1000(gid)))
        .sum::<f64>()
        / 1000.0)
}

/// A font that only measures. It is never made ready for a file, so it can be asked often.
pub(crate) struct Ruler<'a> {
    font: &'a [u8],
    parsed: ParsedTtf,
    data: Option<ShaperData>,
}

impl<'a> Ruler<'a> {
    pub(crate) fn new(font: &'a [u8]) -> Result<Self> {
        count_reading();
        Ok(Self {
            font,
            parsed: ParsedTtf::parse(font)?,
            data: FontRef::new(font).ok().map(|f| ShaperData::new(&f)),
        })
    }

    /// The same as [`TextFont::width`].
    pub(crate) fn width(&self, text: &str) -> Result<f64> {
        width_in(self.font, &self.parsed, self.data.as_ref(), text)
    }

    /// The letters of `text` that the font lacks, each once, as they come.
    pub(crate) fn lacking(&self, text: &str) -> Vec<char> {
        let whole = |line: &str| line.is_empty() || self.width(line).is_ok();
        if text.split('\n').all(whole) {
            return Vec::new();
        }
        let mut asked = BTreeSet::new();
        text.chars()
            .filter(|c| *c != '\n' && !matches!(c, ' '..='~') && asked.insert(*c))
            .filter(|c| self.width(c.encode_utf8(&mut [0; 4])).is_err())
            .collect()
    }
}

impl TextFont {
    pub(crate) fn new(builder: &mut PdfBuilder, font: &[u8]) -> Result<Self> {
        let mut face = Self::numbered(builder, font, &mut 0)?;
        face.strict = true;
        Ok(face)
    }

    /// A font whose resource name is not used by another one counted with `slot`.
    pub(super) fn numbered(
        builder: &mut PdfBuilder,
        font: &[u8],
        slot: &mut usize,
    ) -> Result<Self> {
        Ok(Self {
            entry: embed_font(font, builder, slot)?,
            data: FontRef::new(font).ok().map(|f| ShaperData::new(&f)),
            cids: HashMap::new(),
            gids: vec![0], // CID zero is .notdef.
            mappings: Vec::new(),
            strict: false,
            fallback: None,
        })
    }

    /// Whether the font has every letter of `text`.
    pub(super) fn has(&self, text: &str, rtl: bool) -> bool {
        placed(&self.entry.raw_bytes, self.data.as_ref(), text, rtl).is_some()
            || self.entry.parsed.shape_and_reorder(text, rtl).is_ok()
    }

    pub(super) fn is(&self, font: &[u8]) -> bool {
        self.entry.raw_bytes == font
    }

    /// All fonts referenced by the lines drawn so far.
    pub(crate) fn resources(&self) -> PdfVal {
        PdfVal::Dict(
            std::iter::once(self)
                .chain(self.fallback.as_deref())
                .map(|font| {
                    (
                        font.entry.font_name.as_bytes().to_vec(),
                        PdfVal::obj_ref(font.entry.type0_id),
                    )
                })
                .collect(),
        )
    }

    /// Width of one line in ems. Fails when the font lacks a letter.
    pub(crate) fn width(&self, text: &str) -> Result<f64> {
        width_in(
            &self.entry.raw_bytes,
            &self.entry.parsed,
            self.data.as_ref(),
            text,
        )
    }

    /// The code of a shape that stands for `text`. The same shape can stand for different
    /// text, and has a code for each.
    fn code(&mut self, gid: u16, text: &str) -> Result<u16> {
        let key = (gid, text.to_string());
        if let Some(cid) = self.cids.get(&key) {
            return Ok(*cid);
        }
        let cid = u16::try_from(self.gids.len())
            .map_err(|_| Error::BudgetExceeded("too many different letters".into()))?;
        self.gids.push(gid);
        self.mappings.push((cid, key.1.clone()));
        self.cids.insert(key, cid);
        Ok(cid)
    }

    /// One line, ready to be drawn.
    pub(super) fn prepare(
        &mut self,
        builder: &mut PdfBuilder,
        text: &str,
        size: f32,
        rtl: bool,
    ) -> Result<PreparedText> {
        let mut fonts = vec![(self.entry.font_name.clone(), self.entry.type0_id)];
        let Some(line) = placed(&self.entry.raw_bytes, self.data.as_ref(), text, rtl) else {
            let shaped = self.entry.parsed.shape_and_reorder(text, rtl)?;
            let bounds = if self.strict || text.contains(is_arabic_transparent) {
                glyph_bounds(&self.entry, &shaped)?
            } else {
                vec![[0.0; 4]; shaped.len()]
            };
            let mut layout = TextLayout::default();
            for ((gid, logical), bbox) in shaped.into_iter().zip(bounds) {
                let cid = self.code(gid, &logical)?;
                layout.push(
                    &self.entry.font_name,
                    &format!("{cid:04X}"),
                    &logical,
                    self.entry.parsed.glyph_width_1000(gid),
                    bbox,
                );
            }
            return Ok(layout.finish(fonts, size));
        };

        let mut segments: Vec<TextSegment> = Vec::new();
        let mut pen = 0.0;
        for (fallback, glyph, text, x, y) in line.letters {
            let font = if fallback {
                let second = match &mut self.fallback {
                    Some(font) => font,
                    slot => {
                        let mut signs = Self::new(builder, SIGNS)?;
                        signs.entry.font_name = format!("{}Signs", self.entry.font_name);
                        slot.insert(Box::new(signs))
                    }
                };
                if fonts.len() == 1 {
                    fonts.push((second.entry.font_name.clone(), second.entry.type0_id));
                }
                second.as_mut()
            } else {
                &mut *self
            };
            let cid = font.code(glyph, &text)?;
            match segments.last_mut() {
                Some(last) if last.y == y && last.font == font.entry.font_name => {
                    // Where the widths of the letters do not lead, say so.
                    let back = pen - x;
                    if back.abs() >= 0.5 {
                        last.token.push_str(&format!("> {back:.0} <"));
                    }
                    last.token.push_str(&format!("{cid:04X}"));
                }
                _ => segments.push(TextSegment {
                    font: font.entry.font_name.clone(),
                    token: format!("[<{cid:04X}"),
                    x,
                    y,
                }),
            }
            pen = x + f64::from(font.entry.parsed.glyph_width_1000(glyph));
        }
        for segment in &mut segments {
            segment.token.push_str(">]");
        }
        // Marks above and below their letters split the line; its text stays in one piece.
        let spoken = (segments.len() > 1).then(|| text.to_string());
        Ok(PreparedText {
            fonts,
            segments,
            spoken,
            width_pt: line.width * f64::from(size) / 1000.0,
            vertical: line.vertical.map(|v| v / 1000.0),
        })
    }

    /// Text operators that draw one line with its baseline starting at `x`, `y`.
    pub(crate) fn line(
        &mut self,
        builder: &mut PdfBuilder,
        text: &str,
        size: f64,
        x: f64,
        y: f64,
    ) -> Result<String> {
        Ok(self
            .prepare(builder, text, size as f32, false)?
            .emit_bt_ops(size as f32, x, y))
    }

    /// Write the font once every line is known.
    pub(crate) fn finish(self, builder: &mut PdfBuilder) -> Result<()> {
        if let Some(signs) = self.fallback {
            signs.finish(builder)?;
        }
        let map = builder.try_add_object(PdfVal::Stream {
            dict: Vec::new(),
            data: self.gids.iter().flat_map(|g| g.to_be_bytes()).collect(),
        })?;
        let gids = &self.gids;
        self.entry
            .emit(builder, &self.mappings, PdfVal::obj_ref(map), |cid| {
                gids[usize::from(cid)]
            });
        let file = builder
            .get_object(self.entry.descriptor_id)
            .and_then(|d| d.dict_get(b"FontFile2"))
            .and_then(PdfVal::as_ref_num);
        let used = gids.iter().copied().collect();
        if let (Some(file), Some(small)) = (file, subset(&self.entry.raw_bytes, used)) {
            builder.set_object(
                file,
                PdfVal::Stream {
                    dict: vec![
                        (b"Length1".to_vec(), PdfVal::Int(small.len() as i64)),
                        (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
                    ],
                    data: miniz_oxide::deflate::compress_to_vec_zlib(&small, 6),
                },
            );
        }
        Ok(())
    }
}

fn be16(data: &[u8], at: usize) -> Option<usize> {
    data.get(at..at + 2)
        .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
}

/// The same font with only the outlines of `used` left in it. Glyph numbers stay, so
/// nothing that refers to them changes. `None` when the font is not laid out as expected;
/// the whole font is embedded then.
fn subset(font: &[u8], mut used: BTreeSet<u16>) -> Option<Vec<u8>> {
    let tables = ParsedTtf::tables(font).ok()?;
    let head = *tables.get(b"head")?;
    let loca = *tables.get(b"loca")?;
    let glyf = *tables.get(b"glyf")?;
    let count = be16(tables.get(b"maxp")?, 4)?;
    let long = be16(head, 50)? == 1;
    let offset = |gid: usize| -> Option<usize> {
        if long {
            Some((be16(loca, gid * 4)? << 16) | be16(loca, gid * 4 + 2)?)
        } else {
            Some(be16(loca, gid * 2)? * 2)
        }
    };
    let outline = |gid: usize| glyf.get(offset(gid)?..offset(gid + 1)?);

    // Letters built from other glyphs need those too.
    used.insert(0);
    let mut queue: Vec<u16> = used.iter().copied().collect();
    while let Some(gid) = queue.pop() {
        let data = outline(usize::from(gid))?;
        if data.len() < 10 || data[0] & 0x80 == 0 {
            continue;
        }
        let mut at = 10;
        loop {
            let flags = be16(data, at)?;
            let part = be16(data, at + 2)? as u16;
            if used.insert(part) {
                queue.push(part);
            }
            at += 4 + if flags & 1 != 0 { 4 } else { 2 };
            at += match flags {
                f if f & 0x08 != 0 => 2,
                f if f & 0x40 != 0 => 4,
                f if f & 0x80 != 0 => 8,
                _ => 0,
            };
            if flags & 0x20 == 0 {
                break;
            }
        }
    }

    let mut new_glyf = Vec::new();
    let mut new_loca = Vec::with_capacity((count + 1) * 4);
    for gid in 0..count {
        new_loca.extend_from_slice(&(new_glyf.len() as u32).to_be_bytes());
        if used.contains(&(gid as u16)) {
            new_glyf.extend_from_slice(outline(gid)?);
            new_glyf.resize(new_glyf.len().next_multiple_of(4), 0);
        }
    }
    new_loca.extend_from_slice(&(new_glyf.len() as u32).to_be_bytes());
    let mut new_head = head.to_vec();
    new_head.get_mut(8..12)?.fill(0);
    new_head.get_mut(50..52)?.copy_from_slice(&[0, 1]);

    let mut out_tables: BTreeMap<[u8; 4], &[u8]> = BTreeMap::new();
    for tag in [b"hhea", b"hmtx", b"maxp", b"cvt ", b"fpgm", b"prep"] {
        if let Some(t) = tables.get(tag) {
            out_tables.insert(*tag, t);
        }
    }
    out_tables.insert(*b"head", &new_head);
    out_tables.insert(*b"glyf", &new_glyf);
    out_tables.insert(*b"loca", &new_loca);
    Some(sfnt(&out_tables))
}

fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, c| {
        let mut word = [0u8; 4];
        word[..c.len()].copy_from_slice(c);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

fn sfnt(tables: &BTreeMap<[u8; 4], &[u8]>) -> Vec<u8> {
    let n = tables.len();
    let power = usize::BITS - 1 - n.leading_zeros();
    let range = 16usize << power;
    let mut out = vec![0, 1, 0, 0];
    for v in [n, range, power as usize, n * 16 - range] {
        out.extend_from_slice(&(v as u16).to_be_bytes());
    }
    let mut at = 12 + n * 16;
    let mut head_at = 0;
    for (tag, data) in tables {
        if tag == b"head" {
            head_at = at;
        }
        out.extend_from_slice(tag);
        for v in [checksum(data), at as u32, data.len() as u32] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        at += data.len().next_multiple_of(4);
    }
    for data in tables.values() {
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    let adjust = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
    out[head_at + 8..head_at + 12].copy_from_slice(&adjust.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_mark_does_not_embed_the_two_arabic_outlines() {
        let font = ParsedTtf::parse(SIGNS).unwrap();
        let gid = font.cmap[&u32::from('✓')];
        let small = subset(SIGNS, BTreeSet::from([gid])).unwrap();
        let tables = ParsedTtf::tables(&small).unwrap();
        let offsets: Vec<_> = tables[b"loca"]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_be_bytes(*word))
            .collect();
        for (&c, &glyph) in &font.cmap {
            let i = usize::from(glyph);
            assert_eq!(offsets[i + 1] > offsets[i], c == u32::from('✓'));
        }
    }
}
