// SPDX-License-Identifier: MPL-2.0
//! Searchable copies. Keep the original page streams and isolate the new font resources.
use super::*;
use crate::{EditSession, SaveMode, SaveOptions};

/// Logical text and fractional visual coordinates from the top left.
pub struct RecognizedWord {
    pub text: String,
    pub bounds: [f64; 4],
}

fn missing() -> Error {
    Error::InvalidPdf("missing searchable page resource".into())
}

impl EditSession {
    /// Use the normal compact writer, including its encryption and source checks.
    pub fn searchable_copy(
        &self,
        pages: &[(usize, Vec<RecognizedWord>)],
        allow_decrypt: bool,
    ) -> Result<Written> {
        let mut unclear = false;
        let depth = self.base_document().limits().max_depth;
        let bytes = self.save_changed(
            SaveOptions {
                mode: SaveMode::Compact,
                allow_decrypt,
            },
            self.protection(),
            &mut |builder| {
                unclear = builder.is_unclear();
                let mut fonts = OverlayFonts::default();
                // build_whole emits a single Pages node in current edit order.
                let tree = builder
                    .get_object(builder.catalog_id())
                    .and_then(|c| c.dict_get(b"Pages"))
                    .and_then(PdfVal::as_ref_num)
                    .ok_or_else(missing)?;
                for (index, words) in pages {
                    let Some(PdfVal::Array(kids)) =
                        builder.get_object(tree).and_then(|p| p.dict_get(b"Kids"))
                    else {
                        return Err(missing());
                    };
                    let id = kids
                        .get(*index)
                        .and_then(PdfVal::as_ref_num)
                        .ok_or_else(missing)?;
                    let geom = page_visual_geometry(builder, id, None, depth);
                    let (w, h) = (geom.vis_w, geom.vis_h);
                    let mut resources = Vec::new();
                    let mut ops = String::new();
                    for word in words {
                        let [l, t, r, b] = word.bounds;
                        if !word.bounds.iter().all(|v| (0.0..=1.0).contains(v)) || l >= r || t >= b
                        {
                            return Err(missing());
                        }
                        let size = ((b - t) * h) as f32;
                        let rtl = word.text.chars().any(|c| ('ء'..='ي').contains(&c));
                        let mut line = fonts
                            .write(builder, ARABIC_FONT, &word.text, size, rtl)?
                            .ok_or(Error::NoTextWriting)?;
                        line.spoken = Some(word.text.clone());
                        line.push_fonts_into(&mut resources);
                        let scale = (r - l) * w / line.width_pt.max(0.001);
                        let x = l * w;
                        let y = h * (1. - b + 0.2 * (b - t));
                        ops.push_str(&format!("q {scale:.6} 0 0 1 {x:.4} {y:.4} cm\n"));
                        ops.push_str(&line.emit_bt_ops(size, 0., 0.).replacen(
                            "BT\n",
                            "BT\n3 Tr\n",
                            1,
                        ));
                        ops.push_str("Q\n");
                    }
                    let form = builder.try_add_object(PdfVal::Stream {
                        dict: vec![
                            (b"Type".to_vec(), PdfVal::name(b"XObject")),
                            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
                            (b"BBox".to_vec(), PdfVal::rect(0., 0., w, h)),
                            (
                                b"Matrix".to_vec(),
                                PdfVal::Array(
                                    geom.vis_to_user.into_iter().map(PdfVal::Real).collect(),
                                ),
                            ),
                            (
                                b"Resources".to_vec(),
                                PdfVal::Dict(vec![(b"Font".to_vec(), PdfVal::Dict(resources))]),
                            ),
                        ],
                        data: ops.into_bytes(),
                    })?;
                    ensure_page_resources_dict(builder, id, None, depth)?;
                    ensure_resource_subdict(builder, id, b"XObject", None, depth)?;
                    let (name, _) = next_collision_free_overlay_names(builder, id, &mut 0);
                    let mut contents = resolve_flat_contents(builder, id, None, depth)?;
                    let draw = builder.try_add_object(PdfVal::Stream {
                        dict: vec![],
                        data: format!("q /{name} Do Q\n").into_bytes(),
                    })?;
                    contents.insert(0, PdfVal::obj_ref(draw));
                    let page = builder.get_object_mut(id).ok_or_else(missing)?;
                    page.dict_set(b"Contents", PdfVal::Array(contents));
                    let mut res = page.dict_remove(b"Resources").ok_or_else(missing)?;
                    let mut objects = res.dict_remove(b"XObject").ok_or_else(missing)?;
                    objects.dict_set(name.as_bytes(), PdfVal::obj_ref(form));
                    res.dict_set(b"XObject", objects);
                    page.dict_set(b"Resources", res);
                }
                fonts.finish(builder)
            },
        )?;
        Ok(Written { bytes, unclear })
    }
}

#[cfg(all(test, feature = "write-text"))]
#[test]
fn compact_fonts_have_unicode_maps() -> Result<()> {
    let limits = Limits::standalone();
    let bytes = crate::create::blank(1, crate::PageSize::A4, limits)?;
    let edit = EditSession::open(bytes, limits)?;
    let words = vec![RecognizedWord {
        text: "كتاب".into(),
        bounds: [0.1, 0.1, 0.2, 0.15],
    }];
    let copy = edit.searchable_copy(&[(0, words)], false)?;
    let doc = Document::open(copy.bytes, limits)?;
    assert!(doc
        .raw_pdf()
        .objects()
        .into_iter()
        .any(|object| matches!(object,HObject::Dict(d) if d.contains_key(b"ToUnicode"))));
    assert_eq!(doc.search("كتاب").len(), 1);
    Ok(())
}
