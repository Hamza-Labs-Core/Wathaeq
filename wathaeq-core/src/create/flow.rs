// SPDX-License-Identifier: MPL-2.0
//! A common layout pass for Markdown and XHTML. Work in points, with one
//! embedded subset and one ToUnicode mapping for the entire publication.
use super::Book;
use crate::overlay::form_text::TextFont;
use crate::publication::{invalid, limit};
use crate::{decode_image, paragraph_from_right, BookmarkSpec, Limits, PdfVal as V, Result};
use std::collections::HashMap;
use std::fmt::Write;

const WIDTH: f64 = 595.;
const HEIGHT: f64 = 842.;
const MARGIN: f64 = 48.;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Style {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub quote: bool,
    pub heading: usize,
    pub rtl: Option<bool>,
}
impl Style {
    fn size(self) -> f64 {
        match self.heading {
            1 => 24.,
            2 => 21.,
            3 => 18.,
            4 => 16.,
            5 | 6 => 14.,
            _ if self.code => 11.,
            _ => 13.,
        }
    }
}
#[derive(Default)]
pub(crate) struct Info {
    pub title: String,
    pub author: String,
    pub language: String,
    pub rtl: Option<bool>,
}
#[derive(Default)]
struct Line {
    runs: Vec<(Style, String)>,
    width: f64,
    size: f64,
    bytes: usize,
}
impl Line {
    fn push(&mut self, style: Style, text: &str, width: f64) {
        if let Some((_, run)) = self.runs.last_mut().filter(|(s, _)| *s == style) {
            run.push_str(text)
        } else {
            self.runs.push((style, text.to_owned()))
        }
        self.bytes += text.len();
        self.width += width;
        self.size = self.size.max(style.size());
    }
}

pub(crate) struct Flow {
    book: Book,
    font: TextFont,
    ops: String,
    images: Vec<(Vec<u8>, V)>,
    has_text: bool,
    top: f64,
    budget: usize,
    words: HashMap<String, f64>,
    runs: Vec<(Style, String)>,
    space: bool,
    pub info: Info,
    pub headings: Vec<BookmarkSpec>,
    pub anchors: HashMap<String, usize>,
    pending: Vec<String>,
}

impl Flow {
    pub fn new(limits: Limits) -> Result<Self> {
        if limits.max_page_dim_pt < HEIGHT as f32 {
            return Err(limit());
        }
        let mut book = Book::new(limits)?;
        let font = TextFont::new(&mut book.pdf, crate::shaping::ARABIC_FONT)?;
        Ok(Self {
            book,
            font,
            ops: String::new(),
            images: vec![],
            has_text: false,
            top: MARGIN,
            budget: limits.max_total_decompressed_bytes,
            words: HashMap::new(),
            runs: vec![],
            space: false,
            info: Info::default(),
            headings: vec![],
            anchors: HashMap::new(),
            pending: vec![],
        })
    }
    pub fn anchor(&mut self, id: String) -> Result<()> {
        if self.pending.len() + self.anchors.len() >= 100_000 || id.len() > 2048 {
            return Err(limit());
        }
        self.pending.push(id);
        Ok(())
    }
    fn advance(&mut self, height: f64) -> Result<()> {
        if self.top + height > HEIGHT - MARGIN {
            self.page()?
        }
        if self.book.kids.len() >= self.book.limits.max_pages {
            return Err(limit());
        }
        for id in self.pending.drain(..) {
            self.anchors.entry(id).or_insert(self.book.kids.len());
        }
        Ok(())
    }
    pub fn end_chapter(&mut self) -> Result<()> {
        self.flush()?;
        // Preserve an empty spine item and its destination, even when the
        // original PDF page had no text or painted raster images.
        if self.ops.is_empty() {
            self.advance(0.)?;
            self.ops.push_str("q Q\n");
        }
        self.page()
    }

    fn page(&mut self) -> Result<()> {
        if self.ops.is_empty() {
            return Ok(());
        }
        if self.ops.len() > self.book.limits.max_stream_bytes {
            return Err(limit());
        }
        self.budget = self.budget.checked_sub(self.ops.len()).ok_or_else(limit)?;
        let mut resources = V::Dict(vec![]);
        if self.has_text {
            resources.dict_set(b"Font", self.font.resources());
            self.has_text = false;
        }
        if !self.images.is_empty() {
            resources.dict_set(b"XObject", V::Dict(std::mem::take(&mut self.images)))
        }
        self.book.page(
            (WIDTH as f32, HEIGHT as f32),
            resources,
            std::mem::take(&mut self.ops).into_bytes(),
        )?;
        self.top = MARGIN;
        Ok(())
    }
    pub fn image(&mut self, bytes: &[u8]) -> Result<()> {
        self.flush()?;
        let pic = decode_image(bytes, self.book.limits)?;
        let cost = pic.raw_jpeg.as_ref().map_or_else(
            || pic.pixels.len() + pic.alpha.as_ref().map_or(0, Vec::len),
            Vec::len,
        );
        self.budget = self.budget.checked_sub(cost).ok_or_else(limit)?;
        let (w, h) = (f64::from(pic.width), f64::from(pic.height));
        let scale = ((WIDTH - 2. * MARGIN) / w)
            .min((HEIGHT - 2. * MARGIN) / h)
            .min(1.);
        let (w, h) = (w * scale, h * scale);
        self.advance(h)?;
        let id = self
            .book
            .pdf
            .embed_image_with_limits(&pic, self.book.limits)?;
        let key = format!("Pic{}", self.images.len());
        writeln!(
            self.ops,
            "q {w:.3} 0 0 {h:.3} {:.3} {:.3} cm /{key} Do Q",
            (WIDTH - w) * 0.5,
            HEIGHT - self.top - h
        )
        .unwrap();
        self.images.push((key.into_bytes(), V::obj_ref(id)));
        self.top += h + 8.;
        Ok(())
    }
    pub fn text(&mut self, style: Style, s: &str) {
        if s.is_empty() {
            return;
        }
        if self.runs.last().is_none_or(|(last, _)| *last != style) {
            self.runs.push((style, String::new()))
        }
        let out = &mut self.runs.last_mut().unwrap().1;
        for ch in s.chars() {
            if !style.code && ch.is_whitespace() {
                self.space = true;
                continue;
            }
            if self.space {
                out.push(' ');
                self.space = false
            }
            match ch {
                '\t' => out.push_str("    "),
                '\n' => out.push('\n'),
                _ if !ch.is_control() => out.push(ch),
                _ => {}
            }
        }
    }
    // Missing glyphs in a decorative symbol should not discard the book.
    // Bound each fallback pass to a line and retain the source in ActualText.
    fn substitute(&self, text: &str) -> String {
        text.chars()
            .map(|ch| {
                if !ch.is_ascii() && self.font.width(ch.encode_utf8(&mut [0; 4])).is_err() {
                    '?'
                } else {
                    ch
                }
            })
            .collect()
    }
    fn measure(&mut self, word: &str) -> Result<f64> {
        if let Some(w) = self.words.get(word) {
            return Ok(*w);
        }
        let width = self
            .font
            .width(word)
            .or_else(|_| self.font.width(&self.substitute(word)))?;
        if word.len() < 48 && self.words.len() < 8192 {
            self.words.insert(word.into(), width);
        }
        Ok(width)
    }
    fn draw(&mut self, line: &mut Line, rtl: bool, indent: f64) -> Result<()> {
        let height = line.size.max(11.) * 1.6;
        self.advance(height)?;
        let mut x = if rtl {
            WIDTH - MARGIN - indent - line.width
        } else {
            MARGIN + indent
        };
        let y = HEIGHT - self.top - height * 0.72;
        if rtl {
            line.runs.reverse()
        }
        for (style, text) in line.runs.drain(..) {
            let size = style.size();
            let wide = self.measure(&text)? * size;
            let shear = if style.italic { "0.18" } else { "0" };
            let bold = if style.bold || style.heading > 0 {
                "0.38 w BT 2 Tr ET "
            } else {
                ""
            };
            if style.code {
                writeln!(
                    self.ops,
                    "q 0.94 g {x:.3} {:.3} {wide:.3} {height:.3} re f Q",
                    y - size * 0.4
                )
                .unwrap()
            }
            self.has_text = true;
            let ops = match self.font.line(&mut self.book.pdf, &text, size, 0., 0.) {
                Ok(ops) => ops,
                Err(error) => {
                    let substitute = self.substitute(&text);
                    if substitute == text {
                        return Err(error);
                    }
                    let ops = self
                        .font
                        .line(&mut self.book.pdf, &substitute, size, 0., 0.)?;
                    let actual = crate::marks::exchange::hex(&text);
                    format!("/Span <</ActualText {actual}>> BDC\n{ops}EMC\n")
                }
            };
            writeln!(self.ops, "q {bold}1 0 {shear} 1 {x:.3} {y:.3} cm\n{ops}Q").unwrap();
            x += wide;
        }
        self.top += height;
        *line = Line::default();
        Ok(())
    }
    pub fn flush(&mut self) -> Result<()> {
        self.space = false;
        let runs = std::mem::take(&mut self.runs);
        let Some(&(style, _)) = runs.iter().find(|(_, s)| !s.trim().is_empty()) else {
            return Ok(());
        };
        let rtl = style
            .rtl
            .or_else(|| runs.iter().find_map(|(_, s)| paragraph_from_right(s)))
            .unwrap_or(false);
        let indent = if style.quote || style.code { 20. } else { 0. };
        let max = WIDTH - 2. * (MARGIN + indent);
        if style.heading > 0 {
            self.advance(style.size() * 1.6 + 24.)?;
            let title = runs.iter().map(|(_, s)| s.as_str()).collect::<String>();
            if self.headings.len() >= self.book.limits.max_outline_items
                || title.len() > self.book.limits.max_string_bytes
            {
                return Err(limit());
            }
            self.headings.push(BookmarkSpec {
                title: title.trim().into(),
                page: self.book.kids.len(),
                depth: style.heading - 1,
            });
        }
        let mut line = Line::default();
        for (style, run) in runs {
            let size = style.size();
            for part in run.split_inclusive([' ', '\n']) {
                let mut word = part.trim_end_matches('\n');
                if line.runs.is_empty() && !style.code {
                    word = word.trim_start()
                }
                while !word.is_empty() {
                    // Limit shaping work even for a single unbroken paragraph or URL.
                    let mut end = word.floor_char_boundary(256);
                    let mut width = self.measure(&word[..end])? * size;
                    if line.width + width > max && !line.runs.is_empty() {
                        self.draw(&mut line, rtl, indent)?;
                    }
                    while width > max {
                        let next = word.floor_char_boundary(end / 2);
                        if next == 0 {
                            return Err(limit());
                        }
                        end = next;
                        width = self.measure(&word[..end])? * size;
                    }
                    line.push(style, &word[..end], width);
                    word = &word[end..];
                    if !word.is_empty() || line.runs.len() >= 256 || line.bytes >= 2048 {
                        self.draw(&mut line, rtl, indent)?;
                    }
                }
                if part.ends_with('\n') {
                    self.draw(&mut line, rtl, indent)?;
                }
            }
        }
        if !line.runs.is_empty() {
            self.draw(&mut line, rtl, indent)?
        }
        self.top += 6.;
        Ok(())
    }
    pub fn finish(mut self, toc: Vec<BookmarkSpec>) -> Result<Vec<u8>> {
        self.flush()?;
        self.page()?;
        if self.book.kids.is_empty() {
            return Err(invalid());
        }
        self.font.finish(&mut self.book.pdf)?;
        let marks = if toc.is_empty() { self.headings } else { toc };
        let info = self.info;
        self.book.finish_with(|pdf, kids, catalog| {
            let ids = kids.iter().filter_map(V::as_ref_num).collect::<Vec<_>>();
            if let Some(id) = crate::pages::build_outlines(pdf, &marks, &ids) {
                catalog.dict_set(b"Outlines", V::obj_ref(id));
            }
            if !info.language.is_empty() {
                catalog.dict_set(b"Lang", V::text_str(&info.language));
            }
            if let Some(rtl) = info.rtl {
                catalog.dict_set(
                    b"ViewerPreferences",
                    V::Dict(vec![(
                        b"Direction".to_vec(),
                        V::name(if rtl { b"R2L" } else { b"L2R" }),
                    )]),
                );
            }
            let mut fields = V::Dict(vec![]);
            if !info.title.is_empty() {
                fields.dict_set(b"Title", V::text_str(&info.title))
            }
            if !info.author.is_empty() {
                fields.dict_set(b"Author", V::text_str(&info.author))
            }
            let id = pdf.add_object(fields);
            pdf.set_info_id(Some(id));
        })
    }
}
