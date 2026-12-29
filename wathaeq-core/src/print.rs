// SPDX-License-Identifier: MPL-2.0
//! Pages of a document on the sheets of a print job: one or more to a side,
//! or folded into a booklet. The pages stay text and shapes.
use crate::export::{
    append_placed_form_ops, compute_booklet_spreads, finish_imposed_sheet,
    page_to_form_xobject_opts, placed_scale, PrintScale,
};
use crate::image_io::ImageColor;
pub use crate::paper::{may_print, NotPrinted, PaperDocument, Rights};
use crate::writer::{PdfBuilder, PdfCopier, PdfVal};
use crate::{Document, Error, Limits, Result};
use std::collections::HashMap;

/// Empty edge of a sheet that holds several pages, and between them, in points.
const GAP: f32 = 12.;

/// How pages are arranged on the sheets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Arrangement {
    /// Each page on its own side.
    #[default]
    Single,
    /// This many on a side: 2, 4, 6, 9 or 16.
    Several(usize),
    /// Two to a side, in the order that folds and staples into a booklet.
    Booklet(Faces),
}

/// The sides of a booklet to print. A printer with one side prints the fronts,
/// and then the backs on the same paper.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Faces {
    #[default]
    Both,
    Fronts,
    Backs,
}

/// What the sheets of a job are like.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SheetOptions {
    /// Width and height, upright. `None` for the size of the pages themselves.
    pub paper: Option<(f32, f32)>,
    /// `None`: as suits the pages.
    pub landscape: Option<bool>,
    pub arrangement: Arrangement,
    /// Pages follow each other from right to left, and a booklet is bound on
    /// the right.
    pub rtl: bool,
}

/// One side of paper.
#[derive(Clone, Debug, PartialEq)]
pub struct Sheet {
    pub size: (f32, f32),
    /// Pages, counted from 0, and the room of each: left, bottom, width and
    /// height in points.
    pub pages: Vec<(usize, [f32; 4])>,
}

fn turned((w, h): (f32, f32), landscape: bool) -> (f32, f32) {
    if landscape {
        (w.max(h), w.min(h))
    } else {
        (w.min(h), w.max(h))
    }
}

/// How many times its own `size` a page is on paper, in this room of a sheet.
pub fn enlargement(size: (f32, f32), room: [f32; 4], scale: PrintScale) -> f32 {
    let [_, _, w, h] = room.map(f64::from);
    let size = (size.0.into(), size.1.into());
    placed_scale(size, (w, h), tile_scale(scale, size, room)) as f32
}

/// Lays the `chosen` pages, whose sizes are in `sizes`, on sheets.
pub fn arrange(sizes: &[(f32, f32)], chosen: &[usize], options: &SheetOptions) -> Vec<Sheet> {
    let size = |page: usize| {
        let (w, h) = sizes.get(page).copied().unwrap_or((612., 792.));
        (w.max(1.), h.max(1.))
    };
    let Some(&first) = chosen.first() else {
        return Vec::new();
    };
    let page = size(first);
    match options.arrangement {
        Arrangement::Single | Arrangement::Several(0 | 1) => chosen
            .iter()
            .map(|&index| {
                let page = size(index);
                // Without a chosen direction the paper lies as the page does.
                let side = options.landscape.unwrap_or(page.0 > page.1);
                let sheet = match (options.paper, options.landscape) {
                    (None, None) => page,
                    (paper, _) => turned(paper.unwrap_or(page), side),
                };
                Sheet {
                    size: sheet,
                    pages: vec![(index, [0., 0., sheet.0, sheet.1])],
                }
            })
            .collect(),
        Arrangement::Several(count) => {
            let grids: &[(usize, usize)] = match count {
                2 => &[(2, 1), (1, 2)],
                3..=4 => &[(2, 2)],
                5..=6 => &[(2, 3), (3, 2)],
                7..=9 => &[(3, 3)],
                _ => &[(4, 4)],
            };
            let paper = options.paper.unwrap_or(page);
            let sides: &[bool] = match options.landscape {
                None => &[false, true],
                Some(true) => &[true],
                Some(false) => &[false],
            };
            let room = |sheet: (f32, f32), (cols, rows): (usize, usize)| {
                let one = |side: f32, n: usize| ((side - GAP * (n + 1) as f32) / n as f32).max(1.);
                (one(sheet.0, cols), one(sheet.1, rows))
            };
            // The way that leaves the pages largest.
            let mut best = (0., turned(paper, sides[0]), grids[0]);
            for &side in sides {
                let sheet = turned(paper, side);
                for &grid in grids {
                    let (w, h) = room(sheet, grid);
                    // Compare the total occupied area across all selected pages.
                    let area = chosen
                        .iter()
                        .map(|&index| {
                            let (pw, ph) = size(index);
                            let fit = (w / pw).min(h / ph);
                            f64::from(pw * fit) * f64::from(ph * fit)
                        })
                        .sum::<f64>();
                    if area > best.0 * 1.001 {
                        best = (area, sheet, grid);
                    }
                }
            }
            let (_, sheet, (cols, rows)) = best;
            let (w, h) = room(sheet, (cols, rows));
            chosen
                .chunks(cols * rows)
                .map(|pages| Sheet {
                    size: sheet,
                    pages: pages
                        .iter()
                        .enumerate()
                        .map(|(place, &index)| {
                            let (row, col) = (place / cols, place % cols);
                            let col = if options.rtl { cols - 1 - col } else { col };
                            let left = GAP + col as f32 * (w + GAP);
                            let bottom = sheet.1 - (row + 1) as f32 * (h + GAP);
                            (index, [left, bottom, w, h])
                        })
                        .collect(),
                })
                .collect()
        }
        Arrangement::Booklet(faces) => {
            // The fold goes from top to bottom through the middle, whichever way the paper lies.
            let sheet = turned(
                options.paper.unwrap_or(page),
                options.landscape.unwrap_or(true),
            );
            let half = sheet.0 / 2.;
            let sides = compute_booklet_spreads(chosen.len(), options.rtl);
            let wanted = |side: usize| match faces {
                Faces::Both => true,
                Faces::Fronts => side.is_multiple_of(2),
                Faces::Backs => !side.is_multiple_of(2),
            };
            sides
                .into_iter()
                .enumerate()
                .filter(|&(side, _)| wanted(side))
                .map(|(_, (left, right))| Sheet {
                    size: sheet,
                    pages: [(left, 0.), (right, half)]
                        .into_iter()
                        .filter_map(|(page, x)| Some((chosen[page?], [x, 0., half, sheet.1])))
                        .collect(),
                })
                .collect()
        }
    }
}

/// Forms and their referenced objects share one ID space for the life of a print window.
#[derive(Default)]
pub(crate) struct Prepared {
    builder: PdfBuilder,
    imports: Option<crate::writer::PrintImports>,
    forms: HashMap<usize, (u32, f64, f64)>,
}

impl Prepared {
    fn prepare(
        &mut self,
        paper: &PaperDocument,
        sheets: &[Sheet],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        let doc = paper.document();
        let mut copier = PdfCopier::new(doc.raw_pdf(), doc.limits());
        copier.resume_print(self.imports.take());
        let before = self.forms.len();
        for &(page, _) in sheets.iter().flat_map(|sheet| &sheet.pages) {
            if cancelled() {
                self.imports = Some(copier.print_imports());
                return Err(Error::Cancelled);
            }
            if self.forms.contains_key(&page) {
                continue;
            }
            if !paper.source.is_clear(page) {
                return Err(Error::InvalidPdf("not all of a page is known".into()));
            }
            let form = page_to_form_xobject_opts(
                doc,
                page,
                &mut copier,
                &mut self.builder,
                true,
                false,
                doc.limits(),
                Some(&paper.source),
            )?;
            self.forms.insert(page, form);
        }
        self.imports = Some(copier.print_imports());
        tracing::debug!(
            prepared = self.forms.len() - before,
            cached = self.forms.len(),
            sheets = sheets.len(),
            "prepared print forms"
        );
        Ok(())
    }
}

// A reduced percentage still applies, but a tile must never overflow its cell.
// N-up cells have an inset even when the last sheet has only one page.
fn tile_scale(scale: PrintScale, size: (f64, f64), room: [f32; 4]) -> PrintScale {
    let [x, y, w, h] = room;
    let cell = (w.into(), h.into());
    if x > 0.
        && y > 0.
        && placed_scale(size, cell, scale) > placed_scale(size, cell, PrintScale::Fit)
    {
        PrintScale::Fit
    } else {
        scale
    }
}

/// Writes the sheets as a PDF. The text stays text, and what is printed of
/// the comments and form fields is drawn too.
pub fn write_sheets(
    paper: &PaperDocument,
    sheets: &[Sheet],
    scale: PrintScale,
    title: &str,
    rtl: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>> {
    if sheets.is_empty() {
        return Err(Error::InvalidPdf("no page to print".into()));
    }
    let mut cache = paper
        .prepared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut can_retry = !cache.forms.is_empty();
    loop {
        match cache.prepare(paper, sheets, cancelled) {
            Ok(()) => break,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => {
                // A failed import can leave dangling references. Retry without old
                // pages if their resources consumed the copy budget.
                *cache = Prepared::default();
                if !can_retry || !matches!(error, Error::BudgetExceeded(_)) {
                    return Err(error);
                }
                can_retry = false;
            }
        }
    }
    let Prepared { builder, forms, .. } = &mut *cache;
    builder.with_layout(|builder| {
        let catalog = builder.try_alloc_id()?;
        let tree = builder.try_alloc_id()?;
        let mut kids = Vec::with_capacity(sheets.len());
        for sheet in sheets {
            let mut ops = String::new();
            let mut names = Vec::new();
            for (place, &(page, [x, y, w, h])) in sheet.pages.iter().enumerate() {
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                let (form, width, height) = forms[&page];
                let name = format!("P{place}");
                append_placed_form_ops(
                    &mut ops,
                    &name,
                    width,
                    height,
                    x.into(),
                    y.into(),
                    w.into(),
                    h.into(),
                    tile_scale(scale, (width, height), [x, y, w, h]),
                );
                names.push((name.into_bytes(), PdfVal::obj_ref(form)));
            }
            let (w, h) = sheet.size;
            let id = finish_imposed_sheet(builder, tree, w, h, ops.as_bytes(), names)?;
            kids.push(PdfVal::obj_ref(id));
        }
        finish(builder, (catalog, tree), kids, title, rtl)?;
        if cancelled() {
            return Err(Error::Cancelled);
        }
        builder.finish_compact(paper.document().limits())
    })
}

/// One page as a picture.
#[derive(Clone, Debug, PartialEq)]
pub struct PagePicture {
    /// Width and height of the page in points.
    pub size: (f32, f32),
    /// Pixels across.
    pub width: u32,
    /// Pixels down.
    pub height: u32,
    /// The picture as a JPEG file.
    pub jpeg: Vec<u8>,
}

/// The same as [`write_sheets`] for pages that were drawn before: nothing but their pictures, each
/// in the room of its page. It fails if a page has no picture, so none is left out in silence.
///
/// `picture` is asked once for each page and hands its picture over. Long jobs have very many, so
/// they are not in memory twice.
pub fn write_pictures(
    sheets: &[Sheet],
    picture: &mut dyn FnMut(usize) -> Option<PagePicture>,
    scale: PrintScale,
    title: &str,
    rtl: bool,
    limits: Limits,
) -> Result<Vec<u8>> {
    if sheets.is_empty() {
        return Err(Error::InvalidPdf("no page to print".into()));
    }
    let mut builder = PdfBuilder::new();
    let catalog = builder.try_alloc_id()?;
    let tree = builder.try_alloc_id()?;
    let mut forms: HashMap<usize, (u32, (f32, f32))> = HashMap::new();
    let mut kids = Vec::with_capacity(sheets.len());
    for sheet in sheets {
        let mut ops = String::new();
        let mut names = Vec::new();
        for (place, &(page, [x, y, w, h])) in sheet.pages.iter().enumerate() {
            let (form, (width, height)) = match forms.get(&page) {
                Some(&form) => form,
                None => {
                    let missing = || Error::InvalidPdf("a page was not drawn".into());
                    let picture = picture(page).ok_or_else(missing)?;
                    let size = picture.size;
                    let form = (picture_form(&mut builder, picture)?, size);
                    forms.insert(page, form);
                    form
                }
            };
            let name = format!("P{place}");
            append_placed_form_ops(
                &mut ops,
                &name,
                width.into(),
                height.into(),
                x.into(),
                y.into(),
                w.into(),
                h.into(),
                tile_scale(scale, (width.into(), height.into()), [x, y, w, h]),
            );
            names.push((name.into_bytes(), PdfVal::obj_ref(form)));
        }
        let (w, h) = sheet.size;
        let id = finish_imposed_sheet(&mut builder, tree, w, h, ops.as_bytes(), names)?;
        kids.push(PdfVal::obj_ref(id));
    }
    finish(&mut builder, (catalog, tree), kids, title, rtl)?;
    builder.finish_compact(limits)
}

/// A drawing with the size of the page and nothing but its picture.
fn picture_form(builder: &mut PdfBuilder, page: PagePicture) -> Result<u32> {
    let (w, h) = page.size;
    let dots = (page.width, page.height);
    let image = PdfVal::obj_ref(builder.embed_jpeg(dots, ImageColor::Rgb, page.jpeg)?);
    let key = |name: &[u8], value| (name.to_vec(), value);
    let images = PdfVal::Dict(vec![key(b"Im", image)]);
    builder.try_add_object(PdfVal::Stream {
        dict: vec![
            key(b"Type", PdfVal::name(b"XObject")),
            key(b"Subtype", PdfVal::name(b"Form")),
            key(b"BBox", PdfVal::rect(0.0, 0.0, w.into(), h.into())),
            key(b"Resources", PdfVal::Dict(vec![key(b"XObject", images)])),
        ],
        data: format!("q {w} 0 0 {h} 0 0 cm /Im Do Q\n").into_bytes(),
    })
}

/// What a printed file has besides its pages.
fn finish(
    builder: &mut PdfBuilder,
    (catalog, tree): (u32, u32),
    kids: Vec<PdfVal>,
    title: &str,
    rtl: bool,
) -> Result<()> {
    let key = |name: &[u8], value| (name.to_vec(), value);
    builder.set_object(
        tree,
        PdfVal::Dict(vec![
            key(b"Type", PdfVal::name(b"Pages")),
            key(b"Count", PdfVal::Int(kids.len() as i64)),
            key(b"Kids", PdfVal::Array(kids)),
        ]),
    );
    let mut root = vec![
        key(b"Type", PdfVal::name(b"Catalog")),
        key(b"Pages", PdfVal::obj_ref(tree)),
    ];
    if rtl {
        let reading = vec![key(b"Direction", PdfVal::name(b"R2L"))];
        root.push(key(b"ViewerPreferences", PdfVal::Dict(reading)));
    }
    builder.set_object(catalog, PdfVal::Dict(root));
    builder.set_catalog_id(catalog);
    let info = builder.try_add_object(PdfVal::Dict(vec![
        key(b"Title", PdfVal::text_str(title)),
        key(b"Creator", PdfVal::text_str("Wathaeq")),
    ]))?;
    builder.set_info_id(Some(info));
    Ok(())
}

/// Whether the document is read from right to left: it says so, or most of
/// the letters on its first pages do.
pub fn reads_rtl(doc: &Document) -> bool {
    use hayro_syntax::object::{Dict, Name};
    use unicode_bidi::{bidi_class, BidiClass};
    let xref = doc.raw_pdf().xref();
    let says = xref
        .get::<Dict<'_>>(xref.root_id())
        .and_then(|catalog| catalog.get::<Dict<'_>>(b"ViewerPreferences"))
        .and_then(|reading| reading.get::<Name<'_>>(b"Direction"))
        .map(|direction| direction.as_ref() == b"R2L");
    if says == Some(true) {
        return true;
    }
    // Many programs write L2R whatever the document is.
    let (mut right, mut left) = (0usize, 0usize);
    for page in 0..doc.page_count().min(3) {
        let Ok(text) = doc.page_text(page) else {
            continue;
        };
        for c in text.text.chars().take(4000) {
            match bidi_class(c) {
                BidiClass::R | BidiClass::AL => right += 1,
                BidiClass::L => left += 1,
                _ => {}
            }
        }
    }
    right > left
}

#[cfg(test)]
mod tests {
    use super::*;

    const A4: (f32, f32) = (595., 842.);

    fn lay(count: usize, options: SheetOptions) -> Vec<Sheet> {
        let chosen: Vec<usize> = (0..count).collect();
        arrange(&vec![A4; count], &chosen, &options)
    }

    fn order(sheets: &[Sheet]) -> Vec<Vec<usize>> {
        let left = |sheet: &Sheet| {
            let mut pages = sheet.pages.clone();
            pages.sort_by(|a, b| (-a.1[1], a.1[0]).partial_cmp(&(-b.1[1], b.1[0])).unwrap());
            pages.into_iter().map(|(page, _)| page).collect()
        };
        sheets.iter().map(left).collect()
    }

    fn drawn(jpeg: Vec<u8>) -> PagePicture {
        PagePicture {
            size: A4,
            width: 1,
            height: 1,
            jpeg,
        }
    }

    /// A long job has very many pictures, and none of them is in memory twice.
    #[test]
    fn the_picture_of_a_page_is_handed_over_and_not_copied() {
        let jpeg = vec![7u8; 50_000];
        let at = jpeg.as_ptr();
        let mut builder = PdfBuilder::new();
        picture_form(&mut builder, drawn(jpeg)).unwrap();
        let same =
            |value: &PdfVal| matches!(value, PdfVal::Stream { data, .. } if data.as_ptr() == at);
        assert_eq!(builder.objects().values().filter(|v| same(v)).count(), 1);

        // A page that is on several sheets is asked for once.
        let room = [0., 0., A4.0, A4.1];
        let sheet = |page| Sheet {
            size: A4,
            pages: vec![(page, room)],
        };
        let sheets = [sheet(0), sheet(1), sheet(0)];
        let mut asked = Vec::new();
        let mut picture = |page| {
            asked.push(page);
            Some(drawn(vec![0; 10]))
        };
        let limits = Limits::standalone();
        let pdf = write_pictures(&sheets, &mut picture, PrintScale::Fit, "", false, limits);
        let pdf = Document::open(pdf.unwrap(), limits).unwrap();
        assert_eq!((asked, pdf.page_count()), (vec![0, 1], 3));
        // One without a picture is not left out in silence.
        let none = write_pictures(&sheets, &mut |_| None, PrintScale::Fit, "", false, limits);
        assert!(none.is_err());
    }

    #[test]
    fn a_page_keeps_its_size_or_takes_the_paper() {
        let sizes = [A4, (842., 595.)];
        let mut options = SheetOptions::default();
        let own = arrange(&sizes, &[1, 0], &options);
        assert_eq!((own[0].size, own[1].size), (sizes[1], sizes[0]));
        options.paper = Some((612., 792.));
        let letter = arrange(&sizes, &[0, 1], &options);
        assert_eq!(letter[0].size, (612., 792.));
        assert_eq!(letter[1].size, (792., 612.));
        options.landscape = Some(false);
        assert_eq!(arrange(&sizes, &[1], &options)[0].size, (612., 792.));
        assert!(arrange(&sizes, &[], &options).is_empty());
    }

    #[test]
    fn several_pages_lie_so_that_they_are_largest() {
        let several = |n, rtl| SheetOptions {
            arrangement: Arrangement::Several(n),
            rtl,
            ..SheetOptions::default()
        };
        let two = lay(3, several(2, false));
        assert_eq!(two[0].size, (842., 595.));
        assert_eq!(order(&two), [vec![0, 1], vec![2]]);
        assert_eq!(order(&lay(3, several(2, true)))[0], [1, 0]);
        assert_eq!(order(&lay(4, several(4, true))), [vec![1, 0, 3, 2]]);
        for n in [2, 4, 6, 9, 16] {
            let sheets = lay(n, several(n, false));
            assert_eq!(sheets.len(), 1);
            let (w, h) = sheets[0].size;
            for (_, [x, y, width, height]) in &sheets[0].pages {
                assert!(*x >= 0. && *y >= 0. && x + width <= w && y + height <= h);
            }
        }
    }

    fn mixed_paper() -> PaperDocument {
        let limits = Limits::standalone();
        let mut source = PdfBuilder::new();
        let catalog = source.alloc_id();
        let tree = source.alloc_id();
        let mut kids = Vec::new();
        for (w, h, rotation) in [
            (595., 842., 0),
            (792., 612., 0),
            (842., 1191., 90),
            (595., 842., 270),
        ] {
            let id =
                finish_imposed_sheet(&mut source, tree, w, h, b"0 0 10 10 re f", vec![]).unwrap();
            source
                .get_object_mut(id)
                .unwrap()
                .dict_set(b"Rotate", PdfVal::Int(rotation));
            kids.push(PdfVal::obj_ref(id));
        }
        finish(&mut source, (catalog, tree), kids, "", false).unwrap();
        let doc = std::sync::Arc::new(
            Document::open(source.finish_compact(limits).unwrap(), limits).unwrap(),
        );
        PaperDocument::new(&doc).unwrap()
    }

    #[test]
    fn changing_selection_and_layout_reuses_prepared_streams() {
        let paper = mixed_paper();
        let sizes = [A4, (792., 612.), (1191., 842.), (842., 595.)];
        let first = arrange(&sizes, &[2], &SheetOptions::default());
        let original = write_sheets(&paper, &first, PrintScale::Fit, "", false, &|| false).unwrap();
        let form = paper.prepared.lock().unwrap().forms[&2];
        assert_eq!((form.1, form.2), (1191., 842.));
        let options = SheetOptions {
            arrangement: Arrangement::Several(2),
            ..Default::default()
        };
        let expanded = arrange(&sizes, &[0, 2], &options);
        write_sheets(
            &paper,
            &expanded,
            PrintScale::Actual,
            "other",
            true,
            &|| false,
        )
        .unwrap();
        assert_eq!(paper.prepared.lock().unwrap().forms[&2], form);
        // Previously selected pages and metadata must not leak into the next job.
        assert_eq!(
            write_sheets(&paper, &first, PrintScale::Fit, "", false, &|| false).unwrap(),
            original
        );
    }

    #[test]
    fn mixed_tiles_fit_after_rotation() {
        let paper = mixed_paper();
        let sizes = [A4, (792., 612.), (1191., 842.), (842., 595.)];
        let options = SheetOptions {
            paper: Some(A4),
            arrangement: Arrangement::Several(4),
            ..Default::default()
        };
        let sheets = arrange(&sizes, &[0, 1, 2, 3], &options);
        assert_eq!(sheets[0].size, (842., 595.));
        let bytes = write_sheets(&paper, &sheets, PrintScale::Actual, "", true, &|| false).unwrap();
        let result = Document::open(bytes, Limits::standalone()).unwrap();
        let pages = result.raw_pdf().pages();
        let page = pages.first().unwrap();
        let ops = page.page_stream().unwrap();
        let matrices: Vec<_> = std::str::from_utf8(ops)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_suffix(" cm"))
            .map(|line| {
                line.split_whitespace()
                    .map(|v| v.parse::<f32>().unwrap())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(matrices.len(), 4);
        for (&(page, [x, y, w, h]), m) in sheets[0].pages.iter().zip(matrices) {
            let (pw, ph) = sizes[page];
            assert_eq!(m[0], m[3]);
            assert!((m[0] - (w / pw).min(h / ph)).abs() < 0.00001);
            assert!((m[4] + pw * m[0] / 2. - x - w / 2.).abs() < 0.01);
            assert!((m[5] + ph * m[3] / 2. - y - h / 2.).abs() < 0.01);
        }
    }

    #[test]
    fn a_booklet_folds_on_its_side() {
        let booklet = |faces, rtl| SheetOptions {
            arrangement: Arrangement::Booklet(faces),
            rtl,
            ..SheetOptions::default()
        };
        let left = lay(8, booklet(Faces::Both, false));
        assert_eq!(left[0].size, (842., 595.));
        assert_eq!(order(&left), [[7, 0], [1, 6], [5, 2], [3, 4]]);
        let right = lay(8, booklet(Faces::Both, true));
        assert_eq!(order(&right), [[0, 7], [6, 1], [2, 5], [4, 3]]);
        let fronts = lay(8, booklet(Faces::Fronts, false));
        assert_eq!(order(&fronts), [[7, 0], [5, 2]]);
        let backs = lay(8, booklet(Faces::Backs, false));
        assert_eq!(order(&backs), [[1, 6], [3, 4]]);
        // One page of five has empty sides around it.
        assert_eq!(order(&lay(5, booklet(Faces::Both, false)))[0], [0]);
    }
}
