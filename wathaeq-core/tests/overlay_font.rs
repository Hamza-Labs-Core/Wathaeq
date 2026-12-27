// SPDX-License-Identifier: MPL-2.0
//! Arabic watermarks, headers and footers: written with an embedded font, found by search, and
//! as large on the page as English ones.

use wathaeq_core::{
    find_matches, Document, EditSession, HeaderFooterConfig, Limits, OverlayLayer, PageSize,
    SaveMode, WatermarkConfig, WatermarkContent, ARABIC_FONT,
};

fn blank() -> EditSession {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] >>",
    ]
    .iter()
    .enumerate()
    {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(b"xref\n0 4\n0000000000 65535 f \n");
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    EditSession::open(out, Limits::standalone()).unwrap()
}

fn marked(text: &str, angle_deg: f32, font_bytes: Option<Vec<u8>>, mode: SaveMode) -> Vec<u8> {
    let mut session = blank();
    session
        .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Text {
                text: text.into(),
                font_size: 0.0,
                color: [0.4; 3],
            },
            angle_deg,
            font_bytes,
            ..Default::default()
        }))
        .unwrap();
    session.save_bytes(mode).unwrap()
}

fn found(bytes: &[u8], text: &str) -> usize {
    let doc = Document::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let page = doc.page_text(0).unwrap();
    let found = find_matches(0, &page.text, text).len();
    if found == 0 {
        eprintln!("{text} is not in {:?}", page.text);
    }
    found
}

/// Left, top, right and bottom of the letters on the first page.
fn covered(bytes: &[u8]) -> [f32; 4] {
    let doc = Document::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let page = doc.page_text(0).unwrap();
    page.glyphs.iter().fold(
        [f32::MAX, f32::MAX, f32::MIN, f32::MIN],
        |[l, t, r, b], g| {
            let at = g.rect;
            [
                l.min(at.x),
                t.min(at.y),
                r.max(at.x + at.w),
                b.max(at.y + at.h),
            ]
        },
    )
}

fn contains(bytes: &[u8], what: &str) -> bool {
    bytes.windows(what.len()).any(|w| w == what.as_bytes())
}

#[test]
fn an_arabic_watermark_is_found_after_saving() {
    for mode in [SaveMode::Compact, SaveMode::Incremental] {
        for angle in [45.0, 0.0, -45.0] {
            for text in [
                "سري",
                "سري للغاية",
                "سِرِّيّ",
                "لا للنسخ",
                "الأصل والإذن",
                "نسخة 123",
                "نسخة ١٢٣",
            ] {
                let saved = marked(text, angle, None, mode);
                assert_eq!(found(&saved, text), 1, "{text} at {angle}");
            }
            let both = marked("مسودة Draft", angle, None, mode);
            assert_eq!(found(&both, "مسودة"), 1);
            assert_eq!(found(&both, "Draft"), 1);
        }
    }
}

#[test]
fn mixed_watermark_uses_two_searchable_fonts() {
    let saved = marked("Approved ✓ محمد ﷺ الله ﷻ", 0.0, None, SaveMode::Incremental);
    assert_eq!(
        saved.windows(11).filter(|w| *w == b"/FontFile2 ").count(),
        2
    );
    for word in ["Approved", "محمد", "ﷺ", "ﷻ", "✓"] {
        assert_eq!(found(&saved, word), 1, "{word}");
    }
}

#[test]
fn text_is_copied_in_reading_order() {
    let doc = Document::open(
        marked("سري للغاية", 0.0, None, SaveMode::Compact),
        Limits::standalone(),
    )
    .unwrap();
    assert_eq!(doc.page_text(0).unwrap().text.trim(), "سري للغاية");
}

#[test]
fn only_the_letters_used_are_embedded() {
    let saved = marked("سري", 45.0, None, SaveMode::Incremental);
    assert!(contains(&saved, "/FontFile2"));
    assert!(!contains(&saved, "/Type3"));
    let small = saved.len() < ARABIC_FONT.len() / 4;
    assert!(small, "the whole font was embedded");
    let english = marked("CONFIDENTIAL", 45.0, None, SaveMode::Incremental);
    assert!(!contains(&english, "/FontFile2"));
}

#[test]
fn arabic_spans_the_page_as_english_does() {
    for text in ["CONFIDENTIAL", "سري", "سري للغاية", "Draft"] {
        let saved = marked(text, 0.0, None, SaveMode::Compact);
        let [left, _, right, _] = covered(&saved);
        let wide = (right - left) / 595.0;
        assert!((0.4..0.8).contains(&wide), "{text} covers {wide}");
        let middle = (left + right) / 2.0 / 595.0;
        assert!((0.45..0.55).contains(&middle), "{text} is at {middle}");
    }
    // A long text is made smaller, so none of it falls off the page.
    let long = "هذه الوثيقة سرية ولا يجوز نسخها أو توزيعها دون إذن مكتوب من الإدارة";
    let [left, _, right, _] = covered(&marked(long, 0.0, None, SaveMode::Compact));
    assert!(left > 0.0 && right < 595.0);
}

#[test]
fn headers_and_footers_use_the_same_font_once() {
    let mut session = blank();
    session.insert_blank_pages(1, 1, PageSize::A4).unwrap();
    session
        .add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
            header_right: "تقريرُ الإدارة".into(),
            footer_center: "صفحة <<Page>> من <<TotalPages>>".into(),
            footer_left: "Report 7".into(),
            rtl: true,
            ..Default::default()
        }))
        .unwrap();
    let saved = session.save_bytes(SaveMode::Incremental).unwrap();
    assert!(!contains(&saved, "/Type3"));
    assert_eq!(found(&saved, "تقريرُ الإدارة"), 1);
    assert_eq!(found(&saved, "صفحة 1 من 2"), 1);
    assert_eq!(found(&saved, "Report"), 1);
    assert_eq!(
        saved.windows(11).filter(|w| *w == b"/FontFile2 ").count(),
        1
    );
}

#[test]
fn headers_and_footers_share_one_sign_subset() {
    let mut session = blank();
    session
        .add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
            header_right: "محمد ﷺ".into(),
            footer_center: "الله ﷻ".into(),
            footer_left: "Report ✓".into(),
            ..Default::default()
        }))
        .unwrap();
    let saved = session.save_bytes(SaveMode::Incremental).unwrap();
    assert_eq!(
        saved.windows(11).filter(|w| *w == b"/FontFile2 ").count(),
        2
    );
    for sign in ["ﷺ", "ﷻ", "✓"] {
        assert_eq!(found(&saved, sign), 1);
    }
}

#[test]
fn letters_no_font_has_are_refused() {
    let mut session = blank();
    let refused = session
        .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Text {
                text: "署名".into(),
                font_size: 0.0,
                color: [0.4; 3],
            },
            ..Default::default()
        }))
        .and_then(|()| session.save_bytes(SaveMode::Compact));
    assert!(refused.is_err());
}
