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
    let selected = export_text(&doc, Some(&[0]), TextExportFormat::PlainText).unwrap();
    assert_eq!(selected, plain);
    assert_eq!(selected, doc.page_text(0).unwrap().text.trim_end());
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

#[test]
fn faux_bold_dedup_keeps_distinct_filled_and_stroked_glyphs_at_same_origin() {
    // Reproducer for 40.pdf: filled 'A' at (10, 300) followed by stroked 'B' (`1 Tr`) at the
    // EXACT same origin must extract "AB", never deduplicating distinct glyphs.
    let mut gb = GlyphBuilder::new();
    let a = gb.encode_chars(&[("A", 667)]);
    let b = gb.encode_chars(&[("B", 667)]);

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 24.0);
    c.next_line(10.0, 300.0);
    c.show(Str(&a));
    c.next_line(0.0, 0.0);
    c.set_text_rendering_mode(pdf_writer::types::TextRenderingMode::Stroke);
    c.show(Str(&b));
    c.end_text();

    let bytes = build_unicode_pdf(&gb.table(), &c.finish());
    let doc = Document::open(bytes, Limits::attachment()).unwrap();
    let pt = doc.page_text(0).unwrap();
    assert_eq!(
        pt.text.trim(),
        "AB",
        "filled A then stroked B at same origin must extract AB, got {:?}",
        pt.text
    );
}

#[test]
fn selection_rects_never_merges_closely_spaced_lines() {
    // Reproducer for selection.pdf: 24pt font with 13.6pt line spacing (`0 -13.6 Td`).
    // Selecting "black\nblue" must yield TWO separate line rectangles, never one wide merged box.
    let mut gb = GlyphBuilder::new();
    let encode_ascii = |gb: &mut GlyphBuilder, s: &str| -> Vec<u8> {
        let items: Vec<(String, i32)> = s
            .chars()
            .map(|ch| (ch.to_string(), if ch == ' ' { 278 } else { 556 }))
            .collect();
        let refs: Vec<(&str, i32)> = items.iter().map(|(t, w)| (t.as_str(), *w)).collect();
        gb.encode_chars(&refs)
    };
    let line1 = encode_ascii(&mut gb, "red                          black");
    let line2 = encode_ascii(&mut gb, "blue                       green");

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 24.0);
    c.next_line(10.0, 300.0);
    c.show(Str(&line1));
    c.next_line(0.0, -13.6);
    c.show(Str(&line2));
    c.end_text();

    let bytes = build_unicode_pdf(&gb.table(), &c.finish());
    let doc = Document::open(bytes, Limits::attachment()).unwrap();
    let pt = doc.page_text(0).unwrap();
    let start = pt.text.find("black").expect("black in extracted text");
    let end = pt.text.find("blue").expect("blue in extracted text") + "blue".len();
    let rects = pt.selection_rects(start..end);
    assert_eq!(
        rects.len(),
        2,
        "selection across two closely spaced lines must stay 2 separate rects, got {rects:?}"
    );
    assert!(
        rects.iter().all(|r| r.w < 120.0),
        "neither line rect should swallow unselected middle words: {rects:?}"
    );
}

#[test]
fn letter_spaced_tc_and_td_runs_do_not_split_words() {
    // Reproducer for tracking.pdf (`24 Tf 7 Tc (BILL 11)`) and trackedchrome.pdf (per-glyph Td).
    let mut gb = GlyphBuilder::new();
    let encode_ascii = |gb: &mut GlyphBuilder, s: &str| -> Vec<u8> {
        let items: Vec<(String, i32)> = s
            .chars()
            .map(|ch| (ch.to_string(), if ch == ' ' { 278 } else { 556 }))
            .collect();
        let refs: Vec<(&str, i32)> = items.iter().map(|(t, w)| (t.as_str(), *w)).collect();
        gb.encode_chars(&refs)
    };

    // Case 1: PDF `7 Tc` tracking on 24pt font
    let bill = encode_ascii(&mut gb, "BILL 11");
    let mut c1 = Content::new();
    c1.begin_text();
    c1.set_font(Name(b"F1"), 24.0);
    c1.next_line(10.0, 300.0);
    c1.set_char_spacing(7.0);
    c1.show(Str(&bill));
    c1.end_text();

    let doc1 = Document::open(build_unicode_pdf(&gb.table(), &c1.finish()), Limits::attachment())
        .unwrap();
    let pt1 = doc1.page_text(0).unwrap();
    assert_eq!(
        pt1.text.trim(),
        "BILL 11",
        "7 Tc tracking must not split BILL 11 into letters: {:?}",
        pt1.text
    );
    assert_eq!(doc1.search("BILL").len(), 1);

    // Case 2: Chrome-style CSS `letter-spacing: 0.28em` via per-glyph Td on 32pt font
    let mut c2 = Content::new();
    c2.begin_text();
    c2.set_font(Name(b"F1"), 32.0);
    c2.next_line(10.0, 300.0);
    for (idx, ch) in "BILL 11".chars().enumerate() {
        let code = gb.code_for(&ch.to_string(), if ch == ' ' { 278 } else { 556 });
        if idx > 0 {
            let prev_w = if "BILL 11".as_bytes()[idx - 1] == b' ' {
                32.0 * 0.278
            } else {
                32.0 * 0.556
            };
            c2.next_line(prev_w + 8.96, 0.0);
        }
        c2.show(Str(&[code]));
    }
    c2.end_text();

    let doc2 = Document::open(build_unicode_pdf(&gb.table(), &c2.finish()), Limits::attachment())
        .unwrap();
    let pt2 = doc2.page_text(0).unwrap();
    assert_eq!(
        pt2.text.trim(),
        "BILL 11",
        "CSS Td letter-spacing must not split BILL 11 into letters: {:?}",
        pt2.text
    );
    assert_eq!(doc2.search("BILL").len(), 1);
}

#[test]
fn mixed_direction_alignment_url_email_phone_and_no_lost_spaces() {
    let mut gb = GlyphBuilder::new();
    let encode_str = |gb: &mut GlyphBuilder, s: &str| -> Vec<u8> {
        let items: Vec<(String, i32)> = s
            .chars()
            .map(|ch| (ch.to_string(), if ch == ' ' { 280 } else { 500 }))
            .collect();
        let refs: Vec<(&str, i32)> = items.iter().map(|(t, w)| (t.as_str(), *w)).collect();
        gb.encode_chars(&refs)
    };

    // Case 1: Right-aligned RTL line with more Latin than Arabic ("تقرير Annual Report 2026")
    let annual = encode_str(&mut gb, "Annual Report 2026");
    let taqrir_vis = encode_str(&mut gb, " ريرقت");
    let mut c1 = Content::new();
    c1.begin_text();
    c1.set_font(Name(b"F1"), 20.0);
    c1.next_line(350.0, 720.0);
    c1.show(Str(&annual));
    c1.end_text();
    c1.begin_marked_content(Name(b"ReversedChars"));
    c1.begin_text();
    c1.set_font(Name(b"F1"), 20.0);
    c1.next_line(530.0, 720.0);
    c1.show(Str(&taqrir_vis));
    c1.end_text();
    c1.end_marked_content();
    let d1 = Document::open(build_unicode_pdf(&gb.table(), &c1.finish()), Limits::attachment())
        .unwrap();
    assert_eq!(d1.page_text(0).unwrap().text.trim(), "تقرير Annual Report 2026");

    // Case 2: Left-aligned LTR line with more Arabic than Latin ("Report: تقرير 2026 المالي")
    let rep = encode_str(&mut gb, "Report: ");
    let mali_vis = encode_str(&mut gb, "يلاملا ");
    let yr = encode_str(&mut gb, "2026");
    let taqrir2_vis = encode_str(&mut gb, " ريرقت");
    let mut c2 = Content::new();
    c2.begin_text();
    c2.set_font(Name(b"F1"), 20.0);
    c2.next_line(12.0, 720.0);
    c2.show(Str(&rep));
    c2.end_text();
    c2.begin_marked_content(Name(b"ReversedChars"));
    c2.begin_text();
    c2.set_font(Name(b"F1"), 20.0);
    c2.next_line(92.0, 720.0);
    c2.show(Str(&mali_vis));
    c2.end_text();
    c2.end_marked_content();
    c2.begin_text();
    c2.set_font(Name(b"F1"), 20.0);
    c2.next_line(162.0, 720.0);
    c2.show(Str(&yr));
    c2.end_text();
    c2.begin_marked_content(Name(b"ReversedChars"));
    c2.begin_text();
    c2.set_font(Name(b"F1"), 20.0);
    c2.next_line(202.0, 720.0);
    c2.show(Str(&taqrir2_vis));
    c2.end_text();
    c2.end_marked_content();
    let d2 = Document::open(build_unicode_pdf(&gb.table(), &c2.finish()), Limits::attachment())
        .unwrap();
    assert_eq!(d2.page_text(0).unwrap().text.trim(), "Report: تقرير 2026 المالي");

    // Case 3: Right-aligned RTL line with URL ("رابط https://example.org/path?q=1 هنا")
    let huna_vis = encode_str(&mut gb, "انه ");
    let url = encode_str(&mut gb, "https://example.org/path?q=1");
    let rabit_vis = encode_str(&mut gb, " طبار");
    let mut c3 = Content::new();
    c3.begin_marked_content(Name(b"ReversedChars"));
    c3.begin_text();
    c3.set_font(Name(b"F1"), 16.0);
    c3.next_line(280.0, 720.0);
    c3.show(Str(&huna_vis));
    c3.end_text();
    c3.end_marked_content();
    c3.begin_text();
    c3.set_font(Name(b"F1"), 16.0);
    c3.next_line(312.0, 720.0);
    c3.show(Str(&url));
    c3.end_text();
    c3.begin_marked_content(Name(b"ReversedChars"));
    c3.begin_text();
    c3.set_font(Name(b"F1"), 16.0);
    c3.next_line(540.0, 720.0);
    c3.show(Str(&rabit_vis));
    c3.end_text();
    c3.end_marked_content();
    let d3 = Document::open(build_unicode_pdf(&gb.table(), &c3.finish()), Limits::attachment())
        .unwrap();
    assert_eq!(
        d3.page_text(0).unwrap().text.trim(),
        "رابط https://example.org/path?q=1 هنا"
    );

    // Case 4: Right-aligned RTL line with UAX #9 phone number ("الهاتف +1-212-555-0111 اليوم")
    let alyawm_vis = encode_str(&mut gb, "مويلا ");
    let n0111 = encode_str(&mut gb, "0111");
    let dash = encode_str(&mut gb, "-");
    let n555 = encode_str(&mut gb, "555");
    let n212 = encode_str(&mut gb, "212");
    let n1 = encode_str(&mut gb, "1");
    let plus_hatif_vis = encode_str(&mut gb, "+ فتاهلا");
    let mut c4 = Content::new();
    for (x, bytes, rev) in [
        (260.0f32, &alyawm_vis, true),
        (312.0, &n0111, false),
        (344.0, &dash, false),
        (352.0, &n555, false),
        (376.0, &dash, false),
        (384.0, &n212, false),
        (408.0, &dash, false),
        (416.0, &n1, false),
        (424.0, &plus_hatif_vis, true),
    ] {
        if rev {
            c4.begin_marked_content(Name(b"ReversedChars"));
        }
        c4.begin_text();
        c4.set_font(Name(b"F1"), 16.0);
        c4.next_line(x, 720.0);
        c4.show(Str(bytes));
        c4.end_text();
        if rev {
            c4.end_marked_content();
        }
    }
    let d4 = Document::open(build_unicode_pdf(&gb.table(), &c4.finish()), Limits::attachment())
        .unwrap();
    assert_eq!(
        d4.page_text(0).unwrap().text.trim(),
        "الهاتف +1-212-555-0111 اليوم"
    );
}

#[test]
fn combining_marks_are_subquadratic_and_honor_cancellation() {
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    let mut gb = GlyphBuilder::new();
    let a = gb.code_for("a", 500);
    let b = gb.code_for("b", 500);
    let fatha = gb.code_for("\u{064E}", 0);

    // 1. In-run stress: 'a' + 4000 fatha + 'b' (same pattern as m16000.pdf)
    let mut run_bytes = Vec::with_capacity(4002);
    run_bytes.push(a);
    run_bytes.resize(4001, fatha);
    run_bytes.push(b);
    let mut c1 = Content::new();
    c1.begin_text();
    c1.set_font(Name(b"F1"), 12.0);
    c1.next_line(10.0, 300.0);
    c1.show(Str(&run_bytes));
    c1.end_text();
    let doc1 = Document::open(build_unicode_pdf(&gb.table(), &c1.finish()), Limits::standalone())
        .unwrap();
    let t0 = Instant::now();
    let pt1 = doc1.page_text(0).unwrap();
    assert!(
        t0.elapsed().as_secs_f32() < 2.0,
        "in-run combining mark attachment must be O(N), took {:?}",
        t0.elapsed()
    );
    assert!(pt1.text.starts_with('a') && pt1.text.ends_with('b'));

    // 2. Separate-run stress: 4000 'a's then 4000 fathas on same baseline (same pattern as s16000.pdf)
    let bases = vec![a; 4000];
    let marks = vec![fatha; 4000];
    let mut c2 = Content::new();
    c2.begin_text();
    c2.set_font(Name(b"F1"), 12.0);
    c2.next_line(10.0, 300.0);
    c2.show(Str(&bases));
    c2.next_line(0.0, 0.0);
    c2.show(Str(&marks));
    c2.end_text();
    let c2_bytes = build_unicode_pdf(&gb.table(), &c2.finish());
    let doc2 = Document::open(c2_bytes.clone(), Limits::standalone()).unwrap();
    let t1 = Instant::now();
    let pt2 = doc2.page_text(0).unwrap();
    assert!(
        t1.elapsed().as_secs_f32() < 2.0,
        "separate-run combining mark attachment must be O(N log N), took {:?}",
        t1.elapsed()
    );
    assert!(pt2.text.contains("a\u{064E}"));

    // 3. Cooperative cancellation exits immediately with Err(Error::Cancelled).
    let doc2_fresh = Document::open(c2_bytes, Limits::standalone()).unwrap();
    let cancel = AtomicBool::new(true);
    let cancelled = doc2_fresh.page_text_cancellable(0, &cancel);
    assert!(
        matches!(cancelled, Err(wathaeq_core::Error::Cancelled)),
        "expected Cancelled, got {cancelled:?}"
    );
}

#[test]
fn faux_bold_dedup_preserves_distinct_actual_text_spans_on_identical_glyph() {
    // Reproducer for D14.pdf: identical glyph drawn twice at the same origin (Fill then Stroke)
    // inside two different `/Span << /ActualText ... >> BDC ... EMC` contexts must emit "AB".
    let mut gb = GlyphBuilder::new();
    let x_code = gb.code_for("X", 556);

    let stream = format!(
        "BT /F1 18 Tf 10 300 Td \
         /Span << /ActualText (A) >> BDC <{x_code:02X}> Tj EMC \
         0 0 Td 1 Tr \
         /Span << /ActualText (B) >> BDC <{x_code:02X}> Tj EMC \
         ET"
    );
    let doc = Document::open(build_unicode_pdf(&gb.table(), stream.as_bytes()), Limits::attachment())
        .unwrap();
    assert_eq!(
        doc.page_text(0).unwrap().text.trim(),
        "AB",
        "two distinct /ActualText spans on identical filled+stroked glyph must produce AB"
    );

    // Faux-bold (`2 Tr`) inside ONE `/ActualText` span must STILL deduplicate to a single "A".
    let faux_stream = format!(
        "BT /F1 18 Tf 10 300 Td \
         /Span << /ActualText (A) >> BDC 2 Tr <{x_code:02X}> Tj EMC \
         ET"
    );
    let doc2 = Document::open(
        build_unicode_pdf(&gb.table(), faux_stream.as_bytes()),
        Limits::attachment(),
    )
    .unwrap();
    assert_eq!(
        doc2.page_text(0).unwrap().text.trim(),
        "A",
        "2 Tr faux-bold inside one /ActualText span must still deduplicate to A"
    );
}

#[test]
fn paired_brackets_n0_handles_direction_changes_all_pairs_nested_and_unclosed() {
    let mut gb = GlyphBuilder::new();
    let enc = |gb: &mut GlyphBuilder, chars: &[&str]| -> String {
        let mut hex = String::new();
        for &ch in chars {
            let w = if ch == " " { 278 } else { 520 };
            let code = gb.code_for(ch, w);
            hex.push_str(&format!("{code:02X}"));
        }
        hex
    };

    // 1. Visual-glyph RTL (Story S17 style): visual L-to-R `د ي د ج` ` ` `(` `Chapter 12` `)` ` ` `ن ا و ن ع`
    let s17_left = enc(&mut gb, &["د", "ي", "د", "ج", " ", "("]);
    let s17_mid = enc(&mut gb, &["C", "h", "a", "p", "t", "e", "r", " ", "1", "2"]);
    let s17_right = enc(&mut gb, &[")", " ", "ن", "ا", "و", "ن", "ع"]);
    let s17_stream = format!(
        "BT /F1 16 Tf 100 700 Td <{s17_left}> Tj <{s17_mid}> Tj <{s17_right}> Tj ET"
    );
    let s17_doc = Document::open(
        build_unicode_pdf(&gb.table(), s17_stream.as_bytes()),
        Limits::attachment(),
    )
    .unwrap();
    assert_eq!(
        s17_doc.page_text(0).unwrap().text.trim(),
        "عنوان (Chapter 12) جديد"
    );

    // 2. Chrome `/ReversedChars` + `/ActualText` RTL (C17 style):
    //    visual left has `/ActualText (\))`, visual right has `/ActualText (\()`.
    let c17_left_ar = enc(&mut gb, &["د", "ي", "د", "ج", " "]);
    let c17_paren_l = enc(&mut gb, &["("]);
    let c17_paren_r = enc(&mut gb, &[")"]);
    let c17_right_ar = enc(&mut gb, &[" ", "ن", "ا", "و", "ن", "ع"]);
    let c17_stream = format!(
        "BT /F1 16 Tf 100 700 Td \
         /ReversedChars BMC <{c17_left_ar}> Tj /Span << /ActualText (\\)) >> BDC <{c17_paren_l}> Tj EMC EMC \
         <{s17_mid}> Tj \
         /ReversedChars BMC /Span << /ActualText (\\() >> BDC <{c17_paren_r}> Tj EMC <{c17_right_ar}> Tj EMC ET"
    );
    let c17_doc = Document::open(
        build_unicode_pdf(&gb.table(), c17_stream.as_bytes()),
        Limits::attachment(),
    )
    .unwrap();
    assert_eq!(
        c17_doc.page_text(0).unwrap().text.trim(),
        "عنوان (Chapter 12) جديد"
    );

    // 3. LTR line with parenthesized Arabic at end (C29 style): `Email: info@example.com (القاهرة)`
    let c29_left = enc(
        &mut gb,
        &[
            "E", "m", "a", "i", "l", ":", " ", "i", "n", "f", "o", "@", "e", "x", "a", "m", "p",
            "l", "e", ".", "c", "o", "m", " ", "(",
        ],
    );
    let c29_mid = enc(&mut gb, &["ة", "ر", "ه", "ا", "ق", "ل", "ا"]);
    let c29_right = enc(&mut gb, &[")"]);
    let c29_stream = format!(
        "BT /F1 16 Tf 40 700 Td <{c29_left}> Tj <{c29_mid}> Tj <{c29_right}> Tj ET"
    );
    let c29_doc = Document::open(
        build_unicode_pdf(&gb.table(), c29_stream.as_bytes()),
        Limits::attachment(),
    )
    .unwrap();
    assert_eq!(
        c29_doc.page_text(0).unwrap().text.trim(),
        "Email: info@example.com (القاهرة)"
    );

    // 4. All bracket pairs (`[]`, `{}`, `«»`) + nested `([Chapter 12])` + unclosed bracket on RTL line.
    let nested_l = enc(&mut gb, &["د", "ي", "د", "ج", " ", "(", "["]);
    let nested_r = enc(&mut gb, &["]", ")", " ", "ن", "ا", "و", "ن", "ع"]);
    let braces_l = enc(&mut gb, &["د", "ي", "د", "ج", " ", "{"]);
    let braces_r = enc(&mut gb, &["}", " ", "ن", "ا", "و", "ن", "ع"]);
    let guil_l = enc(&mut gb, &["د", "ي", "د", "ج", " ", "\u{00AB}"]);
    let guil_r = enc(&mut gb, &["\u{00BB}", " ", "ن", "ا", "و", "ن", "ع"]);
    let unclosed_l = enc(&mut gb, &["د", "ي", "د", "ج", " "]);
    let unclosed_r = enc(&mut gb, &[")", " ", "ن", "ا", "و", "ن", "ع"]);
    let all_stream = format!(
        "BT /F1 14 Tf \
         1 0 0 1 80 720 Tm <{nested_l}> Tj <{s17_mid}> Tj <{nested_r}> Tj \
         1 0 0 1 80 680 Tm <{braces_l}> Tj <{s17_mid}> Tj <{braces_r}> Tj \
         1 0 0 1 80 640 Tm <{guil_l}> Tj <{s17_mid}> Tj <{guil_r}> Tj \
         1 0 0 1 80 600 Tm <{unclosed_l}> Tj <{s17_mid}> Tj <{unclosed_r}> Tj ET"
    );
    let all_doc = Document::open(
        build_unicode_pdf(&gb.table(), all_stream.as_bytes()),
        Limits::attachment(),
    )
    .unwrap();
    let lines: Vec<&str> = all_doc
        .page_text(0)
        .unwrap()
        .text
        .lines()
        .map(str::trim)
        .collect();
    assert_eq!(lines[0], "عنوان ([Chapter 12]) جديد");
    assert_eq!(lines[1], "عنوان {Chapter 12} جديد");
    assert_eq!(lines[2], "عنوان «Chapter 12» جديد");
    assert!(
        lines[3].contains("عنوان") && lines[3].contains("Chapter 12") && lines[3].contains("جديد"),
        "unclosed bracket must never drop words: {:?}",
        lines[3]
    );
}

#[test]
fn digit_first_alphanumeric_names_stay_ltr_on_rtl_lines() {
    let mut gb = GlyphBuilder::new();
    let enc_str = |gb: &mut GlyphBuilder, s: &str| -> String {
        let mut hex = String::new();
        for ch in s.chars() {
            let mut buf = [0u8; 4];
            let piece = ch.encode_utf8(&mut buf);
            let w = if ch == ' ' { 278 } else { 520 };
            let code = gb.code_for(piece, w);
            hex.push_str(&format!("{code:02X}"));
        }
        hex
    };

    // C20 / S20: "مكتب 2B الطابق 4"
    let c20_tok = enc_str(&mut gb, "2B");
    let c20_r = enc_str(&mut gb, " بتكم");
    let c20_full_l = enc_str(&mut gb, "4 قباطلا ");
    let c20_stream = format!(
        "BT /F1 14 Tf 1 0 0 1 80 760 Tm <{c20_full_l}> Tj <{c20_tok}> Tj <{c20_r}> Tj ET"
    );
    let c20_doc = Document::open(
        build_unicode_pdf(&gb.table(), c20_stream.as_bytes()),
        Limits::attachment(),
    )
    .unwrap();
    assert_eq!(c20_doc.page_text(0).unwrap().text.trim(), "مكتب 2B الطابق 4");

    // Every required alphanumeric token on its own RTL line:
    let mut stream = String::from("BT /F1 14 Tf ");
    let tokens = ["3D", "5G", "A4", "7-Zip", "10th", "2FA", "COVID-19", "12-AB-34"];
    for (idx, tok) in tokens.iter().enumerate() {
        let y = 720 - (idx as i32) * 30;
        let left_ar = enc_str(&mut gb, "ديدج ");
        let mid = enc_str(&mut gb, tok);
        let right_ar = enc_str(&mut gb, " مسق");
        stream.push_str(&format!(
            "1 0 0 1 80 {y} Tm <{left_ar}> Tj <{mid}> Tj <{right_ar}> Tj "
        ));
    }
    stream.push_str("ET");

    let doc = Document::open(
        build_unicode_pdf(&gb.table(), stream.as_bytes()),
        Limits::attachment(),
    )
    .unwrap();
    let txt = doc.page_text(0).unwrap().text.clone();
    for tok in tokens {
        let expected = format!("قسم {tok} جديد");
        assert!(
            txt.contains(&expected),
            "alphanumeric token {tok} must stay intact in RTL line (expected {expected:?}), got:\n{txt}"
        );
    }
}

#[test]
fn many_ambiguous_lines_cancel_promptly() {
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    let mut gb = GlyphBuilder::new();
    let line_hex: String = "A ب"
        .chars()
        .map(|ch| {
            let mut buf = [0u8; 4];
            let code = gb.code_for(ch.encode_utf8(&mut buf), 500);
            format!("{code:02X}")
        })
        .collect();

    let mut stream = String::from("BT /F1 4 Tf ");
    for i in 0..4000 {
        let y = 13000.0 - (i as f32) * 3.0;
        stream.push_str(&format!("1 0 0 1 40 {y:.2} Tm <{line_hex}> Tj "));
    }
    stream.push_str("ET");
    let bytes = build_unicode_pdf(&gb.table(), stream.as_bytes());

    let doc = Document::open(bytes.clone(), Limits::standalone()).unwrap();
    let t0 = Instant::now();
    let pt = doc.page_text(0).unwrap();
    assert!(
        t0.elapsed().as_secs_f32() < 3.0,
        "4000 ambiguous lines must finish quickly, took {:?}",
        t0.elapsed()
    );
    assert_eq!(pt.text.lines().count(), 4000);

    let fresh = Document::open(bytes, Limits::standalone()).unwrap();
    let cancel = AtomicBool::new(true);
    let t1 = Instant::now();
    let res = fresh.page_text_cancellable(0, &cancel);
    assert!(matches!(res, Err(wathaeq_core::Error::Cancelled)));
    assert!(
        t1.elapsed().as_secs_f32() < 0.25,
        "cancellation must return promptly, took {:?}",
        t1.elapsed()
    );
}

#[test]
fn search_treats_non_breaking_space_as_ordinary_space() {
    let h1 = "BILL\u{00A0}11 total";
    let m1 = find_matches(0, h1, "BILL 11");
    assert_eq!(m1.len(), 1);
    assert_eq!(&h1[m1[0].start..m1[0].end], "BILL\u{00A0}11");

    let h2 = "تقرير\u{00A0}2026\u{202F}المالي";
    let m2 = find_matches(0, h2, "تقرير 2026 المالي");
    assert_eq!(m2.len(), 1);
    assert_eq!(&h2[m2[0].start..m2[0].end], h2);
}

fn positioned_page(rows: &[(i32, i32, &str)], separate: bool) -> Document {
    let mut font = GlyphBuilder::new();
    let mut ops = String::from("BT /F1 12 Tf ");
    for &(x, y, visual) in rows {
        let mut codes = String::new();
        for (i, ch) in visual.chars().enumerate() {
            let code = font.code_for(&ch.to_string(), 500);
            if separate {
                let at = x + 6 * i as i32;
                ops.push_str(&format!("1 0 0 1 {at} {y} Tm <{code:02X}> Tj "));
            } else {
                codes.push_str(&format!("{code:02X}"));
            }
        }
        if !separate {
            ops.push_str(&format!("1 0 0 1 {x} {y} Tm <{codes}> Tj "));
        }
    }
    ops.push_str("ET");
    Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap()
}

fn check_copy_search(doc: &Document, expected: &str, query: &str, boxes: usize) {
    let page = doc.page_text(0).unwrap();
    assert_eq!(page.text, expected);
    let hits = doc.search(query);
    assert_eq!(hits.len(), 1, "{query}");
    let range = hits[0].start..hits[0].end;
    assert_eq!(page.slice(range.clone()), query);
    for glyph in page.glyphs.iter().filter(|g| range.contains(&g.byte_start)) {
        let r = glyph.rect;
        let caret = |fraction: f32| page.hit(r.x + fraction * r.w, r.y + 0.5 * r.h).unwrap().byte;
        let mut edges = [caret(0.25), caret(0.75)];
        edges.sort_unstable();
        assert_eq!(edges, [glyph.byte_start, glyph.byte_end], "{query}");
    }
    assert_eq!(page.selection_rects(range).len(), boxes, "{query}");
}

#[test]
fn latin_phrases_in_arabic_keep_inner_pairs_and_positioned_numbers() {
    for (visual, logical) in [
        ("ABC (12) DEF", "ABC (12) DEF"),
        ("B (A-2)", "B (A-2)"),
        ("Zip (64-bit)-7", "Zip (64-bit)-7"),
        ("ABC [12] DEF", "ABC [12] DEF"),
        ("ABC {12} DEF", "ABC {12} DEF"),
        ("ABC 12 DEF", "ABC 12 DEF"),
        ("[Item (2B)]", "[Item (2B)]"),
        ("{A [B (3D)]}", "{A [B (3D)]}"),
        ("(Unit [7-Zip])", "(Unit [7-Zip])"),
        ("Part 5)", "(Part 5"),
        ("Note (2B)]", "[Note (2B)"),
        ("[Note (2B)", "[Note (2B)"),
        ("7-Zip", "7-Zip"),
        ("12-AB-34", "12-AB-34"),
        ("Zip-7", "Zip-7"),
        ("AB-34-12", "AB-34-12"),
    ] {
        for separate in [false, true] {
            let line = format!("ديدج {visual} فلم");
            let doc = positioned_page(&[(40, 710, &line)], separate);
            check_copy_search(&doc, &format!("ملف {logical} جديد"), logical, 1);
        }
    }
}

#[test]
fn columns_table_and_latin_text_share_copy_and_search_ranges() {
    let arabic = positioned_page(&[(40, 710, "ديدج"), (220, 710, "فلم")], true);
    check_copy_search(&arabic, "ملف جديد", "ملف جديد", 2);
    let table = positioned_page(
        &[(40, 710, "Code"), (220, 710, "Qty"), (40, 680, "AX"), (220, 680, "93")],
        false,
    );
    check_copy_search(&table, "Code Qty\nAX 93", "AX 93", 2);
    let latin = positioned_page(&[(40, 710, "Annual Report (2026) ABC 12 DEF")], false);
    check_copy_search(&latin, "Annual Report (2026) ABC 12 DEF", "ABC 12 DEF", 1);
}

#[test]
fn positioned_digit_prefix_uses_logical_stream_evidence() {
    for (prefix, rest) in [("7", "Zip"), ("12", "AB-34")] {
        let dash = 70 + 6 * rest.len() as i32;
        let doc = positioned_page(
            &[
                (160, 710, "فلم"),
                (dash + 6, 710, prefix),
                (dash, 710, "-"),
                (70, 710, rest),
                (40, 710, "ديدج"),
            ],
            true,
        );
        let query = format!("{prefix}-{rest}");
        check_copy_search(&doc, &format!("ملف {query} جديد"), &query, 1);
    }
}

#[test]
fn latin_columns_preserve_main_row_order() {
    let doc = positioned_page(
        &[
            (40, 710, "North"),
            (40, 680, "South"),
            (360, 710, "East"),
            (360, 680, "West"),
        ],
        false,
    );
    check_copy_search(&doc, "North East\nSouth West", "South West", 2);
}

#[test]
fn logical_per_glyph_stream_keeps_latin_word_with_its_number() {
    // Positions increase inside the Latin phrase while the surrounding
    // Arabic letters are drawn from the right edge towards the left.
    let doc = positioned_page(
        &[
            (136, 710, "ك"), (130, 710, "ت"), (124, 710, "ا"), (118, 710, "ب"),
            (112, 710, " "), (64, 710, "Blue 123"), (58, 710, " "),
            (52, 710, "س"), (46, 710, "ل"), (40, 710, "ي"), (34, 710, "م"),
        ],
        true,
    );
    check_copy_search(&doc, "كتاب Blue 123 سليم", "Blue 123", 1);
}

#[test]
fn visual_marks_between_unmarked_word_edges_stay_on_their_base() {
    let logical = "كِتَاب سَلِيم";
    let mut font = GlyphBuilder::new();
    let codes: Vec<_> = logical.chars().rev().map(|c| {
        let width = if matches!(c, 'ِ' | 'َ') { 0 } else { 500 };
        font.code_for(&c.to_string(), width)
    }).collect();
    let mut stream = Content::new();
    stream.begin_text().set_font(Name(b"F1"), 12.).next_line(40., 710.)
        .show(Str(&codes)).end_text();
    let doc = Document::open(build_unicode_pdf(&font.table(), &stream.finish()), Limits::attachment()).unwrap();
    check_copy_search(&doc, logical, logical, 1);
}

#[test]
fn indentation_and_repeated_spaces_are_searchable() {
    for text in ["    first line", "end    ", "123   456   789", "Item   12   13   14"] {
        for separate in [false, true] {
            let doc = positioned_page(&[(40, 710, text)], separate);
            check_copy_search(&doc, text, text.trim(), 1);
            assert_eq!(doc.search(text).len(), 1);
        }
    }
}

#[test]
fn names_followed_by_numbers_keep_their_order_after_arabic() {
    for (phrase, units) in [
        ("Windows 11", "Windows 11"),
        ("ISO 9001", "ISO 9001"),
        ("USD 250", "USD 250"),
        ("LAB / 2026 - 084", "LAB / 2026 - 084"),
        ("kg 12", "12 kg"),
        ("GB 512", "512 GB"),
        ("Excel", "Excel"),
    ] {
        let doc = positioned_page(&[(40, 710, &format!("{phrase} ديدج باتك نم"))], false);
        check_copy_search(&doc, &format!("من كتاب جديد {units}"), units, 1);
    }
    // Separate strings drawn from left to right carry the same evidence.
    let doc = positioned_page(
        &[(40, 710, "Windows"), (88, 710, "11"), (106, 710, "ديدج"), (136, 710, "باتك")],
        false,
    );
    check_copy_search(&doc, "كتاب جديد Windows 11", "Windows 11", 1);
}

#[test]
fn separately_drawn_codes_dates_and_amounts_beside_arabic_stay_left_to_right() {
    for text in ["LAB / 2026 - 084", "18 / 11 / 2026", "12 kg", "+966 11 555 0123", "9:30 AM"] {
        for rows in [
            [(300, 710, "ديدج باتك"), (40, 710, text)],
            [(40, 710, text), (300, 710, "ديدج باتك")],
        ] {
            let doc = positioned_page(&rows, false);
            check_copy_search(&doc, &format!("كتاب جديد {text}"), text, 1);
        }
    }
}

/// One line of strings drawn from left to right as Chrome does: strings with
/// Arabic are marked with /ReversedChars and, like every other string, may
/// also be split for kerning, bold or colour.
fn chrome_line(strings: &[&str]) -> Document {
    let mut font = GlyphBuilder::new();
    let mut ops = String::from("BT /F1 12 Tf ");
    let mut x = 100;
    for text in strings {
        let codes: String = text
            .chars()
            .map(|c| format!("{:02X}", font.code_for(&c.to_string(), 500)))
            .collect();
        let show = format!("1 0 0 1 {x} 710 Tm <{codes}> Tj ");
        let arabic = text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c));
        ops += &if arabic { format!("/ReversedChars BMC {show}EMC ") } else { show };
        x += 6 * text.chars().count() as i32;
    }
    ops += "ET";
    Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap()
}

#[test]
fn split_strings_do_not_separate_a_name_from_its_number() {
    for (strings, phrase) in [
        (&["Windows 11"][..], "Windows 11"),
        (&["iOS", " 18"], "iOS 18"),
        (&["G", "T", "A 5"], "GTA 5"),
        (&["T", "V", " ", "55"], "TV 55"),
        (&["Airbus A", " 320"], "Airbus A 320"),
        (&["Physics ", "101"], "Physics 101"),
        (&["SA44 ", "2000 ", "0001 ", "2345 ", "6789"], "SA44 2000 0001 2345 6789"),
        (&["Wi-Fi 6"], "Wi-Fi 6"),
        (&["PDF ", "(2 ", "MB)"], "PDF (2 MB)"),
        (&["5 ", "GHz"], "5 GHz"),
        (&["mAh", " ", "5000"], "5000 mAh"),
        (&["km/h", " ", "120"], "120 km/h"),
        (&["PM", " ", "3:45"], "3:45 PM"),
        (&["P", "M", " ", "2", ".", "5"], "PM 2.5"),
        (&["A", " ", "4"], "A 4"),
        (&["S", "A", "R", " ", "2", "5", "0"], "SAR 250"),
    ] {
        let line: Vec<_> = ["ديدج "].iter().chain(strings).chain(&[" باتك"]).copied().collect();
        check_copy_search(&chrome_line(&line), &format!("كتاب {phrase} جديد"), phrase, 1);
    }
}

#[test]
fn a_number_drawn_apart_from_the_latin_text_on_its_left_is_read_first() {
    for (strings, logical) in [
        (&["ديدج ", "EUR", " ", "86", " باتك"][..], "كتاب 86 EUR جديد"),
        (&["ديدج ", "USD", " ", "2,450", " باتك"], "كتاب 2,450 USD جديد"),
        (&["ديدج ", "SAR", " ", "2029"], "2029 SAR جديد"),
        (&["ديدج ", "Wi-Fi", " ", "6", " باتك"], "كتاب 6 Wi-Fi جديد"),
        (&["ديدج ", "King St, London W1", " ", "12", " باتك"], "كتاب 12 King St, London W1 جديد"),
        (&["ديدج ", "Galaxy ", "S24", " ", "1,300/25", " باتك"], "كتاب 1,300/25 Galaxy S24 جديد"),
        (&["ديدج ", "C", "°", "21.5", " باتك"], "كتاب 21.5°C جديد"),
        (&["ديدج ", "lb", " ", "6", ".", "25", " باتك"], "كتاب 6.25 lb جديد"),
        (&["(", "mg", " ", "86", ") باتك"], "كتاب (86 mg)"),
        (&["ديدج ،", "VPN, 9", ".", "75", " ،باتك"], "كتاب، VPN, 9.75، جديد"),
        (&["\u{201c}", "kg", " ", "18", "\u{201d} باتك"], "كتاب \u{201d}18 kg\u{201c}"),
        // One string is read as it stands.
        (&["ديدج ", "SAR 2,340.50", " باتك"], "كتاب SAR 2,340.50 جديد"),
        // Every word is drawn apart, so the lone space proves nothing.
        (&["ديدج", " ", "SAR", " ", "2,340.50", " ", "باتك"], "كتاب SAR 2,340.50 جديد"),
    ] {
        assert_reads(&chrome_line(strings), logical);
    }
    // A currency in a colour of its own was split for the colour.
    let mut font = GlyphBuilder::new();
    let mut ops = String::from("BT /F1 12 Tf ");
    let mut x = 100;
    for (text, colour) in [("ديدج ", "0 g"), ("SAR", "1 0 0 rg"), (" ", "0 g"), ("250", "1 0 0 rg"), (" باتك", "0 g")] {
        let codes: String =
            text.chars().map(|c| format!("{:02X}", font.code_for(&c.to_string(), 500))).collect();
        let show = format!("{colour} 1 0 0 1 {x} 710 Tm <{codes}> Tj ");
        ops += &if colour == "0 g" && text != " " { format!("/ReversedChars BMC {show}EMC ") } else { show };
        x += 6 * text.chars().count() as i32;
    }
    ops += "ET";
    let doc =
        Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap();
    assert_reads(&doc, "كتاب SAR 250 جديد");
}

#[test]
fn a_quoted_quantity_keeps_its_unit_after_the_number() {
    for unit in ["ml", "km/h"] {
        let line = chrome_line(&["\"", unit, " ", "4", "\" باتك"]);
        assert_reads(&line, &format!("كتاب \"4 {unit}\""));
    }
}

#[test]
fn a_number_reads_after_the_arabic_name_or_before_the_list_item() {
    for (strings, logical) in [
        (&["Name: ", "25", " ,ملق"][..], "Name: قلم, 25"),
        (&["Hotel ", "5", " ,قدنف", " stars"], "Hotel فندق, 5 stars"),
        (&["From ", "باتك", " to ", "3", " ", ":ملق", " kg"], "From كتاب to قلم: 3 kg"),
        (&["خبطم ", "WhatsApp", " ", ".", "7"], "7. WhatsApp مطبخ"),
        (&["خبطم ", "WhatsApp", " ", ".", "2031"], "2031. WhatsApp مطبخ"),
    ] {
        assert_reads(&chrome_line(strings), logical);
    }
    // What is reversed, or drawn apart, between the strings shows that the line starts on the right.
    for (strings, logical) in [
        (&["Vue.js", " ", "3/4", " ملق"][..], "قلم 3/4 Vue.js"),
        (&["MHz (VPN)", " ", "2031", " :ملق"], "قلم: 2031 MHz (VPN)"),
        (&["PowerPoint = 86", " = ملق"], "قلم = PowerPoint = 86"),
        (&["Visa / 305", " / ملق"], "قلم / Visa / 305"),
        // Kerning moves the first letter of a word.
        (&["V", "ue.js", " ", "2031/2031", " ملق"], "قلم 2031/2031 Vue.js"),
        // "(410" is a quantity in brackets, not the list number "410)".
        (&["(", "mg", " ", "86", ") باتكو (", "mg", " ", "410", ") ملق"], "قلم (410 mg) وكتاب (86 mg)"),
    ] {
        assert_reads(&chrome_line(strings), logical);
    }
}

#[test]
fn symbols_beside_a_latin_word_stay_on_their_side() {
    // Drawn on the left of the word, where a right-to-left line shows them.
    for (visual, phrase) in [
        ("#C", "C#"), ("++C", "C++"), ("+A", "A+"), ("nakheel@", "@nakheel"), ("Riyadh#", "#Riyadh"),
    ] {
        let visual = format!("ديدج {visual} باتك");
        check_copy_search(&positioned_page(&[(100, 710, &visual)], false), &format!("كتاب {phrase} جديد"), phrase, 1);
    }
    // Drawn in reading order, each symbol after the word it follows.
    let doc = positioned_page(&[(136, 710, "باتك"), (118, 710, "C#"), (88, 710, "ديدج")], false);
    check_copy_search(&doc, "كتاب C# جديد", "C#", 1);
    // An address keeps its sign inside.
    let doc = positioned_page(&[(100, 710, "ديدج info@madar.example باتك")], false);
    check_copy_search(&doc, "كتاب info@madar.example جديد", "info@madar.example", 1);
    let doc = positioned_page(&[(100, 710, "ديدج (https://madar.example/a_b) باتك")], false);
    check_copy_search(&doc, "كتاب (https://madar.example/a_b) جديد", "https://madar.example/a_b", 1);
}

#[test]
fn a_bracket_after_a_latin_word_stays_after_it() {
    for phrase in [
        "Python (3rd edition)", "Sony (PS5)", "PDF (2 MB)", "Excel (2019)", "iPhone (128 GB)",
        "FIFA [2025]", "Nokia 3310 (2017)",
    ] {
        let visual = format!("ديدج {phrase} باتك");
        check_copy_search(&positioned_page(&[(100, 710, &visual)], false), &format!("كتاب {phrase} جديد"), phrase, 1);
        check_copy_search(&chrome_line(&["ديدج ", phrase, " باتك"]), &format!("كتاب {phrase} جديد"), phrase, 1);
    }
    // Only the drawing order proves that the bracket is read first.
    let doc = positioned_page(
        &[(160, 710, "باتك"), (124, 710, "(A-2)"), (112, 710, "B"), (82, 710, "ديدج")],
        false,
    );
    check_copy_search(&doc, "كتاب (A-2) B جديد", "(A-2) B", 1);
}

#[test]
fn separately_drawn_latin_accents_stay_on_their_letter() {
    for text in ["cafe\u{0301} au lait", "Tie\u{0302}\u{0301}ng Vie\u{0323}\u{0302}t", "Zu\u{0308}rich"] {
        let mut font = GlyphBuilder::new();
        let mut ops = String::from("BT /F1 12 Tf ");
        let mut x = 100;
        for ch in text.chars() {
            let width = if ('\u{0300}'..='\u{036F}').contains(&ch) { 0 } else { 500 };
            let code = font.code_for(&ch.to_string(), width);
            ops += &format!("1 0 0 1 {x} 710 Tm <{code:02X}> Tj ");
            x += 6 * (width / 500);
        }
        ops += "ET";
        let doc = Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap();
        assert_eq!(doc.page_text(0).unwrap().text, text);
        assert_eq!(doc.search(text).len(), 1);
    }
}

#[test]
fn actual_text_words_keep_the_spaces_between_them() {
    let mut font = GlyphBuilder::new();
    let mut ops = String::from("BT /F1 12 Tf ");
    let code = font.code_for("x", 500);
    let mut x = 60;
    for word in ["Order", "a", "new", "box", "A", "B", "C", "D", "E", "F"] {
        let hex: String = word.encode_utf16().map(|u| format!("{u:04X}")).collect();
        let shown = format!("{code:02X}").repeat(word.len());
        ops += &format!("/Span <</ActualText <FEFF{hex}>>> BDC 1 0 0 1 {x} 710 Tm <{shown}> Tj EMC ");
        x += 6 * word.len() as i32 + 4;
    }
    ops += "ET";
    let doc = Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap();
    assert_eq!(doc.page_text(0).unwrap().text, "Order a new box A B C D E F");
}

#[test]
fn a_letter_with_its_vowel_mark_drawn_first_stays_on_its_line() {
    // Chrome draws the raised mark, moves down again and draws the letter.
    let mut font = GlyphBuilder::new();
    let mut ops = String::from("BT /F1 12 Tf ");
    let mut x = 100;
    for (letter, mark) in [("د", "\u{064f}"), ("ل", ""), ("و", "\u{064e}"), ("ل", ""), ("ا", "")] {
        let hex: String = format!("{letter}{mark}").encode_utf16().map(|u| format!("{u:04X}")).collect();
        ops += &format!("/Span <</ActualText <FEFF{hex}>>> BDC ");
        if !mark.is_empty() {
            let code = font.code_for(mark, 0);
            ops += &format!("1 0 0 1 {} 719 Tm <{code:02X}> Tj ", x + 3);
        }
        let code = font.code_for(letter, 500);
        ops += &format!("1 0 0 1 {x} 710 Tm <{code:02X}> Tj EMC ");
        x += 6;
    }
    ops += "ET";
    let doc = Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap();
    assert_eq!(doc.page_text(0).unwrap().text, "الوَلدُ");
}

#[test]
fn outlined_arabic_text_is_read_once() {
    // Chrome fills a whole line first and strokes it afterwards.
    let row = (100, 710, "ديدج 15/03/2027 باتك");
    check_copy_search(&positioned_page(&[row, row], false), "كتاب 15/03/2027 جديد", "15/03/2027", 1);
}

fn assert_reads(doc: &Document, expected: &str) {
    assert_eq!(doc.page_text(0).unwrap().text, expected);
    assert_eq!(doc.search(expected).len(), 1, "{expected}");
}

#[test]
fn brackets_and_labels_of_right_to_left_lines_stay_in_place() {
    // Some producers store "(" for the bracket that opens Arabic text, others
    // the shape that is drawn. Each line is one string, drawn left to right.
    for (visual, logical) in [
        ("ماظنلا نم )14( ةداملا نم )3( ةرقفلا", "الفقرة (3) من المادة (14) من النظام"),
        ("مث »فلم« مث »ضرع« حتفا", "افتح «عرض» ثم «ملف» ثم"),
        ("طورشلا )أ", "أ) الشروط"),
        ("حتفا )1", "1) افتح"),
        ("): مكل اركش", "شكرا لكم :)"),
        ("SAR 1,948.00 يلامجإلا", "الإجمالي SAR 1,948.00"),
        ("Ahmad Zaki :تاعيبملا ريدم", "مدير المبيعات: Ahmad Zaki"),
        // Word stores "(" as written and "[" as drawn, even in one line.
        ("مئاق )2( لودجلاو [3] ةرقفلا", "الفقرة [3] والجدول (2) قائم"),
        ("باتك (: ريرقت", "تقرير :( كتاب"),
    ] {
        assert_reads(&positioned_page(&[(60, 710, visual)], false), logical);
    }
}

#[test]
fn text_drawn_in_reading_order_keeps_its_spaces_signs_and_lists() {
    for (rows, logical) in [
        (&[(300, 710, "ةفاضتسا"), (200, 710, "2"), (100, 710, "$199")][..], "استضافة 2 $199"),
        (&[(300, 710, "نحاش"), (200, 710, "1"), (100, 710, "€85.00")][..], "شاحن 1 €85.00"),
        (&[(300, 710, "باتك"), (200, 710, "3"), (100, 710, "£9.99")][..], "كتاب 3 £9.99"),
        (&[(172, 710, "لوطلا"), (166, 710, " "), (154, 710, "35"), (136, 710, " "), (142, 710, "cm")][..], "الطول 35 cm"),
        (&[(160, 710, "رز"), (118, 710, " "), (124, 710, "\"Save\"")][..], "زر \"Save\""),
        (&[(178, 710, "ةرارح"), (172, 710, " "), (148, 710, "21.5"), (130, 710, "°C "), (118, 710, "يف")][..], "حرارة 21.5°C في"),
        (&[(166, 710, "عبات"), (160, 710, " "), (124, 710, "@madar"), (118, 710, " "), (100, 710, "آلا")][..], "تابع @madar الآ"),
        (&[(166, 710, "راعسأ"), (160, 710, " "), (118, 710, "Netflix"), (112, 710, "،"), (106, 710, " "), (64, 710, "Disney+")][..], "أسعار Netflix، Disney+"),
        (&[(136, 710, "ةكرش"), (130, 710, " "), (100, 710, "(18%)")][..], "شركة (18%)"),
        (&[(166, 710, "راعسأ"), (118, 710, " "), (124, 710, "Netflix"), (112, 710, "،")][..], "أسعار Netflix،"),
        (&[(132, 710, "بتكم"), (126, 710, " "), (60, 710, "-"), (66, 710, " "), (72, 710, "iPhone 15")][..], "مكتب - iPhone 15"),
        (&[(136, 710, "2,450) "), (118, 710, "بلط"), (112, 710, " "), (76, 710, "Google")][..], "2,450) طلب Google"),
    ] {
        assert_reads(&positioned_page(rows, false), logical);
    }
}

#[test]
fn a_space_drawn_last_on_the_right_ends_a_left_to_right_line() {
    for (rows, logical) in [
        (&[(400, 710, "Google ("), (448, 710, "بلط"), (466, 710, ")"), (472, 710, " ")][..], "Google (طلب)"),
        (&[(400, 710, "Open "), (430, 710, "ةرايس"), (460, 710, " "), (466, 710, "now"), (484, 710, " "), (490, 710, "فلم"), (508, 710, " ")][..], "Open سيارة now ملف"),
        (&[(400, 710, "Contact: ملاس ىده")][..], "Contact: هدى سالم"),
    ] {
        let doc = positioned_page(rows, false);
        assert_eq!(doc.page_text(0).unwrap().text.trim_end(), logical);
        assert_eq!(doc.search(logical).len(), 1, "{logical}");
    }
}

#[test]
fn lam_and_alef_drawn_in_one_place_read_in_order() {
    // Word draws the alef first, then moves back and draws the lam over it.
    let mut font = GlyphBuilder::new();
    let mut code = |ch: &str| font.code_for(ch, 500);
    let (meem, alef, lam, seen) = (code("م"), code("ا"), code("ل"), code("س"));
    let ops = format!(
        "BT /F1 12 Tf 100 710 Td [<{meem:02X}{alef:02X}> 500 <{lam:02X}{seen:02X}>] TJ ET"
    );
    let doc =
        Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap();
    assert_reads(&doc, "سلام");
    // It also puts a space on the last letter of a word. The real one is apart.
    let mut font = GlyphBuilder::new();
    let mut code = |ch: &str| font.code_for(ch, 500);
    let (space, feh, lam, meem, beh) = (code(" "), code("ف"), code("ل"), code("م"), code("ب"));
    let ops = format!(
        "BT /F1 12 Tf 1 0 0 1 118 710 Tm [<{space:02X}> 500 <{feh:02X}{lam:02X}{meem:02X}>] TJ \
         1 0 0 1 112 710 Tm <{space:02X}> Tj 1 0 0 1 100 710 Tm <{beh:02X}{lam:02X}> Tj ET"
    );
    let doc =
        Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap();
    assert_reads(&doc, "ملف لب");
    // Or it draws the space beside a dash twice.
    let mut font = GlyphBuilder::new();
    let mut code = |ch: &str| font.code_for(ch, 500);
    let (space, dash, two, six, lam, beh) =
        (code(" "), code("-"), code("2"), code("6"), code("ل"), code("ب"));
    let ops = format!(
        "BT /F1 12 Tf 1 0 0 1 136 710 Tm <{beh:02X}{lam:02X}> Tj 1 0 0 1 130 710 Tm <{space:02X}> Tj \
         1 0 0 1 124 710 Tm <{six:02X}> Tj 1 0 0 1 118 710 Tm <{space:02X}> Tj \
         1 0 0 1 106 710 Tm [<{space:02X}> 500 <{space:02X}{dash:02X}>] TJ \
         1 0 0 1 100 710 Tm <{two:02X}> Tj ET"
    );
    let doc =
        Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap();
    assert_reads(&doc, "لب 6 - 2");
    // Rounding may put the second part of one shape a hair to the left of the first.
    let mut font = GlyphBuilder::new();
    let (yeh, noon, beh) = (font.code_for("ى", 200), font.code_for("ن", 750), font.code_for("ب", 300));
    let ops = format!(
        "BT /F1 12 Tf 1 0 0 1 100 710 Tm <{yeh:02X}> Tj -0.0001 0 Td <{noon:02X}> Tj \
         9.0001 0 Td <{beh:02X}> Tj ET"
    );
    let doc =
        Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap();
    assert_reads(&doc, "بنى");

    // The space on the last star of "* لب *" is the only one there.
    let mut font = GlyphBuilder::new();
    let mut code = |ch: &str| font.code_for(ch, 500);
    let (space, star, lam, beh) = (code(" "), code("*"), code("ل"), code("ب"));
    let ops = format!(
        "BT /F1 12 Tf 1 0 0 1 130 710 Tm <{star:02X}> Tj 1 0 0 1 124 710 Tm <{space:02X}> Tj \
         1 0 0 1 112 710 Tm <{beh:02X}{lam:02X}> Tj \
         1 0 0 1 100 710 Tm [<{space:02X}> 500 <{star:02X}>] TJ ET"
    );
    let doc =
        Document::open(build_unicode_pdf(&font.table(), ops.as_bytes()), Limits::attachment()).unwrap();
    assert_reads(&doc, "* لب *");
}

#[test]
fn dots_drawn_apart_from_their_letter_are_not_spaces() {
    let rows = [(118, 710, "رس"), (112, 710, "ي"), (113, 706, " "), (106, 710, "ع"), (70, 710, "Wi-Fi")];
    let doc = positioned_page(&rows, false);
    assert_reads(&doc, "سريع Wi-Fi");
    // A space between two raised vowel marks stays.
    let rows = [(124, 710, "ب"), (124, 713, "\u{64E}"), (118, 710, " "), (112, 713, "\u{650}"), (112, 710, "ف"), (70, 710, "Wi-Fi")];
    assert!(positioned_page(&rows, false).page_text(0).unwrap().text.contains(' '));
}

#[test]
fn many_numbers_drawn_apart_are_read_promptly() {
    use std::time::Instant;
    for first in ["Codes", "Codes هدى"] {
        let mut rows = vec![(20, 710, first)];
        for i in 0..30_000 {
            rows.push((100 + i * 12, 710, "7"));
            rows.push((106 + i * 12, 710, " "));
        }
        let doc = positioned_page(&rows, true);
        let start = Instant::now();
        let text = &doc.page_text(0).unwrap().text;
        assert!(start.elapsed().as_secs() < 5, "{first}: {:?}", start.elapsed());
        assert!(text.contains("7 7 7"));
    }
}

#[test]
fn a_long_gap_after_am_is_read_promptly() {
    use std::time::Instant;
    let line = format!("ديدج AM{}9:30 باتك", " ".repeat(60_000));
    let doc = positioned_page(&[(20, 710, &line)], false);
    let start = Instant::now();
    let text = &doc.page_text(0).unwrap().text;
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    assert!(text.contains("AM") && text.contains("9:30"));
}
