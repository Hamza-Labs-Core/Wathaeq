// SPDX-License-Identifier: MPL-2.0
//! TDD tests for Issue #29: Copy & export Arabic text from a PDF in the right reading order,
//! preserving Lam-Alef ligatures, diacritic marks (harakat/shadda), mixed Arabic/English/numbers,
//! and matching search results.

use pdf_writer::{Content, Name, Pdf, Rect as WriterRect, Ref, Str};
use wathaeq_core::{
    export_text, find_matches, Document, EditSession, HeaderFooterConfig, Limits, OverlayLayer,
    SaveMode, TextExportFormat, WatermarkConfig, WatermarkContent,
};

/// Build a synthetic PDF with a custom Type3 font whose glyphs map 1-byte codes `0x20..`
/// via `/ToUnicode` to arbitrary Unicode strings (including Arabic letters, Presentation Forms,
/// Lam-Alef ligatures, combining marks with zero width, English letters, and digits).
///
/// Each entry in `glyph_table` is `(char_code, width_units_1000, unicode_str)`.
/// `content_ops` is raw PDF page content stream operators referencing `/F1`.
fn build_unicode_pdf(glyph_table: &[(u8, i32, &str)], content_ops: &[u8]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages = Ref::new(2);
    let page = Ref::new(3);
    let content = Ref::new(4);
    let font = Ref::new(5);
    let tounicode = Ref::new(6);
    let encoding = Ref::new(7);
    let char_procs = Ref::new(8);

    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    {
        let mut p = pdf.page(page);
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.parent(pages);
        p.contents(content);
        p.resources().fonts().pair(Name(b"F1"), font);
    }
    pdf.stream(content, content_ops);

    let first_char = glyph_table.iter().map(|(c, _, _)| *c).min().unwrap_or(32);
    let last_char = glyph_table.iter().map(|(c, _, _)| *c).max().unwrap_or(32);

    let mut widths = vec![500i32; (last_char - first_char) as usize + 1];
    let mut proc_refs: Vec<(String, Ref, i32)> = Vec::new();
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n\
         12 dict begin\n\
         begincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Test-UCS def\n\
         /CMapType 2 def\n\
         1 begincodespacerange\n<00> <FF>\nendcodespacerange\n",
    );
    cmap.push_str(&format!("{} beginbfchar\n", glyph_table.len()));
    for (next_id, &(code, w, uni)) in (9i32..).zip(glyph_table.iter()) {
        widths[(code - first_char) as usize] = w;
        let gname = format!("g{code:02X}");
        let r = Ref::new(next_id);
        proc_refs.push((gname, r, w));
        let mut hex = String::new();
        for u in uni.encode_utf16() {
            hex.push_str(&format!("{u:04X}"));
        }
        cmap.push_str(&format!("<{code:02X}> <{hex}>\n"));
    }
    cmap.push_str("endbfchar\nendcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    pdf.stream(tounicode, cmap.as_bytes());

    for (_, r, w) in &proc_refs {
        let stream = format!("{w} 0 0 0 {w} 700 d1\n");
        pdf.stream(*r, stream.as_bytes());
    }

    {
        let mut cp = pdf.indirect(char_procs).dict();
        for (name, r, _) in &proc_refs {
            cp.pair(Name(name.as_bytes()), *r);
        }
    }
    {
        let mut enc = pdf.indirect(encoding).dict();
        enc.pair(Name(b"Type"), Name(b"Encoding"));
        let mut diffs = enc.insert(Name(b"Differences")).array();
        for &(code, _, _) in glyph_table {
            let gname = format!("g{code:02X}");
            diffs.item(i32::from(code));
            diffs.item(Name(gname.as_bytes()));
        }
    }
    {
        let mut f = pdf.indirect(font).dict();
        f.pair(Name(b"Type"), Name(b"Font"));
        f.pair(Name(b"Subtype"), Name(b"Type3"));
        f.insert(Name(b"FontBBox"))
            .array()
            .items([0i32, -200, 1000, 900]);
        f.insert(Name(b"FontMatrix"))
            .array()
            .items([0.001f32, 0.0, 0.0, 0.001, 0.0, 0.0]);
        f.pair(Name(b"CharProcs"), char_procs);
        f.pair(Name(b"Encoding"), encoding);
        f.pair(Name(b"FirstChar"), i32::from(first_char));
        f.pair(Name(b"LastChar"), i32::from(last_char));
        f.insert(Name(b"Widths")).array().items(widths);
        f.pair(Name(b"ToUnicode"), tounicode);
    }

    pdf.finish()
}

/// Helper to register a sequence of `(unicode_str, width)` entries and encode them into bytes.
struct GlyphBuilder {
    entries: Vec<(u8, i32, String)>,
}

impl GlyphBuilder {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn code_for(&mut self, uni: &str, width: i32) -> u8 {
        if let Some((c, _, _)) = self
            .entries
            .iter()
            .find(|(_, w, u)| u == uni && *w == width)
        {
            return *c;
        }
        let code = 0x20u8 + self.entries.len() as u8;
        assert!(code < 0xFE, "too many test glyphs");
        self.entries.push((code, width, uni.to_string()));
        code
    }

    fn encode_chars(&mut self, items: &[(&str, i32)]) -> Vec<u8> {
        items.iter().map(|&(s, w)| self.code_for(s, w)).collect()
    }

    fn table(&self) -> Vec<(u8, i32, &str)> {
        self.entries
            .iter()
            .map(|(c, w, s)| (*c, *w, s.as_str()))
            .collect()
    }
}

#[test]
fn harakat_marks_stay_after_base_in_both_base_first_and_harfbuzz_mark_first_streams() {
    let mut gb = GlyphBuilder::new();

    // Line 1 (Layout 1: Word / LibreOffice / Wathaeq overlay):
    // Logical: "مُحَمَّد" -> visual LTR stream: [د, م, ّ(0), َ(0), ح, َ(0), م, ُ(0)]
    let line1 = gb.encode_chars(&[
        ("د", 450),
        ("م", 500),
        ("\u{0651}", 0), // Shadda
        ("\u{064E}", 0), // Fatha
        ("ح", 500),
        ("\u{064E}", 0), // Fatha
        ("م", 500),
        ("\u{064F}", 0), // Damma
    ]);

    // Line 2 (Layout 2: HarfBuzz / Chrome / Skia visual-LTR reversal):
    // Logical: "بِسْمِ" -> HarfBuzz visual LTR stream: [ِ(0), م, ْ(0), س, ِ(0), ب]
    let line2 = gb.encode_chars(&[
        ("\u{0650}", 0), // Kasra before م
        ("م", 500),
        ("\u{0652}", 0), // Sukun before س
        ("س", 600),
        ("\u{0650}", 0), // Kasra before ب
        ("ب", 500),
    ]);

    // Line 3 (Presentation-Form diacritics U+FE76 / U+FC60 must NOT inject spaces or tatweels):
    // Logical: "مُحَمَّد" using U+FE78 (Damma iso), U+FE76 (Fatha iso), U+FC60 (Shadda+Fatha iso)
    let line3 = gb.encode_chars(&[
        ("\u{FEAA}", 450), // د final
        ("\u{FEE4}", 500), // م medial
        ("\u{FC60}", 0),   // Shadda + Fatha ligature
        ("\u{FEA4}", 500), // ح medial
        ("\u{FE76}", 0),   // Fatha isolated
        ("\u{FEE3}", 500), // م initial
        ("\u{FE78}", 0),   // Damma isolated
    ]);

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 16.0);
    c.next_line(100.0, 700.0);
    c.show(Str(&line1));
    c.next_line(0.0, -40.0);
    c.show(Str(&line2));
    c.next_line(0.0, -40.0);
    c.show(Str(&line3));
    c.end_text();

    let bytes = build_unicode_pdf(&gb.table(), &c.finish());
    let doc = Document::open(bytes, Limits::attachment()).unwrap();
    let pt = doc.page_text(0).unwrap();
    let lines: Vec<&str> = pt.text.lines().collect();
    assert_eq!(lines.len(), 3, "expected 3 lines, got: {:?}", pt.text);
    assert_eq!(
        lines[0], "م\u{064F}ح\u{064E}م\u{0651}\u{064E}د",
        "Layout 1 marks must stay after their base letters"
    );
    assert_eq!(
        lines[1], "بِسْمِ",
        "Layout 2 (HarfBuzz mark-first) marks must attach to following base"
    );
    assert_eq!(
        lines[2], "م\u{064F}ح\u{064E}م\u{0651}\u{064E}د",
        "Presentation-form diacritics must normalize without inserting spaces"
    );

    // Search without diacritics MUST find both "محمد" lines and "بسم"!
    assert_eq!(doc.search("محمد").len(), 2, "search should find both محمد lines");
    assert_eq!(doc.search("بسم").len(), 1, "search should find بسم");
}

#[test]
fn lam_alef_ligatures_and_tj_word_spaces_extract_and_search_cleanly() {
    let mut gb = GlyphBuilder::new();

    // Word 1 (right): "السلام" using Presentation Form Lam-Alef final (U+FEFC)
    // Word 2 (left):  "لأهل" using ToUnicode multi-char BfString "لأ"
    // Separated by a TJ horizontal adjustment (NO space glyph!)
    let w_left = gb.encode_chars(&[
        ("\u{FEDE}", 420), // ل final
        ("\u{FEEC}", 460), // ه medial
        ("لأ", 520),       // Lam-Alef with hamza ligature
    ]);
    let w_right = gb.encode_chars(&[
        ("\u{FEE1}", 500), // م isolated
        ("\u{FEFC}", 560), // ﻼ Lam-Alef final
        ("\u{FEB3}", 520), // س initial
        ("\u{FEDE}", 360), // ل
        ("\u{FE8D}", 280), // ا
    ]);

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 16.0);
    c.next_line(100.0, 700.0);
    {
        let mut tj = c.show_positioned();
        let mut arr = tj.items();
        arr.show(Str(&w_left));
        arr.adjust(-450.0); // 0.45 em visual space between the two words
        arr.show(Str(&w_right));
    }
    c.end_text();

    let bytes = build_unicode_pdf(&gb.table(), &c.finish());
    let doc = Document::open(bytes, Limits::attachment()).unwrap();
    let pt = doc.page_text(0).unwrap();
    assert_eq!(
        pt.text.trim(),
        "السلام لأهل",
        "Lam-Alef ligatures and TJ word spacing must reconstruct logical Arabic: {:?}",
        pt.text
    );

    // Search must find both words and the full phrase (including with hamza folding).
    assert_eq!(doc.search("السلام لأهل").len(), 1);
    assert_eq!(doc.search("السلام لاهل").len(), 1);
    assert_eq!(doc.search("لاهل").len(), 1);
    // Searching with a presentation-form Lam-Alef must also match!
    assert_eq!(find_matches(0, &pt.text, "الس\u{FEFC}م").len(), 1);
}

#[test]
fn mixed_arabic_english_numbers_and_brackets_keep_reading_order_on_ltr_and_rtl_lines() {
    let mut gb = GlyphBuilder::new();

    // Line 1: LTR-dominant line containing an Arabic phrase with an embedded number!
    // Logical: "Quarterly Financial Report: تقرير 2026 المالي"
    // Visual LTR: "Quarterly Financial Report: " + "يلاملا" + " " + "2026" + " " + "ريرقت"
    let mut l1_items: Vec<(&str, i32)> = Vec::new();
    for ch in "Quarterly Financial Report: ".chars() {
        l1_items.push((Box::leak(ch.to_string().into_boxed_str()), 500));
    }
    for s in ["ي", "ل", "ا", "م", "ل", "ا", " ", "2", "0", "2", "6", " ", "ر", "ي", "ر", "ق", "ت"] {
        l1_items.push((s, 500));
    }
    let l1 = gb.encode_chars(&l1_items);

    // Line 2: RTL-dominant line with English + numbers + mirrored brackets around Arabic:
    // Logical: "برنامج Wathaeq 2026 (نسخة معتمدة)"
    // Visual LTR: "(" + "ةدمتعم ةخسن" + ")" + " " + "Wathaeq 2026" + " " + "جمانرب"
    let mut l2_items: Vec<(&str, i32)> = Vec::new();
    for s in ["(", "ة", "د", "م", "ت", "ع", "م", " ", "ة", "خ", "س", "ن", ")", " "] {
        l2_items.push((s, 500));
    }
    for ch in "Wathaeq 2026".chars() {
        l2_items.push((Box::leak(ch.to_string().into_boxed_str()), 500));
    }
    for s in [" ", "ج", "م", "ا", "ن", "ر", "ب"] {
        l2_items.push((s, 500));
    }
    let l2 = gb.encode_chars(&l2_items);

    // Line 3: RTL line with Eastern Arabic-Indic digits:
    // Logical: "الصفحة ١٢ من ٤٥"
    // Visual LTR: "٤٥" + " " + "نم" + " " + "١٢" + " " + "ةحفصلا"
    let l3 = gb.encode_chars(&[
        ("٤", 500),
        ("٥", 500),
        (" ", 300),
        ("ن", 500),
        ("م", 500),
        (" ", 300),
        ("١", 500),
        ("٢", 500),
        (" ", 300),
        ("ة", 500),
        ("ح", 500),
        ("ف", 500),
        ("ص", 500),
        ("ل", 500),
        ("ا", 500),
    ]);

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    c.next_line(50.0, 720.0);
    c.show(Str(&l1));
    c.next_line(0.0, -36.0);
    c.show(Str(&l2));
    c.next_line(0.0, -36.0);
    c.show(Str(&l3));
    c.end_text();

    let bytes = build_unicode_pdf(&gb.table(), &c.finish());
    let doc = Document::open(bytes, Limits::attachment()).unwrap();
    let pt = doc.page_text(0).unwrap();
    let lines: Vec<&str> = pt.text.lines().collect();
    assert_eq!(lines.len(), 3, "got: {:?}", pt.text);
    assert_eq!(
        lines[0],
        "Quarterly Financial Report: تقرير 2026 المالي",
        "Embedded Arabic phrase with number on LTR line must stay in reading order"
    );
    assert_eq!(
        lines[1],
        "برنامج Wathaeq 2026 (نسخة معتمدة)",
        "RTL line with English, digits, and parenthesized Arabic must mirror brackets cleanly"
    );
    assert_eq!(
        lines[2],
        "الصفحة ١٢ من ٤٥",
        "RTL line with Eastern Arabic-Indic digits must preserve reading order"
    );

    // Exported plain text & HTML must match and search must find every phrase.
    let plain = export_text(&doc, None, TextExportFormat::PlainText).unwrap();
    assert!(plain.contains("تقرير 2026 المالي"));
    assert!(plain.contains("برنامج Wathaeq 2026 (نسخة معتمدة)"));
    assert!(plain.contains("الصفحة ١٢ من ٤٥"));
    assert_eq!(doc.search("تقرير 2026 المالي").len(), 1);
    assert_eq!(doc.search("نسخة معتمدة").len(), 1);
    assert_eq!(doc.search("الصفحة 12 من 45").len(), 1);
}

#[test]
fn fill_stroke_faux_bold_does_not_duplicate_arabic_letters() {
    let mut gb = GlyphBuilder::new();
    let word = gb.encode_chars(&[
        ("ق", 500),
        ("ئ", 500),
        ("ا", 300),
        ("ث", 500),
        ("و", 450),
    ]);

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 16.0);
    c.set_text_rendering_mode(pdf_writer::types::TextRenderingMode::FillStroke);
    c.next_line(100.0, 700.0);
    c.show(Str(&word));
    c.end_text();

    let bytes = build_unicode_pdf(&gb.table(), &c.finish());
    let doc = Document::open(bytes, Limits::attachment()).unwrap();
    let pt = doc.page_text(0).unwrap();
    assert_eq!(pt.text.trim(), "وثائق", "2 Tr FillStroke must not duplicate glyphs");
    assert_eq!(doc.search("وثائق").len(), 1);
}

#[test]
fn rtl_positioned_stream_and_wathaeq_overlays_extract_in_exact_reading_order() {
    // 1. RTL content stream where glyphs are emitted right-to-left using negative Td moves.
    let mut gb = GlyphBuilder::new();
    let chars = ["و", "ث", "ا", "ئ", "ق"];
    let codes: Vec<u8> = chars.iter().map(|s| gb.code_for(s, 500)).collect();

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 16.0);
    c.next_line(300.0, 700.0);
    for (idx, &code) in codes.iter().enumerate() {
        if idx > 0 {
            c.next_line(-9.0, 0.0);
        }
        c.show(Str(&[code]));
    }
    c.end_text();

    let bytes = build_unicode_pdf(&gb.table(), &c.finish());
    let doc = Document::open(bytes, Limits::attachment()).unwrap();
    assert_eq!(doc.page_text(0).unwrap().text.trim(), "وثائق");

    // 2. Roundtrip through Wathaeq's own Arabic overlay writer with Lam-Alef + harakat + digits.
    let mut base = Pdf::new();
    base.catalog(Ref::new(1)).pages(Ref::new(2));
    base.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = base.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
    }
    base.stream(Ref::new(4), b"");

    let mut sess = EditSession::open(base.finish(), Limits::standalone()).unwrap();
    sess.add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
        header_center: "السَّلامُ عَليكُم — تقرير ٢٠٢٦".to_string(),
        footer_center: "صفحة <<Page>> من <<TotalPages>>".to_string(),
        rtl: true,
        ..Default::default()
    }))
    .unwrap();
    sess.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
        content: WatermarkContent::Text {
            text: "وثيقة رسمية".to_string(),
            font_size: 28.0,
            color: [0.3, 0.3, 0.3],
        },
        angle_deg: 0.0,
        ..Default::default()
    }))
    .unwrap();
    let saved = sess.save_bytes(SaveMode::Compact).unwrap();
    let reopened = Document::open(saved, Limits::standalone()).unwrap();
    let text = reopened.page_text(0).unwrap().text.clone();
    assert!(
        text.contains("السَّلامُ عَليكُم"),
        "expected intact Arabic header with Lam-Alef & harakat, got: {text:?}"
    );
    assert!(
        text.contains("وثيقة رسمية"),
        "expected intact Arabic watermark, got: {text:?}"
    );
    assert_eq!(reopened.search("السلام عليكم").len(), 1);
    assert_eq!(reopened.search("وثيقة رسمية").len(), 1);
    assert_eq!(reopened.search("تقرير 2026").len(), 1);
}

#[test]
fn search_ignores_invisible_bidi_and_joiner_controls() {
    let haystack = "اللغة \u{200F}ال\u{200D}عربية\u{200C} الفصحى";
    let hits = find_matches(0, haystack, "اللغة العربية الفصحى");
    assert_eq!(hits.len(), 1, "search must match across ZWJ/ZWNJ/RLM controls");
    assert_eq!(&haystack[hits[0].start..hits[0].end], haystack);
}
