// SPDX-License-Identifier: MPL-2.0
//! Paint normal appearances into a compact copy, keeping the page text and artwork.
use crate::error::{Error, Result};
use crate::pages::EditSession;
use crate::writer::{PdfBuilder, PdfVal as V, SaveMode, SaveOptions};
use std::fmt::Write;
use std::sync::atomic::{AtomicBool, Ordering};

fn unsupported() -> Error {
    Error::InvalidPdf("cannot safely flatten this appearance".into())
}

fn resolve<'a>(b: &'a PdfBuilder, v: &'a V) -> Result<&'a V> {
    match v {
        V::Ref(id, _) => b.get_object(*id).ok_or_else(unsupported),
        _ => Ok(v),
    }
}

fn dictionary(b: &PdfBuilder, v: Option<&V>) -> Result<V> {
    match v.map(|v| resolve(b, v)).transpose()? {
        None | Some(V::Null) => Ok(V::Dict(vec![])),
        Some(d @ V::Dict(_)) => Ok(d.clone()),
        _ => Err(unsupported()),
    }
}

fn numbers<const N: usize>(b: &PdfBuilder, v: &V) -> Result<[f64; N]> {
    let V::Array(a) = resolve(b, v)? else {
        return Err(unsupported());
    };
    if a.len() != N {
        return Err(unsupported());
    }
    let mut out = [0.; N];
    for (dest, n) in out.iter_mut().zip(a) {
        *dest = resolve(b, n)?
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(unsupported)?;
    }
    Ok(out)
}

// PDF 12.5.5. The form applies its own Matrix at Do time. Fit its transformed
// bounding box (including all four corners for skewed or rotated artwork).
fn placement(rect: [f64; 4], bbox: [f64; 4], matrix: [f64; 6]) -> Result<[f64; 4]> {
    let [a, b, c, d, e, f] = matrix;
    let [x, y, r, t] = bbox;
    let bounds = |a: f64, c: f64, e: f64| {
        let corners = [
            a * x + c * y + e,
            a * r + c * y + e,
            a * x + c * t + e,
            a * r + c * t + e,
        ];
        (
            corners.into_iter().fold(f64::INFINITY, f64::min),
            corners.into_iter().fold(f64::NEG_INFINITY, f64::max),
        )
    };
    let (l, h) = bounds(a, c, e);
    let (bottom, top) = bounds(b, d, f);
    let [x, y, r, t] = rect;
    let sx = (r - x).abs() / (h - l);
    let sy = (t - y).abs() / (top - bottom);
    let result = [sx, sy, x.min(r) - sx * l, y.min(t) - sy * bottom];
    if !result.iter().all(|n| n.is_finite()) || sx <= 0. || sy <= 0. {
        return Err(unsupported());
    }
    Ok(result)
}

fn paint(
    b: &PdfBuilder,
    annot: &V,
    objects: &mut V,
    code: &mut String,
    index: &mut usize,
) -> Result<()> {
    let subtype = annot.dict_get(b"Subtype").ok_or_else(unsupported)?;
    let flags = annot.dict_get(b"F").and_then(V::as_i64).unwrap_or(0);
    if flags & (2 | 32) != 0 || *subtype == V::name(b"Popup") {
        return Ok(());
    }
    let rect = numbers(b, annot.dict_get(b"Rect").ok_or_else(unsupported)?)?;
    if rect[0] == rect[2] || rect[1] == rect[3] {
        return Ok(());
    }
    let Some(ap) = annot.dict_get(b"AP") else {
        // Plain, unfilled widgets can have no drawing at all. Do not infer
        // emptiness when a parent could supply an inherited value.
        if *subtype == V::name(b"Widget")
            && [
                b"Parent".as_slice(),
                b"V",
                b"DV",
                b"MK",
                b"BS",
                b"Border",
                b"AS",
            ]
            .iter()
            .all(|key| annot.dict_get(key).is_none())
        {
            return Ok(());
        }
        // Replies without their own icon are only shown in the comments list.
        if annot.dict_get(b"IRT").is_some() {
            return Ok(());
        }
        return Err(unsupported());
    };
    let mut normal = resolve(b, ap)?.dict_get(b"N").ok_or_else(unsupported)?;
    if let states @ V::Dict(_) = resolve(b, normal)? {
        let Some(V::Name(state)) = annot.dict_get(b"AS") else {
            return Err(unsupported());
        };
        normal = states.dict_get(state).ok_or_else(unsupported)?;
    }
    let stream = resolve(b, normal)?;
    if !matches!(stream, V::Stream { .. }) || normal.as_ref_num().is_none() {
        return Err(unsupported());
    }
    if stream.dict_get(b"Subtype") != Some(&V::name(b"Form")) {
        return Err(unsupported());
    }
    let bbox = numbers(b, stream.dict_get(b"BBox").ok_or_else(unsupported)?)?;
    let matrix = stream
        .dict_get(b"Matrix")
        .map(|v| numbers(b, v))
        .transpose()?
        .unwrap_or([1., 0., 0., 1., 0., 0.]);
    let [sx, sy, x, y] = placement(rect, bbox, matrix)?;
    let name = loop {
        let key = format!("WFlat{index}");
        *index += 1;
        if objects.dict_get(key.as_bytes()).is_none() {
            break key;
        }
    };
    objects.dict_set(name.as_bytes(), normal.clone());
    writeln!(code, "q {sx} 0 0 {sy} {x} {y} cm /{name} Do Q").unwrap();
    Ok(())
}

fn page(b: &mut PdfBuilder, id: u32, cancel: &AtomicBool) -> Result<()> {
    let mut page = b.get_object(id).ok_or_else(unsupported)?.clone();
    let Some(annotations) = page.dict_remove(b"Annots") else {
        return Ok(());
    };
    let V::Array(items) = resolve(b, &annotations)? else {
        return Err(unsupported());
    };
    let mut resources = dictionary(b, page.dict_get(b"Resources"))?;
    let mut objects = dictionary(b, resources.dict_get(b"XObject"))?;
    let mut keep = vec![];
    let mut code = String::new();
    let mut index = 0;
    for item in items {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let annot = resolve(b, item)?;
        // Leave navigation and unrelated interactive media alone.
        if matches!(annot.dict_get(b"Subtype"),Some(V::Name(name)) if matches!(name.as_slice(),b"Link"|b"FileAttachment"|b"Sound"|b"Movie"|b"Screen"|b"3D"|b"RichMedia"))
        {
            keep.push(item.clone());
        } else {
            paint(b, annot, &mut objects, &mut code, &mut index)?;
        }
    }
    if !keep.is_empty() {
        page.dict_set(b"Annots", V::Array(keep));
    }
    if !code.is_empty() {
        resources.dict_set(b"XObject", objects);
        page.dict_set(b"Resources", resources);
        let mut contents = vec![];
        if let Some(old) = page.dict_remove(b"Contents") {
            match resolve(b, &old)? {
                V::Array(a) => contents.extend_from_slice(a),
                V::Stream { .. } => contents.push(old),
                V::Null => {}
                _ => return Err(unsupported()),
            }
        }
        // Isolate the page's final clipping path, colours and coordinate system.
        let stream = |data| V::Stream { dict: vec![], data };
        if !contents.is_empty() {
            contents.insert(0, V::obj_ref(b.try_add_object(stream(b"q\n".to_vec()))?));
            code.insert_str(0, "\nQ\n");
        }
        contents.push(V::obj_ref(b.try_add_object(stream(code.into_bytes()))?));
        page.dict_set(b"Contents", V::Array(contents));
    }
    b.set_object(id, page);
    Ok(())
}

impl EditSession {
    /// Make an unsigned compact copy with fixed comments, signatures and fields.
    /// The editable session and its undo stack are untouched.
    pub fn flattened(
        &self,
        allow_decrypt: bool,
        cancel: &AtomicBool,
        show: &mut dyn FnMut(f32),
    ) -> Result<Vec<u8>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        self.save_changed(
            SaveOptions {
                mode: SaveMode::Compact,
                allow_decrypt,
            },
            self.protection(),
            &mut |b| {
                if b.is_unclear() {
                    return Err(unsupported());
                }
                let root = b.catalog_id();
                let catalog = b.get_object(root).ok_or_else(unsupported)?;
                if let Some(form) = catalog.dict_get(b"AcroForm") {
                    if resolve(b, form)?.dict_get(b"XFA").is_some() {
                        return Err(unsupported());
                    }
                }
                // Compact saves build a single-level Pages tree and materialize inherited resources.
                let pages = resolve(b, catalog.dict_get(b"Pages").ok_or_else(unsupported)?)?;
                let Some(V::Array(kids)) = pages.dict_get(b"Kids") else {
                    return Err(unsupported());
                };
                let kids = kids.clone();
                for (i, kid) in kids.iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Error::Cancelled);
                    }
                    page(b, kid.as_ref_num().ok_or_else(unsupported)?, cancel)?;
                    show((i + 1) as f32 / kids.len() as f32);
                }
                crate::shrink::unsign(b);
                b.get_object_mut(root)
                    .ok_or_else(unsupported)?
                    .dict_remove(b"AcroForm");
                Ok(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotated_translated_and_degenerate_boxes() {
        let rect = [20., 30., 60., 130.];
        assert_eq!(
            placement(rect, [0., 0., 50., 10.], [0., 1., -1., 0., 5., 3.]).unwrap(),
            [4., 2., 40., 24.]
        );
        assert!(placement(rect, [0.; 4], [1., 0., 0., 1., 0., 0.]).is_err());
    }
}
