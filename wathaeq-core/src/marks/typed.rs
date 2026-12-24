// SPDX-License-Identifier: MPL-2.0
//! Text typed straight onto a page, as the free text annotation of the PDF standard. It carries
//! its own look with the font in it, so every reader shows it the same. Boxes made by this app
//! are known by their name and can be changed later; those of other apps stay as they are.

use super::{
    along, clean_text, direction, quads_bounds, read_text, EditSession, Mark, MarkId,
    MarkKind, MarkRef, NewMark, Quad,
};
use crate::error::{Error, Result};
use crate::forms::{missing_letter, reads_right_to_left};
use crate::limits::Limits;
use crate::overlay::form_text::{wrap_words, TextFont};
use crate::shaping::ARABIC_FONT;
use crate::writer::{PdfBuilder, PdfVal};
use hayro_syntax::object::Dict as HDict;

/// How this app names the text it types, to know it again.
pub(super) const NAME: &str = "wathaeq-text-";
/// Letters are at least and at most this high, in points.
pub const TEXT_SIZES: (f32, f32) = (4.0, 144.0);
/// Free space around the letters.
const PAD: f64 = 2.0;
/// From one line to the next, in letter heights.
const STEP: f64 = 1.45;
/// From the top of a line to the foot of its letters.
const FOOT: f64 = 1.05;

/// The first letter that cannot be typed onto a page, because the font of this app lacks it.
pub fn untypable_letter(text: &str) -> Result<Option<char>> {
    missing_letter(ARABIC_FONT, &spaced(text))
}

/// The width and height that `text` takes, in points. Lines are broken where they would get
/// wider than `limit`.
pub fn measure_text(text: &str, size: f32, limit: Option<f32>) -> Result<(f32, f32)> {
    let mut scratch = PdfBuilder::new();
    let font = TextFont::new(&mut scratch, ARABIC_FONT)?;
    let size = clean_size(size)?;
    let limit = limit.map_or(f64::INFINITY, f64::from);
    let lines = lines(&font, text, size, limit)?;
    let space = font.width(" ")?;
    let mut widest = 0.0f64;
    for line in &lines {
        // As the lines are broken: word by word.
        let mut wide = 0.0;
        for (i, word) in line.split(' ').enumerate() {
            wide += if i > 0 { space } else { 0.0 };
            wide += if word.is_empty() { 0.0 } else { font.width(word)? };
        }
        let whole = if line.is_empty() { 0.0 } else { font.width(line)? };
        widest = widest.max(wide.max(whole) * size);
    }
    // Rounded up, so that the same text fits again into the box of this size.
    let width = ((widest + 2.0 * PAD) * 10.0).ceil() / 10.0 + 0.1;
    Ok((width as f32, height(lines.len(), size) as f32))
}

fn height(lines: usize, size: f64) -> f64 {
    lines as f64 * STEP * size + 2.0 * PAD
}

fn spaced(text: &str) -> String {
    text.replace('\t', "    ")
}

fn clean_size(size: f32) -> Result<f64> {
    if size.is_finite() {
        Ok(f64::from(size.clamp(TEXT_SIZES.0, TEXT_SIZES.1)))
    } else {
        Err(Error::InvalidPdf("text needs a size".into()))
    }
}

/// The lines of `text` in a box of this width.
fn lines(font: &TextFont, text: &str, size: f64, width: f64) -> Result<Vec<String>> {
    // A hair more, for boxes that went through a file with rounded numbers.
    let limit = ((width - 2.0 * PAD) / size).max(0.5) + 0.01;
    wrap_words(&spaced(text), limit, |piece| {
        if piece.is_empty() {
            Ok(0.0)
        } else {
            font.width(piece)
        }
    })
}

/// How long the upper side of a box is.
fn width_of(quad: &Quad) -> f64 {
    (quad[2] - quad[0]).hypot(quad[3] - quad[1])
}

/// The same box as high as its text, with the upper side where it was.
fn fitted(quad: Quad, text: &str, size: f64) -> Result<Quad> {
    let mut scratch = PdfBuilder::new();
    let font = TextFont::new(&mut scratch, ARABIC_FONT)?;
    let high = height(lines(&font, text, size, width_of(&quad))?.len(), size);
    let (cos, sin) = direction(&quad);
    let [ax, ay, bx, by, ..] = quad;
    let (dx, dy) = (sin * high, -cos * high);
    Ok([ax, ay, bx, by, ax + dx, ay + dy, bx + dx, by + dy])
}

/// The size of the letters in a box made by this app, and its colour and corners.
pub(super) fn read(dict: &HDict<'_>, limits: Limits) -> Option<(f32, [u8; 3], Quad)> {
    if !read_text(dict, b"NM", limits).starts_with(NAME) {
        return None;
    }
    let look = read_text(dict, b"DA", limits);
    let words: Vec<&str> = look.split_ascii_whitespace().collect();
    let before = |op: &str, n: usize| -> Option<Vec<f32>> {
        let at = words.iter().position(|w| *w == op)?;
        let from = at.checked_sub(n)?;
        let numbers = words[from..at].iter().map(|w| w.parse().ok());
        numbers.collect()
    };
    let size = *before("Tf", 1)?.first()?;
    let size = clean_size(size).ok()? as f32;
    let color = before("rg", 3)?;
    let color = [color[0], color[1], color[2]].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
    let r = dict.get::<hayro_syntax::object::Rect>(b"Rect")?;
    let bounds = [
        r.x0.min(r.x1),
        r.y0.min(r.y1),
        r.x0.max(r.x1),
        r.y0.max(r.y1),
    ];
    let (cos, sin) = match dict.get::<i32>(b"Rotate").unwrap_or(0).rem_euclid(360) {
        90 => (0.0, 1.0),
        180 => (-1.0, 0.0),
        270 => (0.0, -1.0),
        _ => (1.0, 0.0),
    };
    let turned = [0.0, 0.0, cos, sin, 0.0, 0.0, 0.0, 0.0];
    Some((size, color, along(&[turned], bounds)))
}

/// Writes the boxes of one save, all with the same font.
#[derive(Default)]
pub(super) struct Writer {
    font: Option<TextFont>,
}

impl Writer {
    /// Put the look of `mark`, with letters of this size, into `d`.
    pub(super) fn show(
        &mut self,
        d: &mut PdfVal,
        mark: &NewMark,
        size: f32,
        builder: &mut PdfBuilder,
    ) -> Result<()> {
        let size = clean_size(size)?;
        let quad = mark.quads[0];
        let (wide, high) = (
            width_of(&quad),
            (quad[4] - quad[0]).hypot(quad[5] - quad[1]),
        );
        let font = match &mut self.font {
            Some(font) => font,
            none => none.insert(TextFont::new(builder, ARABIC_FONT)?),
        };
        let rtl = reads_right_to_left(&mark.text);
        let [r, g, b] = mark.color.map(|c| f64::from(c) / 255.0);
        let color = format!("{r:.4} {g:.4} {b:.4} rg");
        let mut content = format!("q {color}\n");
        for (i, line) in lines(font, &mark.text, size, wide)?.iter().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let x = if rtl {
                wide - PAD - font.width(line)? * size
            } else {
                PAD
            };
            let y = high - PAD - size * (FOOT + STEP * i as f64);
            content.push_str(&font.line(line, size, x, y)?);
            content.push('\n');
        }
        content.push('Q');
        let (name, object) = font.resource();
        let fonts = PdfVal::Dict(vec![(name.as_bytes().to_vec(), PdfVal::obj_ref(object))]);
        let (cos, sin) = direction(&quad);
        let ap = builder.try_add_object(PdfVal::Stream {
            dict: vec![
                (b"Type".to_vec(), PdfVal::name(b"XObject")),
                (b"Subtype".to_vec(), PdfVal::name(b"Form")),
                (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, wide, high)),
                (
                    b"Matrix".to_vec(),
                    PdfVal::Array([cos, sin, -sin, cos, 0.0, 0.0].map(PdfVal::Real).to_vec()),
                ),
                (
                    b"Resources".to_vec(),
                    PdfVal::Dict(vec![(b"Font".to_vec(), fonts)]),
                ),
            ],
            data: content.into_bytes(),
        })?;
        let [x0, y0, x1, y1] = quads_bounds(&mark.quads);
        let turn = match (cos, sin) {
            (c, _) if c < 0.0 => 180,
            (_, s) if s > 0.0 => 90,
            (_, s) if s < 0.0 => 270,
            _ => 0,
        };
        d.dict_set(b"Rect", PdfVal::rect(x0, y0, x1, y1));
        d.dict_set(b"Rotate", PdfVal::Int(turn));
        // For apps that draw the text anew when it is changed there.
        d.dict_set(
            b"DA",
            PdfVal::Str(format!("{color} /Helv {size} Tf").into_bytes()),
        );
        d.dict_set(b"Q", PdfVal::Int(if rtl { 2 } else { 0 }));
        d.dict_set(b"Contents", PdfVal::text_str(&mark.text));
        d.dict_set(
            b"AP",
            PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap))]),
        );
        // Another app may have added its own version of the text.
        d.dict_remove(b"RC");
        d.dict_remove(b"AS");
        Ok(())
    }

    /// A new box.
    pub(super) fn annotation(
        &mut self,
        mark: &NewMark,
        size: f32,
        id: u64,
        page: (u32, u16),
        builder: &mut PdfBuilder,
    ) -> Result<PdfVal> {
        let mut d = PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Annot")),
            (b"Subtype".to_vec(), PdfVal::name(b"FreeText")),
            (b"IT".to_vec(), PdfVal::name(b"FreeTextTypeWriter")),
            (b"F".to_vec(), PdfVal::Int(4)),
            (b"P".to_vec(), PdfVal::Ref(page.0, page.1)),
            (
                b"NM".to_vec(),
                PdfVal::text_str(&format!("{NAME}{}-{id}", mark.date)),
            ),
            (
                b"BS".to_vec(),
                PdfVal::Dict(vec![(b"W".to_vec(), PdfVal::Int(0))]),
            ),
        ]);
        if !mark.author.is_empty() {
            d.dict_set(b"T", PdfVal::text_str(&mark.author));
        }
        if !mark.date.is_empty() {
            d.dict_set(b"M", PdfVal::text_str(&mark.date));
            d.dict_set(b"CreationDate", PdfVal::text_str(&mark.date));
        }
        self.show(&mut d, mark, size, builder)?;
        Ok(d)
    }

    /// Write the font once every box is known.
    pub(super) fn finish(self, builder: &mut PdfBuilder) -> Result<()> {
        self.font.map_or(Ok(()), |font| font.finish(builder))
    }
}

impl EditSession {
    /// Type `text` onto the page at `index` as an undoable edit. `quad` says where it begins and
    /// how wide it may be, as the page is shown; [`measure_text`] tells how much it needs.
    #[allow(clippy::too_many_arguments)]
    pub fn add_text(
        &mut self,
        index: usize,
        quad: Quad,
        text: &str,
        size: f32,
        color: [u8; 3],
        author: &str,
        date: &str,
    ) -> Result<MarkId> {
        let (text, quad) = checked(text, quad, size)?;
        let mark = NewMark {
            kind: MarkKind::TextBox,
            quads: vec![quad],
            color,
            text,
            author: author.into(),
            date: date.into(),
        };
        self.add_any(index, mark, None, Some(clean_size(size)? as f32))
    }

    /// Change text that was typed with this app: its words, size, colour and place. Returns
    /// whether anything changed.
    pub fn change_text(
        &mut self,
        id: MarkId,
        quad: Quad,
        text: &str,
        size: f32,
        color: [u8; 3],
        date: &str,
    ) -> Result<bool> {
        let old = self
            .find_mark(id)
            .ok_or_else(|| Error::InvalidPdf("that comment no longer exists".into()))?;
        let (Some(was), true) = (old.size, old.can_edit_text && old.can_move) else {
            return Err(Error::InvalidPdf("that text is locked".into()));
        };
        let size = clean_size(size)? as f32;
        // The page may have been turned since. The writing keeps its direction on the paper.
        let quad = along(&old.quads, quads_bounds(&[quad]));
        let (text, quad) = checked(text, quad, size)?;
        if same(&old, &text, &quad) && was == size && old.color == Some(color) {
            return Ok(false);
        }
        self.ensure_markable(id.source)?;
        self.push_undo_checkpoint();
        let marks = std::sync::Arc::make_mut(&mut self.current.marks);
        match id.mark {
            MarkRef::New(n) => {
                if let Some(a) = marks.added.iter_mut().find(|a| a.id == n) {
                    a.mark.quads = vec![quad];
                    a.mark.text = text;
                    a.mark.color = color;
                    a.mark.date = date.to_string();
                    a.typed = Some(size);
                }
            }
            MarkRef::Existing(n) => {
                let c = marks.changed.entry((id.source, id.page, n)).or_default();
                c.quad = Some(quad);
                c.text = Some(text);
                c.color = Some(color);
                c.typed = Some(size);
                c.date = date.to_string();
            }
        }
        Ok(true)
    }
}

fn same(old: &Mark, text: &str, quad: &Quad) -> bool {
    let near = |q: &Quad| q.iter().zip(quad).all(|(a, b)| (a - b).abs() < 0.05);
    old.text == text && old.quads.first().is_some_and(near)
}

/// The text as it is kept, and the box as high as it needs to be.
fn checked(text: &str, quad: Quad, size: f32) -> Result<(String, Quad)> {
    let text = clean_text(text);
    if text.trim().is_empty() || quad.iter().any(|v| !v.is_finite()) {
        return Err(Error::InvalidPdf("no text to type".into()));
    }
    if let Some(letter) = untypable_letter(&text)? {
        return Err(Error::InvalidPdf(format!("the font has no {letter:?}")));
    }
    let quad = fitted(quad, &text, clean_size(size)?)?;
    Ok((text, quad))
}
