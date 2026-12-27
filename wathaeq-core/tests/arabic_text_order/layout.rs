// SPDX-License-Identifier: MPL-2.0
//! Reading order must agree with selections, search offsets and plain text export.

use super::*;

fn layout(rows: &[(i32, i32, &str)], expected: &str, selection: &str, absent: &str) {
    for separate in [false, true] {
        let doc = positioned_page(rows, separate);
        check_copy_search(&doc, expected, selection, 2);
        assert!(doc.search(absent).is_empty(), "{absent}");
        assert_eq!(
            export_text(&doc, None, TextExportFormat::PlainText).unwrap(),
            expected
        );
        let text = doc.page_text(0).unwrap();
        // Independent lines and table cells can share a physical baseline.
        assert!(!text.over && text.apart.is_none(), "{expected}");
        let range = doc.search(&selection.replace('\n', " "))[0];
        assert_eq!(text.slice(range.start..range.end), selection);
        let boxes = text.selection_rects(range.start..range.end);
        if selection.contains('\n') {
            assert!(boxes[0].y < boxes[1].y);
            assert!((boxes[0].x - boxes[1].x).abs() < 20.);
        } else {
            assert_eq!(boxes[0].y, boxes[1].y);
            assert!(boxes[0].x < boxes[1].x);
        }
    }
}

#[test]
fn read_down_columns_even_when_drawn_by_row() {
    layout(
        &[
            (40, 710, "Left one"),
            (330, 710, "Right one"),
            (40, 690, "Left two"),
            (330, 690, "Right two"),
        ],
        "Left one\nLeft two\nRight one\nRight two",
        "Left one\nLeft two",
        "one Right one",
    );
    layout(
        &[
            (40, 710, "لوأ راسي"),
            (40, 690, "يناث راسي"),
            (330, 710, "لوأ نيمي"),
            (330, 690, "يناث نيمي"),
        ],
        "يمين أول\nيمين ثاني\nيسار أول\nيسار ثاني",
        "يمين أول\nيمين ثاني",
        "أول يسار أول",
    );
}

#[test]
fn spanning_lines_bound_the_columns_and_each_column_can_end_early() {
    layout(
        &[(30,750,"Heading"),(40,710,"Left one"),(330,710,"Right one"),
          (40,690,"Left two"),(330,690,"Right two"),(40,670,"Left three"),
          (170,640,"A footer across both sides of the page")],
        "Heading\nLeft one\nLeft two\nLeft three\nRight one\nRight two\nA footer across both sides of the page",
        "Right one\nRight two","one Right one"
    );
}

#[test]
fn aligned_tables_invoices_and_contents_keep_their_rows() {
    layout(
        &[
            (40, 710, "Part number"),
            (330, 710, "Unit price"),
            (40, 690, "Blue cable"),
            (330, 690, "25 USD"),
        ],
        "Part number Unit price\nBlue cable 25 USD",
        "Blue cable 25 USD",
        "number Blue",
    );
    layout(
        &[
            (40, 710, "First section ..."),
            (330, 710, "Page one"),
            (40, 690, "Next section ..."),
            (330, 690, "Page two"),
        ],
        "First section ... Page one\nNext section ... Page two",
        "Next section ... Page two",
        "Page one Page two",
    );
    layout(
        &[
            (330, 710, "مسالا"),
            (40, 710, "ددعلا"),
            (330, 690, "باتك"),
            (40, 690, "25"),
        ],
        "الاسم العدد\nكتاب 25",
        "كتاب 25",
        "الاسم كتاب",
    );
}

#[test]
fn table_direction_is_independent_of_the_scripts_of_the_values() {
    let doc = positioned_page(
        &[
            (400, 730, "ةمدخلا"),
            (230, 730, "ةدملا"),
            (40, 730, "غلبملا"),
            (400, 710, "VPN"),
            (230, 710, "86"),
            (40, 710, "3 SAR"),
            (460, 690, "ىفشتسم"),
            (400, 690, "[Outlook] "),
            (230, 690, "-9.75"),
            (40, 690, "86 USD"),
        ],
        false,
    );
    let expected = "الخدمة المدة المبلغ\nVPN 86 3 SAR\nمستشفى [Outlook] -9.75 86 USD";
    check_copy_search(&doc, expected, "VPN 86 3 SAR", 3);
    let text = doc.page_text(0).unwrap();
    assert!(!text.over && text.apart.is_none(), "{expected}");
    assert_eq!(
        export_text(&doc, None, TextExportFormat::PlainText).unwrap(),
        expected
    );
    assert_eq!(doc.search("مستشفى [Outlook] -9.75 86 USD").len(), 1);
}

#[test]
fn visual_dates_lists_and_isolated_phrases() {
    for (visual, logical) in [
        ("Teams / 4 / ىنبم", "مبنى / Teams / 4"),
        ("2026-12-22 خيراتلا", "التاريخ 2026-12-22"),
        ("ةرادإلا info@18.example قوس", "سوق info@18.example الإدارة"),
    ] {
        for separate in [false, true] {
            let doc = positioned_page(&[(40, 710, visual)], separate);
            check_copy_search(&doc, logical, logical, 1);
        }
    }
    // A day-first date drawn in one string is already in order.
    assert_reads(
        &positioned_page(&[(40, 710, "22-12-2026 خيراتلا")], false),
        "التاريخ 22-12-2026",
    );
    assert_reads(
        &positioned_page(&[(40, 710, "22-12-2026 خيراتلا")], true),
        "التاريخ 2026-12-22",
    );
    for (pieces, logical, phrase) in [
        (
            &["\"Reload Window\" ", "حتفا"][..],
            "افتح \"Reload Window\"",
            "\"Reload Window\"",
        ),
        (
            &[
                "Contact: ",
                "0192",
                " ",
                "555",
                " ",
                "4",
                " ",
                "971",
                "+",
                " ,ملاس",
                " ",
                "ىده",
            ],
            "Contact: هدى سالم, +971 4 555 0192",
            "هدى سالم",
        ),
        (
            &["ةغل ", "F", "#", " و ", "C", "#", " ملعت"][..],
            "تعلم C# و F# لغة",
            "C# و F#",
        ),
        (
            &["ديدج ", "Riyadh", "#", " باتك"],
            "كتاب #Riyadh جديد",
            "#Riyadh",
        ),
        (&["IELTS", " ", "رابتخا"], "اختبار IELTS", "اختبار IELTS"),
        (
            &["\"", "Reload", " ", "Window", "\"", " حتفا"],
            "افتح \"Reload Window\"",
            "\"Reload Window\"",
        ),
        (
            &["ديدج ", "Wi-Fi", " ", "6", " باتك"],
            "كتاب Wi-Fi 6 جديد",
            "Wi-Fi 6",
        ),
        (&["USD", " ", "250", " رعسلا"], "السعر 250 USD", "250 USD"),
        (
            &["lb", " ", "6", ".", "25", " :\"ةذفان\" ةبيقح"],
            "حقيبة \"نافذة\": 6.25 lb",
            "6.25 lb",
        ),
    ] {
        check_copy_search(&chrome_line(pieces), logical, phrase, 1);
    }
}

#[test]
fn an_arabic_name_after_an_english_label_ends_before_the_phone_number() {
    // Word drew the given name first. The surname and phone follow in a
    // separate RTL span, with the last group of digits on its left.
    let doc = positioned_page(
        &[
            (40, 710, "Contact: "),
            (94, 710, "ىده"),
            (112, 710, " "),
            (220, 710, "ملاس"),
            (202, 710, "+ ,"),
            (184, 710, "971"),
            (178, 710, " "),
            (172, 710, "4"),
            (166, 710, " "),
            (148, 710, "555"),
            (142, 710, " "),
            (118, 710, "0192"),
            (244, 710, " "),
        ],
        false,
    );
    check_copy_search(
        &doc,
        "Contact: هدى سالم, +971 4 555 0192 ",
        "Contact: هدى",
        1,
    );
    assert_eq!(doc.search("+971 4 555 0192").len(), 1);
}

#[test]
fn punctuation_split_by_a_style_change_stays_with_the_arabic_word() {
    for sign in ["+", "-"] {
        let doc = chrome_line(&["From ", "قيرفلا", " to ", "3", " ", sign, "ةقيدح", " ", "kg"]);
        assert_reads(&doc, &format!("From الفريق to 3 {sign}حديقة kg"));
    }
    for (visual, word, number, unit) in [
        ("ةقيدح", "حديقة", "3", "kg"),
        ("ةعماج", "جامعة", "2031", "KB"),
    ] {
        let doc = chrome_line(&[
            "From ",
            "قيرفلا",
            " to ",
            number,
            " ",
            ":",
            visual,
            " ",
            unit,
        ]);
        let logical = format!("From الفريق to {word}: {number} {unit}");
        check_copy_search(&doc, &logical, &format!("{word}:"), 1);
    }
}

#[test]
fn word_can_draw_the_only_space_on_the_last_star() {
    for (first, second) in [
        ("سيارة", "مبنى"),
        ("راتب", "ميزانية"),
        ("لوحة", "سيارة"),
        ("ميزانية", "لوحة"),
    ] {
        let mut font = GlyphBuilder::new();
        let mut encode = |s: &str| {
            s.chars()
                .map(|c| format!("{:02X}", font.code_for(&c.to_string(), 500)))
                .collect::<String>()
        };
        let visual = format!(
            "{} * {}",
            second.chars().rev().collect::<String>(),
            first.chars().rev().collect::<String>()
        );
        let (space, star, rest) = (encode(" "), encode("*"), encode(&visual));
        for following in ["", &space] {
            let ops = format!(
                "BT /F1 12 Tf 40 710 Td [<{space}> 500 <{star}{following}>] TJ <{rest}> Tj ET"
            );
            let doc = Document::open(
                build_unicode_pdf(&font.table(), ops.as_bytes()),
                Limits::attachment(),
            )
            .unwrap();
            let expected = format!("{first} * {second} *");
            assert_reads(&doc, &expected);
            for phrase in [
                format!("* {second} *"),
                format!("{second} *"),
                format!("{first} *"),
            ] {
                assert_eq!(doc.search(&phrase).len(), 1, "{phrase}");
            }
        }
    }
}

fn drawn_rows(rows: &[(i32, i32, &str)], rule: bool) -> Document {
    let mut font = GlyphBuilder::new();
    let mut ops = String::from(if rule { "30 720 m 570 720 l S " } else { "" });
    ops.push_str("BT /F1 12 Tf ");
    for &(x, y, text) in rows {
        let codes: String = text
            .chars()
            .map(|c| format!("{:02X}", font.code_for(&c.to_string(), 500)))
            .collect();
        let show = format!("1 0 0 1 {x} {y} Tm <{codes}> Tj ");
        if text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)) {
            ops.push_str(&format!("/ReversedChars BMC {show}EMC "));
        } else {
            ops.push_str(&show);
        }
    }
    ops.push_str("ET");
    Document::open(
        build_unicode_pdf(&font.table(), ops.as_bytes()),
        Limits::attachment(),
    )
    .unwrap()
}

#[test]
fn a_rule_across_the_gutter_keeps_multiword_table_cells_in_rows() {
    let doc = drawn_rows(
        &[
            (40, 730, "First name"),
            (330, 730, "Last name"),
            (40, 710, "Mary Ann"),
            (330, 710, "Van Dyke"),
        ],
        true,
    );
    let expected = "First name Last name\nMary Ann Van Dyke";
    check_copy_search(&doc, expected, "Mary Ann Van Dyke", 2);
    assert_eq!(
        export_text(&doc, None, TextExportFormat::PlainText).unwrap(),
        expected
    );
}

#[test]
fn discount_and_total_are_separate_signed_amounts_in_an_arabic_table() {
    let doc = drawn_rows(
        &[
            (400, 730, "دنبلا"),
            (230, 730, "رعسلا"),
            (40, 730, "يلامجإلا"),
            (400, 710, "%"),
            (406, 710, "5"),
            (412, 710, " مصخ"),
            (230, 710, "SAR"),
            (248, 710, " "),
            (254, 710, "33.95"),
            (284, 710, "-"),
            (40, 710, "SAR"),
            (58, 710, " "),
            (64, 710, "645.05"),
            (400, 690, "VPN"),
            (230, 690, "lb"),
            (242, 690, " "),
            (248, 690, "6.25"),
            (40, 690, "USD"),
            (58, 690, " "),
            (64, 690, "250"),
        ],
        false,
    );
    let expected = "البند السعر الإجمالي\nخصم 5% -33.95 SAR 645.05 SAR\nVPN 6.25 lb 250 USD";
    check_copy_search(&doc, expected, "-33.95 SAR 645.05 SAR", 2);
    assert_eq!(doc.search("SAR 645.05").len(), 1);
    assert_eq!(doc.search("6.25 lb 250 USD").len(), 1);
    assert_eq!(
        export_text(&doc, None, TextExportFormat::PlainText).unwrap(),
        expected
    );
}

#[test]
fn a_space_on_the_decimal_point_does_not_split_a_quantity() {
    let mut font = GlyphBuilder::new();
    let mut code = |c: &str| font.code_for(c, 500);
    let (six, dot, space, two, five, l, b) = (
        code("6"),
        code("."),
        code(" "),
        code("2"),
        code("5"),
        code("l"),
        code("b"),
    );
    let ops=format!("BT /F1 12 Tf 40 710 Td [<{six:02X}{dot:02X}> 500 <{space:02X}{two:02X}{five:02X}{space:02X}{l:02X}{b:02X}>] TJ ET");
    let doc = Document::open(
        build_unicode_pdf(&font.table(), ops.as_bytes()),
        Limits::attachment(),
    )
    .unwrap();
    check_copy_search(&doc, "6.25 lb", "6.25 lb", 1);
}
