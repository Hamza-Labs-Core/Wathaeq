// SPDX-License-Identifier: MPL-2.0
//! Pages of a document on the sheets of a print job: one or more to a side,
//! or folded into a booklet. The pages stay text and shapes.
use crate::export::{
    append_placed_form_ops, compute_booklet_spreads, finish_imposed_sheet, page_to_form_xobject,
    PrintScale,
};
use crate::writer::{PdfBuilder, PdfCopier, PdfVal};
use crate::{Document, EncryptionInfo, Error, Result};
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
                    let scale = (w / page.0).min(h / page.1);
                    if scale > best.0 * 1.001 {
                        best = (scale, sheet, grid);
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
            // The fold is in the middle of the long edge.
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

/// Writes the sheets as a PDF. The text stays text, and what is printed of
/// the comments and form fields is drawn too.
pub fn write_sheets(
    doc: &Document,
    sheets: &[Sheet],
    scale: PrintScale,
    title: &str,
    rtl: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>> {
    if sheets.is_empty() {
        return Err(Error::InvalidPdf("no page to print".into()));
    }
    let limits = doc.limits();
    let mut builder = PdfBuilder::new();
    let catalog = builder.try_alloc_id()?;
    let tree = builder.try_alloc_id()?;
    let mut copier = PdfCopier::new(doc.raw_pdf(), limits);
    copier.mark_source_pages_tree_pruned();
    let mut forms: HashMap<usize, (u32, f64, f64)> = HashMap::new();
    let mut kids = Vec::with_capacity(sheets.len());
    for sheet in sheets {
        let mut ops = String::new();
        let mut names = Vec::new();
        for (place, &(page, [x, y, w, h])) in sheet.pages.iter().enumerate() {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            let (form, width, height) = match forms.get(&page) {
                Some(&form) => form,
                None => {
                    let form =
                        page_to_form_xobject(doc, page, &mut copier, &mut builder, true, limits)?;
                    forms.insert(page, form);
                    form
                }
            };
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
                scale,
            );
            names.push((name.into_bytes(), PdfVal::obj_ref(form)));
        }
        let (w, h) = sheet.size;
        let id = finish_imposed_sheet(&mut builder, tree, w, h, ops.as_bytes(), names)?;
        kids.push(PdfVal::obj_ref(id));
    }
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
    if cancelled() {
        return Err(Error::Cancelled);
    }
    builder.finish_compact(limits)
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

/// Whether the author lets the document be printed. Only an encrypted
/// document can say no.
pub fn may_print(doc: &Document) -> bool {
    allows_printing(&doc.security_report().encryption)
}

fn allows_printing(encryption: &EncryptionInfo) -> bool {
    !encryption.encrypted || encryption.permissions.is_none_or(|p| p & 4 != 0)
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

    #[test]
    fn only_a_locked_document_forbids_printing() {
        let locked = |encrypted, permissions| EncryptionInfo {
            encrypted,
            permissions,
            ..EncryptionInfo::default()
        };
        assert!(allows_printing(&locked(false, Some(0))));
        assert!(allows_printing(&locked(true, None)));
        assert!(allows_printing(&locked(true, Some(-4))));
        assert!(!allows_printing(&locked(true, Some(-8))));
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
