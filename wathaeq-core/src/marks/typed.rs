// SPDX-License-Identifier: MPL-2.0
//! Text typed straight onto a page, as the free text annotation of the PDF standard. It carries
//! its own look with the font in it, so every reader shows it the same. Boxes made by this app
//! are known by their name and can be changed later; those of other apps stay as they are.

use super::{
    along, direction, quads_bounds, read_text, EditSession, Mark, MarkId, MarkKind, MarkRef,
    NewMark, Quad, MAX_MARK_TEXT,
};
use crate::error::{Error, Result};
use crate::forms::reads_right_to_left;
use crate::limits::Limits;
use crate::overlay::form_text::{self, Ruler, TextFont};
use crate::overlay::wrap::wrap_words;
use crate::shaping::ARABIC_FONT;
use crate::writer::{PdfBuilder, PdfVal};
use hayro_syntax::object::Dict as HDict;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;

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
const LEADER: f64 = 26.0;

pub(super) fn decoration(d: &PdfVal) -> MarkKind {
    if d.dict_get(b"Subtype") == Some(&PdfVal::name(b"Stamp")) {
        MarkKind::Stamp
    } else if d.dict_get(b"IT") == Some(&PdfVal::name(b"FreeTextCallout")) {
        MarkKind::Callout
    } else {
        MarkKind::TextBox
    }
}

/// Stamps that every reader knows by name, with the words on them.
const STAMPS: [(&str, &str); 22] = [
    ("Approved", "Approved"),
    ("Approved", "معتمد"),
    ("Draft", "Draft"),
    ("Draft", "مسودة"),
    ("Confidential", "Confidential"),
    ("Confidential", "سري"),
    ("Final", "Final"),
    ("Final", "نهائي"),
    ("Reviewed", "Reviewed"),
    ("Reviewed", "تمت المراجعة"),
    ("Void", "Void"),
    ("Void", "ملغى"),
    ("AsIs", "As Is"),
    ("Departmental", "Departmental"),
    ("Experimental", "Experimental"),
    ("Expired", "Expired"),
    ("ForComment", "For Comment"),
    ("ForPublicRelease", "For Public Release"),
    ("NotApproved", "Not Approved"),
    ("NotForPublicRelease", "Not For Public Release"),
    ("Sold", "Sold"),
    ("TopSecret", "Top Secret"),
];

pub(super) fn stamp_name(label: &str) -> &'static str {
    let label = label.trim();
    let known = STAMPS.iter().find(|(_, words)| *words == label);
    known.map_or("Custom", |(name, _)| *name)
}

/// The words on a stamp of another app. `None` when only a picture or its own look says them, or
/// when they come with a separate comment that a stamp of this app has no place for.
pub(super) fn stamp_words(name: &str, contents: &str) -> Option<String> {
    let contents = contents.trim();
    if contents.is_empty() {
        let known = STAMPS.iter().find(|(known, _)| *known == name);
        return known.map(|(_, words)| (*words).into());
    }
    (matches!(name, "" | "Custom") || stamp_name(contents) == name).then(|| contents.into())
}

/// The box `r` with its writing turned by so many degrees.
pub(super) fn turned(r: [f64; 4], degrees: i32) -> Quad {
    let (cos, sin) = match degrees.rem_euclid(360) {
        90 => (0.0, 1.0),
        180 => (-1.0, 0.0),
        270 => (0.0, -1.0),
        _ => (1.0, 0.0),
    };
    along(&[[0.0, 0.0, cos, sin, 0.0, 0.0, 0.0, 0.0]], r)
}

/// How far the writing in a box is turned, in degrees.
pub(super) fn turn(quad: &Quad) -> i32 {
    match direction(quad) {
        (c, _) if c < 0.0 => 180,
        (_, s) if s > 0.0 => 90,
        (_, s) if s < 0.0 => 270,
        _ => 0,
    }
}

/// The largest letters with which `text` fits into a box. For a box of this app, these are the
/// letters it was made with.
pub(super) fn size_in(quad: &Quad, text: &str) -> Result<f32> {
    let high = (quad[4] - quad[0]).hypot(quad[5] - quad[1]) - 2.0 * PAD;
    let wide = width_of(quad);
    with_ruler(|ruler| {
        for count in 1..=40usize {
            let size = clean_size((high / (STEP * count as f64)) as f32)?;
            let size = (size * 100.0).round() / 100.0;
            let lines = lines(&|piece: &str| ruler.width(piece), text, size, wide)?;
            if lines.len() <= count || size <= f64::from(TEXT_SIZES.0) {
                return Ok(size as f32);
            }
        }
        Ok(TEXT_SIZES.0)
    })
}

/// Clean the words of a new box and make it as high as they need. Returns the size of its letters.
pub(super) fn label(mark: &mut NewMark, size: f32) -> Result<f32> {
    if !matches!(
        mark.kind,
        MarkKind::TextBox | MarkKind::Callout | MarkKind::Stamp
    ) || mark.quads.len() != 1
    {
        return Err(Error::InvalidPdf("expected a single text box".into()));
    }
    let (text, quad) = checked(&mark.text, mark.quads[0], size, mark.kind)?;
    mark.text = text;
    mark.quads = vec![quad];
    Ok(clean_size(size)? as f32)
}

/// Measure with the font of typed text. It is read once on each thread, because this is asked
/// after every key.
fn with_ruler<T>(ask: impl FnOnce(&Ruler<'static>) -> Result<T>) -> Result<T> {
    thread_local! {
        static RULER: OnceCell<Result<Ruler<'static>>> = const { OnceCell::new() };
    }
    RULER.with(|ruler| {
        let ruler = ruler.get_or_init(|| Ruler::new(ARABIC_FONT));
        ask(ruler.as_ref().map_err(Error::clone)?)
    })
}

/// How often this thread has read a whole font. For tests.
#[doc(hidden)]
pub fn fonts_read() -> usize {
    form_text::fonts_read()
}

/// The letters that cannot be typed onto a page, because the font of this app lacks them. Each
/// comes once, in the order of the text.
pub fn untypable_letters(text: &str) -> Result<Vec<char>> {
    with_ruler(|ruler| Ok(ruler.lacking(&spaced(text))))
}

/// `text` as it is typed onto a page: every kind of line break is a new line, and there are no
/// control characters.
pub fn typed_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace(
            ['\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'],
            "\n",
        )
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
}

/// The width and height that `text` takes, in points. Lines are broken where they would get
/// wider than `limit`.
pub fn measure_text(text: &str, size: f32, limit: Option<f32>) -> Result<(f32, f32)> {
    let size = clean_size(size)?;
    let limit = limit.map_or(f64::INFINITY, f64::from);
    with_ruler(|ruler| measured(ruler, text, size, limit))
}

fn measured(ruler: &Ruler<'_>, text: &str, size: f64, limit: f64) -> Result<(f32, f32)> {
    // Most words of a long text come more than once.
    let known: RefCell<HashMap<String, f64>> = RefCell::default();
    let width = |piece: &str| -> Result<f64> {
        if let Some(wide) = known.borrow().get(piece) {
            return Ok(*wide);
        }
        let wide = ruler.width(piece)?;
        known.borrow_mut().insert(piece.to_string(), wide);
        Ok(wide)
    };
    let lines = lines(&width, text, size, limit)?;
    let space = width(" ")?;
    let mut widest = 0.0f64;
    for line in &lines {
        // As the lines are broken: word by word.
        let mut wide = 0.0;
        for (i, word) in line.split(' ').enumerate() {
            wide += if i > 0 { space } else { 0.0 };
            wide += if word.is_empty() { 0.0 } else { width(word)? };
        }
        let whole = if line.is_empty() { 0.0 } else { width(line)? };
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
fn lines(
    width: &dyn Fn(&str) -> Result<f64>,
    text: &str,
    size: f64,
    wide: f64,
) -> Result<Vec<String>> {
    // A hair more, for boxes that went through a file with rounded numbers.
    let limit = ((wide - 2.0 * PAD) / size).max(0.5) + 0.01;
    wrap_words(&spaced(text), limit, |piece| {
        if piece.is_empty() {
            Ok(0.0)
        } else {
            width(piece)
        }
    })
}

/// How long the upper side of a box is.
fn width_of(quad: &Quad) -> f64 {
    (quad[2] - quad[0]).hypot(quad[3] - quad[1])
}

/// The same box as high as its text, with the upper side where it was.
fn fitted(quad: Quad, text: &str, size: f64, kind: MarkKind) -> Result<Quad> {
    let wide = width_of(&quad);
    let lines = with_ruler(|ruler| lines(&|piece: &str| ruler.width(piece), text, size, wide))?;
    let high = height(lines.len(), size)
        + if kind == MarkKind::Callout {
            LEADER
        } else {
            0.
        };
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
    let degrees = dict.get::<i32>(b"Rotate").unwrap_or(0);
    Some((size, color, turned(bounds, degrees)))
}

/// Writes the boxes of one save, all with the same font.
#[derive(Default)]
pub(super) struct Writer {
    font: Option<TextFont>,
}

impl Writer {
    pub(super) fn font(&mut self, builder: &mut PdfBuilder) -> Result<&mut TextFont> {
        Ok(match &mut self.font {
            Some(font) => font,
            none => none.insert(TextFont::new(builder, ARABIC_FONT)?),
        })
    }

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
        let font = self.font(builder)?;
        let rtl = reads_right_to_left(&mark.text);
        let [r, g, b] = mark.color.map(|c| f64::from(c) / 255.0);
        let color = format!("{r:.4} {g:.4} {b:.4} rg");
        let mut content = format!("q {color}\n");
        let (cos, sin) = direction(&quad);
        if matches!(mark.kind, MarkKind::Stamp | MarkKind::Callout) {
            let bottom = if mark.kind == MarkKind::Callout {
                LEADER
            } else {
                0.
            };
            content.push_str(&format!(
                "{r:.4} {g:.4} {b:.4} RG 1.2 w 1 j 0.7 {:.4} {:.4} {:.4} re S\n",
                bottom + 0.7,
                wide - 1.4,
                high - bottom - 1.4
            ));
            if mark.kind == MarkKind::Stamp {
                d.dict_set(b"Name", PdfVal::name(stamp_name(&mark.text).as_bytes()));
            } else {
                let side = |f: f64| if rtl { wide * (1. - f) } else { wide * f };
                let (tip, knee) = (side(0.05), side(0.36));
                content.push_str(&format!(
                    "{tip:.4} 1 m {knee:.4} 12 l {knee:.4} {LEADER} l S\n"
                ));
                let mut cl = Vec::new();
                for (x, y) in [(tip, 1.), (knee, 12.), (knee, LEADER)] {
                    cl.extend([
                        PdfVal::Real(quad[4] + cos * x - sin * y),
                        PdfVal::Real(quad[5] + sin * x + cos * y),
                    ]);
                }
                d.dict_set(b"CL", PdfVal::Array(cl));
                d.dict_set(b"LE", PdfVal::name(b"None"));
                let rd = [(-sin).max(0.), cos.max(0.), sin.max(0.), (-cos).max(0.)];
                d.dict_set(
                    b"RD",
                    PdfVal::Array(rd.map(|v| PdfVal::Real(v * LEADER)).to_vec()),
                );
                d.dict_set(
                    b"BS",
                    PdfVal::Dict(vec![(b"W".to_vec(), PdfVal::Real(1.2))]),
                );
            }
        }
        let lines = lines(&|piece: &str| font.width(piece), &mark.text, size, wide)?;
        for (i, line) in lines.iter().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let x = if mark.kind == MarkKind::Stamp {
                (wide - font.width(line)? * size) * 0.5
            } else if rtl {
                wide - PAD - font.width(line)? * size
            } else {
                PAD
            };
            let y = high - PAD - size * (FOOT + STEP * i as f64);
            content.push_str(&font.line(builder, line, size, x, y)?);
            content.push('\n');
        }
        content.push('Q');
        let fonts = font.resources();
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
        d.dict_set(b"Rect", PdfVal::rect(x0, y0, x1, y1));
        d.dict_set(b"Rotate", PdfVal::Int(turn(&quad).into()));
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
            (b"Subtype".to_vec(), PdfVal::name(mark.kind.subtype())),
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
        match mark.kind {
            MarkKind::Callout => d.dict_set(b"IT", PdfVal::name(b"FreeTextCallout")),
            MarkKind::TextBox => d.dict_set(b"IT", PdfVal::name(b"FreeTextTypewriter")),
            _ => {}
        }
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
        let mark = NewMark {
            kind: MarkKind::TextBox,
            quads: vec![quad],
            color,
            text: text.into(),
            author: author.into(),
            date: date.into(),
        };
        self.add_label(index, mark, size)
    }

    /// Add a typewriter box, callout or rubber stamp with embedded, shaped text.
    pub fn add_label(&mut self, index: usize, mut mark: NewMark, size: f32) -> Result<MarkId> {
        let size = label(&mut mark, size)?;
        self.add_any(index, mark, None, Some(size), None, None)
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
        let (text, quad) = checked(text, quad, size, old.kind)?;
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
fn checked(text: &str, quad: Quad, size: f32, kind: MarkKind) -> Result<(String, Quad)> {
    let text = typed_text(text);
    if text.trim().is_empty() || quad.iter().any(|v| !v.is_finite()) {
        return Err(Error::InvalidPdf("no text to type".into()));
    }
    if text.chars().count() > MAX_MARK_TEXT {
        return Err(Error::InvalidPdf("the text is too long".into()));
    }
    if let Some(letter) = untypable_letters(&text)?.first() {
        return Err(Error::InvalidPdf(format!("the font has no {letter:?}")));
    }
    let quad = fitted(quad, &text, clean_size(size)?, kind)?;
    Ok((text, quad))
}
