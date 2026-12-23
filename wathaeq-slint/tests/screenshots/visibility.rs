// SPDX-License-Identifier: MPL-2.0
//! Compare actual PDF appearance pixels, including marks outside run bounds.
use super::*;

fn stream(dict: &str, data: &str) -> String {
    format!(
        "<<{dict} /Length {}>>\nstream\n{data}\nendstream",
        data.len()
    )
}

// Each appearance lives in a separate band so a missing field cannot be
// masked by surviving ink in another part of the page.
fn appearances() -> Vec<u8> {
    use std::fmt::Write;
    let content = "q BT /F1 36 Tf 7 Tr 22 222 Td (Clip) Tj ET 0.2 0.3 0.8 rg 16 210 120 48 re f Q
        BT /F2 32 Tf 95 151 Td (A) Tj ET
        BT /F1 36 Tf 0.9 0.1 0.1 rg 28 61 Td (Overlap) Tj 0.1 0.2 0.9 rg 3 0 Td (Overlap) Tj ET";
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [16 0 R 18 0 R] >> >>".into(),
        "<< /Type /Pages /Count 1 /Kids [3 0 R] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R /F2 6 0 R >> >> /Annots [8 0 R 10 0 R 12 0 R 14 0 R 16 0 R 18 0 R] >>".into(),
        stream("",content),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        "<< /Type /Font /Subtype /Type3 /FontBBox [-1700 0 500 800] /FontMatrix [.001 0 0 .001 0 0] /Encoding << /Type /Encoding /Differences [65 /A] >> /CharProcs << /A 7 0 R >> /FirstChar 65 /LastChar 65 /Widths [500] /Resources <<>> >>".into(),
        stream("", "500 0 d0 -1700 0 200 800 re f"),
    ];
    for (i, (kind, drawing)) in [
        (
            "Highlight /QuadPoints [20 752 170 752 20 732 170 732]",
            "1 .8 0 rg 0 0 150 20 re f",
        ),
        (
            "Ink /InkList [[20 652 60 667 170 653]]",
            ".7 .1 .4 RG 2 w 1 2 m 40 17 l 149 3 l S",
        ),
        ("Stamp /Name /Approved", ".7 .1 .1 RG 2 w 1 1 148 18 re S"),
        (
            "FreeText /Contents (Review) /DA (/F1 15 Tf 0 g)",
            "BT /F1 15 Tf 3 3 Td (Review) Tj ET",
        ),
        (
            "Widget /FT /Tx /T (Date) /V (April)",
            "BT /F1 15 Tf 3 3 Td (April) Tj ET",
        ),
        (
            "Widget /FT /Btn /T (Ready) /V /Yes /AS /Yes",
            "2 w 1 1 18 18 re S 4 10 m 9 5 l 16 16 l S",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let y = 732 - i * 80;
        let mut normal = format!("{} 0 R", 9 + 2 * i);
        if i == 5 {
            normal = format!("<< /Yes {normal} >>");
        }
        objects.push(format!(
            "<< /Type /Annot /Subtype /{kind} /Rect [20 {y} 170 {}] /AP << /N {normal} >> >>",
            y + 20
        ));
        objects.push(stream("/Type /XObject /Subtype /Form /BBox [0 0 150 20] /Resources << /Font << /F1 5 0 R >> >>",drawing));
    }
    let mut pdf = String::from("%PDF-1.7\n");
    let mut xref = String::from("0000000000 65535 f \n");
    for (i, obj) in objects.iter().enumerate() {
        writeln!(xref, "{:010} 00000 n ", pdf.len()).unwrap();
        writeln!(pdf, "{} 0 obj\n{obj}\nendobj", i + 1).unwrap();
    }
    let offset = pdf.len();
    let size = objects.len() + 1;
    write!(
        pdf,
        "xref\n0 {size}\n{xref}trailer\n<< /Root 1 0 R /Size {size} >>\nstartxref\n{offset}\n%%EOF"
    )
    .unwrap();
    pdf.into_bytes()
}

fn vowelled() -> Vec<u8> {
    let mut pdf = Pdf::new();
    let [catalog, pages, page, stream, font] = [1, 2, 3, 4, 5].map(Ref::new);
    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    pdf.page(page)
        .media_box(Rect::new(0., 0., 612., 792.))
        .parent(pages)
        .contents(stream)
        .resources()
        .fonts()
        .pair(Name(b"F1"), font);
    let mut c = Content::new();
    draw_arabic(&mut pdf, &mut c, font, &[(60., 46., "مُدَرِّسَةٌ تُعَلِّمُ")]);
    pdf.stream(stream, &c.finish());
    pdf.finish()
}

pub(super) fn check() {
    mixed_edges();
    for (name, bytes, rows) in [
        (
            "appearances",
            appearances(),
            vec![40, 120, 200, 280, 360, 440, 530, 610, 690],
        ),
        ("stacked marks", vowelled(), vec![50]),
    ] {
        let mut doc = Session::open(bytes).unwrap();
        let render = |s: &mut Session| s.raster_sync(0, 1., false).unwrap().to_rgba8().unwrap();
        let white = render(&mut doc);
        let source = white.as_bytes().as_chunks::<4>().0;
        for &row in &rows {
            assert!(
                source[row * 612..(row + 70) * 612]
                    .iter()
                    .filter(|p| p[..3] != [255; 3])
                    .count()
                    > 10,
                "empty {name} at row {row}"
            );
        }
        for id in 1..=3 {
            doc.set_reading_paper(id);
            let dark = render(&mut doc);
            let page = maktab_kit::paper::theme(id).unwrap().page;
            let output = dark.as_bytes().as_chunks::<4>().0;
            assert_eq!(output[0][..3], page, "{name}");
            for (i, (src, dst)) in source.iter().zip(output).enumerate() {
                if src[..3] != [255; 3] {
                    assert_ne!(
                        dst[..3],
                        page,
                        "lost {name} at {},{} in {id}",
                        i % 612,
                        i / 612
                    );
                }
            }
        }
    }
}

// Include both sides of every fractional boundary. The broad strips are
// clear of the authored body, link and marker. Full photo pixels stay intact.
fn mixed_edges() {
    use maktab_kit::paper::{contrast, theme};
    for scale in [0.9375_f32, 1., 1.25, 1.5] {
        let mut doc = Session::open(sample("mixed", &[])).unwrap();
        let render = |s: &mut Session| s.raster_sync(0, scale, false).unwrap().to_rgba8().unwrap();
        let white = render(&mut doc);
        let width = white.width() as usize;
        let source = white.as_bytes().as_chunks::<4>().0;
        for mode in 1..=3 {
            doc.set_reading_paper(mode);
            let dark = render(&mut doc);
            let page = theme(mode).unwrap().page;
            let output = dark.as_bytes().as_chunks::<4>().0;
            assert_eq!(output[0][..3], page);
            for (label, x0, y0, x1, y1) in [
                ("rows", 285., 337., 351., 437.),
                ("bars", 383., 658., 491., 733.),
                ("photo", 369., 323., 549., 445.),
            ] {
                for y in (y0 * scale) as usize..(y1 * scale) as usize {
                    for x in (x0 * scale) as usize..(x1 * scale) as usize {
                        let i = y * width + x;
                        // The sample has a plain white margin around an opaque
                        // JPEG. Hayro can duplicate a boundary texel beyond
                        // its rectangle. Verify all photo data byte for byte.
                        if label == "photo"
                            && (source[i] != [255; 4]
                                || x as f32 >= 372. * scale
                                    && (x + 1) as f32 <= 546. * scale
                                    && y as f32 >= 324. * scale
                                    && (y + 1) as f32 <= 440. * scale)
                        {
                            assert_eq!(source[i], output[i], "photo {scale}x {x},{y}");
                            continue;
                        }
                        let src = source[i][..3].try_into().unwrap();
                        let dst = output[i][..3].try_into().unwrap();
                        assert!(
                            contrast(dst, page) <= contrast(src, [255; 3]) + 0.05,
                            "{label} {scale}x mode {mode} at {x},{y}: {src:?} -> {dst:?}"
                        );
                    }
                }
            }
        }
    }
}
