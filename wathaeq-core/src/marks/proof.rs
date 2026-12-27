// SPDX-License-Identifier: MPL-2.0
//! Proofreading marks. The grouped caret is materialized only when writing the PDF.
use super::{new_annotation, num, Error, MarkKind, NewMark, PdfBuilder, PdfVal, Quad, Result};

/// Use the quad's own axes so that the wave follows rotated text, too.
pub(super) fn paint(out: &mut Vec<u8>, q: &Quad, kind: MarkKind, color: [u8; 3]) {
    let w = (q[2] - q[0]).hypot(q[3] - q[1]);
    let h = super::quad_height(q);
    if w < 0.01 || h < 0.01 {
        return;
    }
    for channel in color {
        num(out, f64::from(channel) / 255.);
    }
    out.extend_from_slice(b"RG 1 J 1 j ");
    let pen = (h * 0.08).clamp(0.55, 1.6).min(h * 0.25);
    num(out, pen);
    out.extend_from_slice(b"w ");
    let mut point = |u: f64, v: f64, op: &[u8]| {
        for i in 0..2 {
            num(out, q[i] + (q[i + 2] - q[i]) * u + (q[i + 4] - q[i]) * v);
        }
        out.extend_from_slice(op);
    };
    if kind == MarkKind::Caret {
        point(0.09, 0.9, b"m ");
        point(0.5, 0.12, b"l ");
        point(0.91, 0.9, b"l ");
    } else {
        let waves = (w / (4. * pen)).round().clamp(1., 1024.) as usize;
        let bottom = 1. - pen * 0.6 / h;
        for i in 0..=waves * 2 {
            point(
                i as f64 / (waves * 2) as f64,
                bottom
                    - if i % 2 == 1 {
                        (1.5 * pen / h).min(0.5)
                    } else {
                        0.
                    },
                if i == 0 { b"m " } else { b"l " },
            );
        }
    }
    out.extend_from_slice(b"S\n");
}

/// A caret just beyond the struck words. Keep the two names distinct so a reader
/// can address the group head independently of its child.
pub(super) fn companion(
    mark: &NewMark,
    primary: u32,
    source: (&super::Document, usize),
    name: &str,
    page: (u32, u16),
    builder: &mut PdfBuilder,
) -> Result<PdfVal> {
    let q = mark
        .quads
        .last()
        .ok_or_else(|| Error::InvalidPdf("replacement without a strike".into()))?;
    let (dx, dy) = super::direction(q);
    let half = (super::quad_height(q) * 0.34).clamp(3., 7.);
    // Use the direction of the selected words even before a translation is entered.
    let (doc, index) = source;
    let rtl = doc
        .quad_display(index, q)
        .ok()
        .and_then(|area| {
            let text = doc.page_text(index).ok()?;
            let glyph = text.glyphs.iter().rev().find(|g| {
                let r = g.rect;
                area.contains(r.x + r.w * 0.5, r.y + r.h * 0.5)
            })?;
            Some(crate::forms::reads_right_to_left(
                text.slice(glyph.byte_start..glyph.byte_end),
            ))
        })
        .unwrap_or(false);
    let (x, y) = if rtl { (q[4], q[5]) } else { (q[6], q[7]) };
    let corner = |along: f64, down: f64| [x + dx * along + dy * down, y + dy * along - dx * down];
    let mut quad = [0.; 8];
    for (dest, src) in quad.chunks_exact_mut(2).zip([
        corner(-half, -1.),
        corner(half, -1.),
        corner(-half, half),
        corner(half, half),
    ]) {
        dest.copy_from_slice(&src);
    }
    let secondary = NewMark {
        kind: MarkKind::Caret,
        quads: vec![quad],
        color: mark.color,
        text: String::new(),
        author: mark.author.clone(),
        date: mark.date.clone(),
    };
    let mut d = new_annotation(&secondary, format!("{name}-caret"), page, builder)?;
    d.dict_set(b"IRT", PdfVal::obj_ref(primary));
    d.dict_set(b"RT", PdfVal::name(b"Group"));
    // Only the primary annotation carries the group's contents and subject.
    d.dict_remove(b"Contents");
    d.dict_remove(b"Subj");
    Ok(d)
}
