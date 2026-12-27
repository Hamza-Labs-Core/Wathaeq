// SPDX-License-Identifier: MPL-2.0
//! The title stream stays untouched when the page tree changes. The second stream
//! is regenerated from page references, never from old page numbers.
use super::{TextFont, ARABIC_FONT};
use crate::{EditSession, Error, PageSize, PdfBuilder, PdfVal as V, Result, SaveMode, SaveOptions};
use std::collections::HashMap;

const LINES: usize = 29;
fn baseline(i: usize) -> f64 {
    738. - 24. * i as f64
}
fn invalid() -> Error {
    Error::InvalidPdf("could not make the contents page".into())
}

pub(crate) fn page_ids(b: &PdfBuilder) -> Result<Vec<u32>> {
    let tree = b
        .get_object(b.catalog_id())
        .and_then(|c| c.dict_get(b"Pages"))
        .and_then(V::as_ref_num)
        .and_then(|id| b.get_object(id))
        .ok_or_else(invalid)?;
    let Some(V::Array(kids)) = tree.dict_get(b"Kids") else {
        return Err(invalid());
    };
    kids.iter()
        .map(|v| v.as_ref_num().ok_or_else(invalid))
        .collect()
}

fn stream(b: &mut PdfBuilder, code: String) -> Result<V> {
    Ok(V::obj_ref(b.try_add_object(V::Stream {
        dict: vec![],
        data: code.into_bytes(),
    })?))
}

fn numbers(
    b: &mut PdfBuilder,
    targets: &[V],
    positions: &HashMap<u32, usize>,
    rtl: bool,
    first_mcid: Option<i64>,
) -> Result<V> {
    let mut ops = String::new();
    for (i, target) in targets.iter().enumerate() {
        let Some(n) = target.as_ref_num().and_then(|id| positions.get(&id)) else {
            continue;
        };
        let decimal = n.to_string();
        let x = if rtl {
            44.
        } else {
            551. - 9. * decimal.len() as f64
        };
        let y = baseline(i);
        let mut codes = String::new();
        for d in decimal.bytes() {
            let cid = d - b'0' + 1;
            codes.push_str(&format!("{cid:04X}"));
        }
        let mcid = first_mcid.and_then(|n| n.checked_add(i as i64));
        if let Some(id) = mcid {
            ops.push_str(&format!("/P <</MCID {id}>> BDC\n"));
        }
        ops.push_str(&format!(
            "BT /WathaeqDigits 13 Tf 1 0 0 1 {x} {y} Tm <{codes}> Tj ET\n"
        ));
        if mcid.is_some() {
            ops.push_str("EMC\n");
        }
    }
    stream(b, ops)
}

fn positions(pages: &[u32]) -> HashMap<u32, usize> {
    pages.iter().enumerate().map(|(i, &p)| (p, i + 1)).collect()
}

pub(crate) fn refresh(b: &mut PdfBuilder, pages: &[u32]) -> Result<()> {
    let mut index = None;
    for &pid in pages {
        let Some(page) = b.get_object(pid) else {
            continue;
        };
        let (Some(V::Array(targets)), Some(old @ V::Ref(..)), Some(V::Array(code))) = (
            page.dict_get(b"WathaeqTOC"),
            page.dict_get(b"WathaeqNumbers"),
            page.dict_get(b"Contents"),
        ) else {
            continue;
        };
        if targets.len() > LINES {
            continue;
        }
        let Some(which) = code.iter().position(|v| v == old) else {
            continue;
        };
        let rtl = page.dict_get(b"WathaeqRTL") == Some(&V::Bool(true));
        let first_mcid = page.dict_get(b"WathaeqFirstNumberID").and_then(V::as_i64);
        let targets = targets.clone();
        let mut code = code.clone();
        let new = numbers(
            b,
            &targets,
            index.get_or_insert_with(|| positions(pages)),
            rtl,
            first_mcid,
        )?;
        // Never write through a reference supplied by an input PDF.
        code[which] = new.clone();
        let page = b.get_object_mut(pid).ok_or_else(invalid)?;
        page.dict_set(b"Contents", V::Array(code));
        page.dict_set(b"WathaeqNumbers", new);
    }
    Ok(())
}

impl EditSession {
    /// Make a copy with a linked, printable contents section before page one.
    /// Bookmarks without an internal page destination cannot supply a page number.
    #[tracing::instrument(skip_all, fields(pages=self.page_count(), arabic=arabic))]
    pub fn contents_copy(&self, arabic: bool) -> Result<Vec<u8>> {
        let doc = self.live_document()?;
        let items: Vec<_> = doc
            .outline()
            .iter()
            .filter_map(|item| item.page.map(|page| (item, page)))
            .collect();
        if items.is_empty() {
            return Err(Error::InvalidPdf(
                "Add bookmarks that lead to pages first / أضف أولاً إشارات مرجعية تقود إلى صفحات"
                    .into(),
            ));
        }
        if doc.truncated() {
            return Err(Error::BudgetExceeded("incomplete outline".into()));
        }
        let rtl = arabic || items.iter().any(|(item, _)| {
            item.title.chars().any(|c| {
                matches!(c, '\u{600}'..='\u{8ff}' | '\u{fb50}'..='\u{fdff}' | '\u{fe70}'..='\u{feff}')
            })
        });
        let per_page = self.limits.max_page_annotations.clamp(1, LINES);
        let offset = items.len().div_ceil(per_page);
        let mut copy = self.snapshot();
        copy.insert_blank_pages(0, offset, PageSize::A4)?;
        copy.save_changed(
            SaveOptions {
                mode: SaveMode::Compact,
                allow_decrypt: false,
            },
            self.protection(),
            &mut |b| {
                if b.is_unclear() {
                    return Err(invalid());
                }
                let ids = page_ids(b)?;
                let index = positions(&ids);
                let mut font = TextFont::new(b, ARABIC_FONT)?;
                // Reserve codes 1..=10 in a separate font, even for digits not used
                // until a later page move. The CID allocator assigns in insertion order.
                let mut digits = TextFont::new(b, ARABIC_FONT)?;
                let alphabet = if rtl {
                    "٠١٢٣٤٥٦٧٨٩"
                } else {
                    "0123456789"
                };
                for ch in alphabet.chars() {
                    digits.prepare(b, &ch.to_string(), 13., false)?;
                }
                let digit_font = digits
                    .resources()
                    .dict_entries()
                    .and_then(|e| e.first())
                    .ok_or_else(invalid)?
                    .1
                    .clone();
                digits.finish(b)?;
                let title = font.prepare(
                    b,
                    if rtl {
                        "المحتويات"
                    } else {
                        "Contents"
                    },
                    22.,
                    rtl,
                )?;
                for (part, entries) in items.chunks(per_page).enumerate() {
                    let pid = ids[part];
                    let mut ops =
                        title.emit_bt_ops(22., if rtl { 551. - title.width_pt } else { 44. }, 787.);
                    let mut targets = vec![];
                    let mut annots = vec![];
                    for (i, (item, page)) in entries.iter().enumerate() {
                        let y = baseline(i);
                        let inset = 14. * item.depth.min(10) as f64;
                        let text = item.title.split_whitespace().collect::<Vec<_>>().join(" ");
                        let mut line = font.prepare(b, &text, 13., rtl)?;
                        let max = 435. - inset;
                        if line.width_pt > max * 1.5 {
                            let mut short = String::new();
                            for word in text.split_whitespace() {
                                let next = format!("{short} {word}").trim().to_owned();
                                if next.len() > 512 || font.width(&next)? * 10. > max - 16. {
                                    break;
                                }
                                short = next;
                            }
                            if short.is_empty() {
                                short = text.chars().take(24).collect()
                            }
                            line = font.prepare(b, &format!("{short}..."), 13., rtl)?;
                        }
                        let scale = (max / line.width_pt.max(1.)).min(1.);
                        let x = if rtl {
                            551. - inset - line.width_pt * scale
                        } else {
                            44. + inset
                        };
                        ops.push_str(&line.emit_bt_ops((13. * scale) as f32, x, y));
                        let target = V::obj_ref(*ids.get(page + offset).ok_or_else(invalid)?);
                        targets.push(target.clone());
                        let mut dest = vec![target];
                        if let Some((x, y)) = item.at {
                            dest.extend([
                                V::name(b"XYZ"),
                                V::Real(x.into()),
                                V::Real(y.into()),
                                V::Null,
                            ]);
                        } else {
                            dest.push(V::name(b"Fit"))
                        }
                        let mut link = V::Dict(vec![]);
                        link.dict_set(b"Type", V::name(b"Annot"));
                        link.dict_set(b"Subtype", V::name(b"Link"));
                        link.dict_set(b"P", V::obj_ref(pid));
                        link.dict_set(b"Rect", V::rect(40., y - 6., 555., y + 17.));
                        link.dict_set(b"Border", V::Array(vec![V::Int(0); 3]));
                        link.dict_set(b"Contents", V::text_str(&text));
                        link.dict_set(b"Dest", V::Array(dest));
                        annots.push(V::obj_ref(b.try_add_object(link)?));
                    }
                    let printed = numbers(b, &targets, &index, rtl, None)?;
                    let content = V::Array(vec![stream(b, ops)?, printed.clone()]);
                    let mut resources = font.resources();
                    resources.dict_set(b"WathaeqDigits", digit_font.clone());
                    let page = b.get_object_mut(pid).ok_or_else(invalid)?;
                    page.dict_set(b"Resources", V::Dict(vec![(b"Font".to_vec(), resources)]));
                    page.dict_set(b"Contents", content);
                    page.dict_set(b"Annots", V::Array(annots));
                    page.dict_set(b"Tabs", V::name(b"S"));
                    page.dict_set(b"WathaeqTOC", V::Array(targets));
                    page.dict_set(b"WathaeqRTL", V::Bool(rtl));
                    page.dict_set(b"WathaeqNumbers", printed);
                }
                font.finish(b)
            },
        )
    }
}
