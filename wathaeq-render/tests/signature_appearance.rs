// SPDX-License-Identifier: MPL-2.0
use std::{io::Cursor, sync::atomic::AtomicBool};
use wathaeq_core::{
    encode_png,
    signature::{
        embed, prepare, prepare_slot, Appearance, FieldPlan, FieldSlot, HexCapacity,
        SignatureStatement, VerifiedBase,
    },
    Document, Error, Limits, Rect,
};
use wathaeq_render::{render_checked, RenderOptions, Rendered};

const LIMITS: Limits = Limits::attachment();

fn base(rotation: u16, dark: bool, limits: Limits) -> VerifiedBase {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let content = if dark {
        "0 g 0 0 260 180 re f"
    } else {
        "1 g 0 0 260 180 re f"
    };
    let mut table = String::from("xref\n0 5\n0000000000 65535 f \n");
    for (i, body) in [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_owned(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 260 180] /Rotate {rotation} /Contents 4 0 R /Resources << >> >>"),
        format!("<< /Length {} >>\nstream\n{content}\nendstream",content.len())
    ].iter().enumerate() {
        table.push_str(&format!("{:010} 00000 n \n",pdf.len()));
        pdf.extend(format!("{} 0 obj\n{body}\nendobj\n", i+1).bytes());
    }
    pdf.extend(
        format!(
            "{table}trailer\n<< /Root 1 0 R /Size 5 >>\nstartxref\n{}\n%%EOF\n",
            pdf.len()
        )
        .bytes(),
    );
    VerifiedBase::new(pdf, limits).unwrap()
}

fn plan(appearance: Appearance) -> FieldPlan {
    let slot = FieldSlot {
        name: "Approval".into(),
        page: 0,
        rect: Rect {
            x: 16.,
            y: 24.,
            w: 140.,
            h: 56.,
        },
    };
    let mut plan = FieldPlan::new(slot, "20261217100000Z");
    plan.appearance = appearance;
    plan
}

fn render(base: &VerifiedBase, appearance: Appearance) -> Rendered {
    let prepared = prepare(base, &plan(appearance), HexCapacity::KiB32).unwrap();
    let signed = embed(prepared, &[0x30, 3, 2, 1, 1]).unwrap();
    let doc = Document::open(signed.bytes, LIMITS).unwrap();
    let page = render_checked(
        &doc,
        0,
        2.,
        RenderOptions::default(),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(
        !page.partial,
        "signed page was degraded: {:?}",
        page.reasons
    );
    page
}

fn ink(page: &Rendered, start: usize, end: usize) -> usize {
    page.rgba
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .filter(|(i, p)| {
            let x = i % page.width as usize;
            let y = i / page.width as usize;
            (start..end).contains(&x) && (48..160).contains(&y) && p[0] < 180
        })
        .count()
}

// All three labels have the same advance and baseline. Isolate each
// mark's ink and require white space between it and the preceding band.
fn assert_stacked(plain: &Rendered, shadda: &Rendered, both: &Rendered) {
    let red = |p: &Rendered, x: usize, y: usize| p.rgba[4 * (y * p.width as usize + x)];
    let added_band = |before: &Rendered, after: &Rendered| {
        let (mut left, mut right, mut top, mut bottom) = (172, 0, 160, 0);
        let mut pixels = 0;
        for y in 48..160 {
            for x in 32..172 {
                if red(after, x, y) < 160 && red(before, x, y) > 240 {
                    left = left.min(x);
                    right = right.max(x);
                    top = top.min(y);
                    bottom = bottom.max(y);
                    pixels += 1;
                }
            }
        }
        assert!(pixels >= 8, "missing combining mark");
        (left, right, top, bottom)
    };
    let (l, r, top, bottom) = added_band(plain, shadda);
    let (fl, fr, _, fb) = added_band(shadda, both);
    assert!(fl <= r && l <= fr, "marks must share a base");
    assert!(fb + 1 < top, "fatha overlaps shadda");
    assert!((fb + 1..top).any(|y| (l.min(fl)..=r.max(fr)).all(|x| red(both, x, y) > 180)));
    let base_top = (48..160)
        .find(|&y| (l..=r).any(|x| red(plain, x, y) < 160))
        .unwrap();
    assert!(bottom + 1 < base_top, "shadda overlaps the base glyph");
}

#[test]
fn bilingual_label_and_stacked_marks_paint_at_every_rotation() {
    for rotation in [0, 90, 180, 270] {
        let base = base(rotation, false, LIMITS);
        let label = |text: &str| {
            render(
                &base,
                Appearance {
                    text: text.into(),
                    ..Appearance::default()
                },
            )
        };
        let plain = label("ABC تم");
        let shadda = label("ABC تمّ");
        let marked = label("ABC تمَّ");
        // Each script must contribute visible ink inside the approved rectangle.
        assert!(ink(&marked, 32, 172) > 30 && ink(&marked, 172, 312) > 30);
        assert_stacked(&plain, &shadda, &marked);
    }
}

#[test]
fn uniform_translucent_stamp_blends_with_dark_paper() {
    let png = encode_png(1024, 1024, &[255, 0, 0, 128].repeat(1024 * 1024)).unwrap();
    for rotation in [0, 90, 180, 270] {
        let base = base(rotation, true, LIMITS);
        let page = render(
            &base,
            Appearance {
                stamp_png: Some(png.clone()),
                ..Appearance::default()
            },
        );
        let pixel = |x: usize, y: usize| page.rgba.as_chunks::<4>().0[y * page.width as usize + x];
        for (x, y) in [(42, 58), (172, 104), (300, 150)] {
            let [r, g, b, a] = pixel(x, y);
            assert!(
                (100..210).contains(&r) && g < 10 && b < 10 && a == 255,
                "bad blend at {rotation}: {r} {g} {b} {a}"
            );
        }
        assert_eq!(pixel(10, 10), [0, 0, 0, 255]);
    }
}

#[test]
fn gray_stamp_is_charged_for_rgb_before_conversion() {
    let limits = Limits {
        max_stream_bytes: 2 * 1024 * 1024,
        ..LIMITS
    };
    let base = base(0, false, limits);
    let mut bytes = Cursor::new(Vec::new());
    image::GrayImage::new(1000, 1000)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    let plan = plan(Appearance {
        stamp_png: Some(bytes.into_inner()),
        ..Appearance::default()
    });
    assert!(
        matches!(prepare(&base,&plan,HexCapacity::KiB32),Err(Error::BudgetExceeded(msg)) if msg.contains("stamp RGB"))
    );
}

#[test]
fn generated_appearance_must_pass_the_renderers_page_budget() {
    let base = base(
        0,
        false,
        Limits {
            max_ops_per_page: 4,
            ..LIMITS
        },
    );
    assert!(matches!(
        prepare(&base, &plan(Appearance::default()), HexCapacity::KiB32),
        Err(Error::BudgetExceeded(_))
    ));
}

// The Linux verification job installs fonts-dejavu-core. Exercise real contours,
// composite glyphs and shaping tables without distributing a third-party font.
#[cfg(target_os = "linux")]
#[test]
fn embedded_truetype_bilingual_ink_and_missing_glyph() {
    let font = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf").unwrap();
    let base = base(0, false, LIMITS);
    let label = |text: &str| Appearance {
        text: text.into(),
        font_ttf: Some(font.clone()),
        ..Appearance::default()
    };
    let prepared = prepare(&base, &plan(label("ABC تمَّ")), HexCapacity::KiB32).unwrap();
    let pdf = String::from_utf8_lossy(prepared.bytes());
    for token in [
        "/Type0",
        "/CIDFontType2",
        "/CIDToGIDMap",
        "/FontFile2",
        "/ToUnicode",
        "/ActualText",
        "/Identity-H",
    ] {
        assert!(pdf.contains(token), "missing {token}");
    }
    assert!(!pdf.contains("/CIDToGIDMap /Identity"));
    let page = render(&base, label("ABC تمَّ"));
    assert!(ink(&page, 32, 172) > 30 && ink(&page, 172, 312) > 30);
    assert_stacked(
        &render(&base, label("ABC تم")),
        &render(&base, label("ABC تمّ")),
        &page,
    );
    assert!(prepare(&base, &plan(label("ABC \u{10FFFF}")), HexCapacity::KiB32).is_err());
}

/// A page that is turned and cropped, with one slot that its author placed.
fn authored(rotation: u16, rect: [i32; 4]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("xref\n0 6\n0000000000 65535 f \n");
    let content = "1 g 0 0 400 300 re f";
    let [x0, y0, x1, y1] = rect;
    for (i, body) in [
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R] >> >>".to_owned(),
        "<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_owned(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /CropBox [30 20 370 280] /Rotate {rotation} /Contents 4 0 R /Resources << >> /Annots [5 0 R] >>"),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        format!("<< /Type /Annot /Subtype /Widget /FT /Sig /T (slot) /F 4 /P 3 0 R /Rect [{x0} {y0} {x1} {y1}] >>"),
    ]
    .iter()
    .enumerate()
    {
        table.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).bytes());
    }
    let start = pdf.len();
    pdf.extend(
        format!("{table}trailer\n<< /Root 1 0 R /Size 6 >>\nstartxref\n{start}\n%%EOF\n").bytes(),
    );
    pdf
}

/// What the viewer draws over a slot has to lie exactly on what the signature paints in it.
#[test]
fn rotated_cropped_page_overlay_matches_pdf_rectangle() {
    let red = encode_png(8, 8, &[255, 0, 0, 255].repeat(64)).unwrap();
    for rotation in [0, 90, 180, 270] {
        let pdf = authored(rotation, [60, 50, 160, 90]);
        let slot = Document::open(pdf.clone(), LIMITS)
            .unwrap()
            .signature_slots()
            .remove(0);
        let r = slot.rect;
        let (w, h) = if rotation % 180 == 0 {
            (100., 40.)
        } else {
            (40., 100.)
        };
        assert!((r.w - w).abs() < 0.01 && (r.h - h).abs() < 0.01, "{r:?}");
        let prepared = prepare_slot(
            &VerifiedBase::new(pdf, LIMITS).unwrap(),
            &slot,
            "20261217100000Z",
            Appearance {
                stamp_png: Some(red.clone()),
                ..Appearance::default()
            },
            SignatureStatement::default(),
            HexCapacity::KiB32,
        )
        .unwrap();
        let signed = embed(prepared, &[0x30, 3, 2, 1, 1]).unwrap();
        let page = render_checked(
            &Document::open(signed.bytes, LIMITS).unwrap(),
            0,
            2.,
            RenderOptions::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let width = page.width as usize;
        let (mut left, mut right, mut top, mut bottom) = (width, 0, usize::MAX, 0);
        for (i, p) in page.rgba.as_chunks::<4>().0.iter().enumerate() {
            if p[0] > 200 && p[1] < 60 {
                let (x, y) = (i % width, i / width);
                left = left.min(x);
                right = right.max(x + 1);
                top = top.min(y);
                bottom = bottom.max(y + 1);
            }
        }
        for (painted, shown) in [
            (left, r.x),
            (top, r.y),
            (right, r.x + r.w),
            (bottom, r.y + r.h),
        ] {
            assert!(
                (painted as f32 - shown * 2.).abs() <= 1.5,
                "{rotation}: {painted} is not at {shown}"
            );
        }
    }
}
