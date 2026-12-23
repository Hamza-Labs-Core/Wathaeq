// SPDX-License-Identifier: MPL-2.0
//! One embedded font shared by every filled-in field of a save, cut down to the letters used.

use super::{glyph_bounds, CachedCustomFont, ParsedTtf, SharedCustomFontCache, TextLayout};
use crate::error::{Error, Result};
use crate::writer::{PdfBuilder, PdfVal};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// An embedded TrueType font that grows as lines are written with it.
pub(crate) struct TextFont {
    entry: CachedCustomFont,
    cids: HashMap<(u16, String), u16>,
    gids: Vec<u16>,
    mappings: Vec<(u16, String)>,
}

impl TextFont {
    pub(crate) fn new(builder: &mut PdfBuilder, font: &[u8]) -> Result<Self> {
        let mut cache = SharedCustomFontCache::default();
        cache.get_or_insert(font, builder, &mut 0)?;
        let entry = cache
            .entries
            .pop()
            .ok_or_else(|| Error::InvalidPdf("font cannot be used".into()))?;
        Ok(Self {
            entry,
            cids: HashMap::new(),
            gids: vec![0], // CID zero is .notdef.
            mappings: Vec::new(),
        })
    }

    /// Resource name and object of the font.
    pub(crate) fn resource(&self) -> (&str, u32) {
        (&self.entry.font_name, self.entry.type0_id)
    }

    /// Width of one line in ems. Fails when the font lacks a letter.
    pub(crate) fn width(&self, text: &str) -> Result<f64> {
        let shaped = self.entry.parsed.shape_and_reorder(text, false)?;
        Ok(shaped
            .iter()
            .filter(|(_, logical)| !logical.starts_with(super::is_arabic_transparent))
            .map(|&(gid, _)| f64::from(self.entry.parsed.glyph_width_1000(gid)))
            .sum::<f64>()
            / 1000.0)
    }

    /// What one line covers around its baseline's start, in ems: left, bottom, right, top.
    pub(crate) fn extent(&self, text: &str) -> Result<[f64; 4]> {
        let shaped = self.entry.parsed.shape_and_reorder(text, false)?;
        let mut at = 0.0;
        let mut out = [0.0f64; 4];
        for ((gid, logical), b) in shaped.iter().zip(glyph_bounds(&self.entry, &shaped)?) {
            out[0] = out[0].min(at + b[0]);
            out[1] = out[1].min(b[1]);
            out[2] = out[2].max(at + b[2]);
            out[3] = out[3].max(b[3]);
            if !logical.starts_with(super::is_arabic_transparent) {
                at += f64::from(self.entry.parsed.glyph_width_1000(*gid));
            }
        }
        out[2] = out[2].max(at);
        Ok(out.map(|v| v / 1000.0))
    }

    /// Text operators that draw one line with its baseline starting at `x`, `y`.
    pub(crate) fn line(&mut self, text: &str, size: f64, x: f64, y: f64) -> Result<String> {
        let shaped = self.entry.parsed.shape_and_reorder(text, false)?;
        let bounds = glyph_bounds(&self.entry, &shaped)?;
        let mut layout = TextLayout::default();
        for ((gid, logical), bbox) in shaped.into_iter().zip(bounds) {
            let key = (gid, logical);
            let cid = match self.cids.get(&key) {
                Some(cid) => *cid,
                None => {
                    let cid = u16::try_from(self.gids.len())
                        .map_err(|_| Error::BudgetExceeded("too many different letters".into()))?;
                    self.gids.push(gid);
                    self.mappings.push((cid, key.1.clone()));
                    self.cids.insert(key.clone(), cid);
                    cid
                }
            };
            layout.push(
                &self.entry.font_name,
                &format!("{cid:04X}"),
                &key.1,
                self.entry.parsed.glyph_width_1000(gid),
                bbox,
            );
        }
        Ok(layout
            .finish(Vec::new(), size as f32)
            .emit_bt_ops(size as f32, x, y))
    }

    /// Write the font once every line is known.
    pub(crate) fn finish(self, builder: &mut PdfBuilder) -> Result<()> {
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
