// SPDX-License-Identifier: MPL-2.0
//! Editable, offline Office Open XML. One logical reading and one geometry
//! pass feed the three writers. No macros, external relationships or formulas.

pub(super) mod epub;
mod slides;
mod word;
mod workbook;

use crate::{Document, Error, Limits, PageInfo, PageText, Rect, Result};
use hayro_interpret::{
    font::GlyphRun,
    interpret_page,
    kurbo::{BezPath, Rect as Box2},
    util::TransformExt,
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask,
};
use std::io::{Cursor, Write};
use unicode_bidi::{bidi_class, BidiClass};
use zip::{write::SimpleFileOptions, ZipWriter};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OfficeFormat {
    Word,
    Excel,
    PowerPoint,
}

impl OfficeFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Word => "docx",
            Self::Excel => "xlsx",
            Self::PowerPoint => "pptx",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Word, Self::Excel, Self::PowerPoint]
            .into_iter()
            .find(|f| s.eq_ignore_ascii_case(f.extension()))
    }
}

const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const DRAW: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;

fn escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' | '\n' | '\r' => out.push(c),
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => out.push('\u{fffd}'),
            _ => out.push(c),
        }
    }
    out
}

fn rtl(s: &str) -> bool {
    s.chars()
        .map(|c| match bidi_class(c) {
            BidiClass::R | BidiClass::AL => 1,
            BidiClass::L => -1,
            _ => 0,
        })
        .sum::<i64>()
        > 0
}

fn limit() -> Error {
    Error::BudgetExceeded("Office export exceeds the output or worksheet limits".into())
}

struct Package {
    zip: ZipWriter<Cursor<Vec<u8>>>,
    types: String,
    remaining: usize,
}

fn relationship(id: usize, kind: &str, target: &str) -> String {
    format!(r#"<Relationship Id="rId{id}" Type="{REL}/{kind}" Target="{target}"/>"#)
}

impl Package {
    fn bytes(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len() + path.len() * 2 + 128)
            .ok_or_else(limit)?;
        self.zip
            .start_file(
                path,
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
            )
            .map_err(|_| limit())?;
        self.zip.write_all(bytes).map_err(|_| limit())
    }
    fn xml(&mut self, path: &str, kind: &str, body: &str) -> Result<()> {
        if !kind.is_empty() {
            self.types.push_str(&format!(r#"<Override PartName="/{path}" ContentType="application/vnd.openxmlformats-officedocument.{kind}+xml"/>"#));
        }
        self.bytes(path, format!("{XML}{body}").as_bytes())
    }
    fn relationships(&mut self, path: &str, body: &str) -> Result<()> {
        self.xml(path,"",&format!(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{body}</Relationships>"#))
    }
    fn picture(&mut self, folder: &str, p: &Picture, id: usize) -> Result<String> {
        let path = format!("media/image{id}.{}", p.ext);
        self.bytes(&format!("{folder}/{path}"), &p.bytes)?;
        Ok(path)
    }
}

#[derive(Clone)]
struct Cell {
    text: String,
    rect: Rect,
}
struct Block {
    rows: Vec<Vec<Cell>>,
    rect: Rect,
    heading: bool,
    size: f32,
}
struct Picture {
    rect: Rect,
    bytes: Vec<u8>,
    ext: &'static str,
}
struct Page {
    info: PageInfo,
    blocks: Vec<Block>,
    pictures: Vec<Picture>,
    rtl: bool,
}

fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect {
        x,
        y,
        w: (a.x + a.w).max(b.x + b.w) - x,
        h: (a.y + a.h).max(b.y + b.h) - y,
    }
}

fn lines(page: &PageText) -> Vec<Vec<Cell>> {
    let mut result: Vec<Vec<Cell>> = Vec::new();
    let mut start = 0;
    let mut glyphs = page.glyphs.iter().peekable();
    for line in page.text.split_inclusive('\n') {
        let end = start + line.len();
        let mut cells = Vec::new();
        let mut bounds: Option<Rect> = None;
        let mut last = None::<Rect>;
        let mut begin = start;
        let mut last_end = start;
        while let Some(g) = glyphs.next_if(|g| g.byte_start < end) {
            let r = g.rect;
            if page.text[g.byte_start..g.byte_end].trim().is_empty() {
                continue;
            }
            if let Some(prev) = last {
                let gap = (r.x - prev.x - prev.w).max(prev.x - r.x - r.w);
                if gap > prev.h.max(r.h).max(6.) * 1.25
                    || page
                        .text
                        .get(last_end..g.byte_start)
                        .is_some_and(|s| s.contains('\t'))
                {
                    if let Some(rect) = bounds.take() {
                        cells.push(Cell {
                            text: page.text[begin..g.byte_start].trim().into(),
                            rect,
                        });
                        begin = g.byte_start;
                    }
                }
            }
            last = Some(r);
            last_end = g.byte_end;
            bounds = Some(bounds.map_or(r, |b| union(b, r)));
        }
        if let Some(rect) = bounds {
            cells.push(Cell {
                text: page.text[begin..end].trim().into(),
                rect,
            });
        } else if !line.trim().is_empty() {
            cells.push(Cell {
                text: line.trim().into(),
                rect: Rect {
                    x: 0.,
                    y: result.len() as f32 * 14.,
                    w: 200.,
                    h: 12.,
                },
            });
        }
        start = end;
        if !cells.is_empty() {
            result.push(cells);
        }
    }
    result.sort_by(|a, b| a[0].rect.y.total_cmp(&b[0].rect.y));
    let mut joined: Vec<Vec<Cell>> = Vec::new();
    for cells in result {
        if let Some(last) = joined.last_mut() {
            let (a, b) = (last[0].rect, cells[0].rect);
            if (a.y - b.y).abs() < a.h.min(b.h) * 0.4 {
                last.extend(cells);
                continue;
            }
        }
        joined.push(cells);
    }
    for row in &mut joined {
        row.sort_by(|a, b| a.rect.x.total_cmp(&b.rect.x));
    }
    joined
}

fn blocks(page: &PageText) -> Vec<Block> {
    let lines = lines(page);
    let mut sizes: Vec<_> = lines.iter().map(|line| line[0].rect.h.max(6.)).collect();
    sizes.sort_by(f32::total_cmp);
    let body = sizes
        .get(sizes.len().saturating_sub(1) / 2)
        .copied()
        .unwrap_or(12.);
    let mut out: Vec<Block> = Vec::new();
    for cells in lines {
        let rect = cells.iter().fold(cells[0].rect, |b, c| union(b, c.rect));
        let size = rect.h.clamp(6., 96.);
        let heading = cells.len() == 1 && size > body * 1.24;
        if let Some(previous) = out.last_mut() {
            let a = previous.rect;
            let gap = rect.y - a.y - a.h;
            let first = &mut previous.rows[0];
            if cells.len() > 1
                && cells.len() == first.len()
                && gap < size * 1.8
                && cells.iter().zip(first.iter()).all(|(x, y)| {
                    (x.rect.x - y.rect.x).abs() < size
                        || (x.rect.x + x.rect.w - y.rect.x - y.rect.w).abs() < size
                })
            {
                previous.rect = union(a, rect);
                previous.rows.push(cells);
                continue;
            }
            if cells.len() == 1
                && first.len() == 1
                && !heading
                && !previous.heading
                && gap < 0.85 * size
                && gap > -0.55 * size
                && (previous.size - size).abs() < size * 0.3
                && ((a.x - rect.x).abs() < size * 2.5
                    || (a.x + a.w - rect.x - rect.w).abs() < size * 2.5)
            {
                let text = &mut first[0].text;
                text.push(' ');
                text.push_str(&cells[0].text);
                previous.rect = union(a, rect);
                continue;
            }
        }
        out.push(Block {
            rect,
            size,
            heading,
            rows: vec![cells],
        });
    }
    out
}

// Decode only images actually painted by the interpreter, in placement order.
// Resource order is unrelated to drawing order and includes unused objects.
struct Pictures<'a> {
    limits: Limits,
    page: usize,
    decoded: &'a mut usize,
    items: Vec<Picture>,
    failure: Option<Error>,
}
impl Device<'_> for Pictures<'_> {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'_>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_glyph_run(&mut self, _: &GlyphRun<'_, '_>, _: DrawProps<'_>, _: &DrawMode) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
    fn draw_image(&mut self, image: Image<'_, '_>, props: ImageDrawProps<'_>) {
        if self.failure.is_some() {
            return;
        }
        let Image::Raster(image) = image else { return };
        let b = props.transform.transform_rect_bbox(Box2::new(
            0.,
            0.,
            image.width().into(),
            image.height().into(),
        ));
        let rect = Rect {
            x: b.x0 as f32,
            y: b.y0 as f32,
            w: b.width() as f32,
            h: b.height() as f32,
        };
        match super::decode_pdf_image_stream(
            image.stream(),
            self.page,
            "Image",
            self.limits,
            self.decoded,
        ) {
            Ok(Some(pic)) => {
                let ext = if pic.format == crate::ImageFormat::Jpeg {
                    "jpeg"
                } else {
                    "png"
                };
                self.items.push(Picture {
                    rect,
                    ext,
                    bytes: pic.bytes,
                });
            }
            Ok(None) => {}
            Err(e) => self.failure = Some(e),
        }
    }
}

fn read(doc: &Document, info: PageInfo, decoded: &mut usize, pictures: bool) -> Result<Page> {
    let text = doc.page_text(info.index)?;
    if text.truncated {
        return Err(limit());
    }
    let mut device = Pictures {
        limits: doc.limits(),
        page: info.index,
        decoded,
        items: vec![],
        failure: None,
    };
    if pictures {
        let page = &doc.raw_pdf().pages()[info.index];
        if super::preflight_page(page, doc.limits(), None)?.has_render_violation() {
            return Err(limit());
        }
        let cache = InterpreterCache::new();
        let mut context = Context::new(
            page.initial_transform(true).to_kurbo(),
            Box2::new(0., 0., info.width.into(), info.height.into()),
            &cache,
            page.xref(),
            InterpreterSettings::default(),
        );
        interpret_page(page, &mut context, &mut device);
        if let Some(e) = device.failure {
            return Err(e);
        }
    }
    Ok(Page {
        info,
        blocks: blocks(text),
        pictures: device.items,
        rtl: rtl(&text.text),
    })
}

/// Export all pages in reading order. Protected source permissions remain binding.
#[tracing::instrument(skip(doc), fields(pages = doc.page_count()))]
pub fn export_office(doc: &Document, format: OfficeFormat) -> Result<Vec<u8>> {
    crate::pages::ensure_not_truncated(doc, "export to Office")?;
    if doc
        .security_report()
        .encryption
        .binding()
        .is_some_and(|p| p & 16 == 0)
    {
        return Err(Error::EncryptionUnsupported("copying is restricted".into()));
    }
    let mut decoded = 0;
    let pages = doc
        .pages()
        .iter()
        .map(|p| read(doc, *p, &mut decoded, format != OfficeFormat::Excel));
    let first = *doc.pages().first().ok_or_else(limit)?;
    write_package(
        format,
        first,
        doc.limits().max_total_decompressed_bytes,
        pages,
    )
}

fn write_package(
    format: OfficeFormat,
    first: PageInfo,
    remaining: usize,
    pages: impl Iterator<Item = Result<Page>>,
) -> Result<Vec<u8>> {
    let mut package = Package {
        zip: ZipWriter::new(Cursor::new(Vec::new())),
        remaining,
        types: r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Default Extension="jpeg" ContentType="image/jpeg"/>"#.into()
    };
    let target = match format {
        OfficeFormat::Word => {
            word::write(&mut package, pages)?;
            "word/document.xml"
        }
        OfficeFormat::Excel => {
            workbook::write(&mut package, pages)?;
            "xl/workbook.xml"
        }
        OfficeFormat::PowerPoint => {
            slides::write(&mut package, pages, first)?;
            "ppt/presentation.xml"
        }
    };
    package.relationships("_rels/.rels", &relationship(1, "officeDocument", target))?;
    package.types.push_str("</Types>");
    let types = std::mem::take(&mut package.types);
    package.xml("[Content_Types].xml", "", &types)?;
    Ok(package.zip.finish().map_err(|_| limit())?.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn example(format: OfficeFormat, part: &str) -> String {
        let mut text = PageText::default();
        for (s, x, y, h) in [
            ("Heading", 0., 0., 20.),
            ("First", 0., 30., 10.),
            ("paragraph", 0., 43., 10.),
            ("=A1&B1", 0., 80., 10.),
            ("42", 120., 80., 10.),
            ("007", 0., 96., 10.),
            ("١٧٫٥", 120., 96., 10.),
        ] {
            if !text.text.is_empty() {
                text.text.push(if x == 0. { '\n' } else { '\t' });
            }
            let byte_start = text.text.len();
            text.text.push_str(s);
            text.glyphs.push(crate::GlyphBox {
                byte_start,
                byte_end: text.text.len(),
                rect: Rect { x, y, w: 50., h },
            });
        }
        let info = PageInfo {
            index: 0,
            width: 595.,
            height: 842.,
            rotation: 0,
        };
        let page = Page {
            info,
            blocks: blocks(&text),
            pictures: vec![],
            rtl: false,
        };
        let bytes = write_package(format, info, 1_000_000, std::iter::once(Ok(page))).unwrap();
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut xml = String::new();
        zip.by_name(part).unwrap().read_to_string(&mut xml).unwrap();
        roxmltree::Document::parse(&xml).unwrap();
        xml
    }

    #[test]
    fn paragraphs_headings_and_aligned_table_cells_stay_editable() {
        let word = example(OfficeFormat::Word, "word/document.xml");
        assert!(word.contains("Heading1") && word.contains("First paragraph"));
        assert_eq!(word.matches("<w:tbl>").count(), 1);
        assert_eq!(word.matches("<w:tr>").count(), 2);
        assert_eq!(word.matches("<w:tc>").count(), 4);
        let slide = example(OfficeFormat::PowerPoint, "ppt/slides/slide1.xml");
        assert_eq!(slide.matches("<p:sp>").count(), 2);
        assert_eq!(slide.matches("<a:tbl>").count(), 1);
        assert_eq!(slide.matches("<a:tc>").count(), 4);
        assert!(slide.contains("First paragraph"));
        let sheet = example(OfficeFormat::Excel, "xl/worksheets/sheet1.xml");
        assert!(sheet.contains(r#"r="B3" t="n"><v>42</v>"#));
        assert!(sheet.contains(r#"r="B4" t="n"><v>17.5</v>"#));
        assert!(!sheet.contains("<f>"));
        let shared = example(OfficeFormat::Excel, "xl/sharedStrings.xml");
        assert!(shared.contains("=A1&amp;B1") && shared.contains("007"));
    }
}
