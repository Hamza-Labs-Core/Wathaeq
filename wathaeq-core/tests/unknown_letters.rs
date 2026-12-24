// SPDX-License-Identifier: MPL-2.0
//! Letters a file draws without saying which ones they are.
use pdf_writer::{
    types::{CidFontType, SystemInfo},
    Content, Finish, Name, Pdf, Rect, Ref, Str,
};
use wathaeq_core::{Document, Limits, PageText};

/// "Known" in Helvetica, and `codes` in a font with two bytes for each letter and no `/ToUnicode`.
fn page(codes: &[u8], embedded: bool) -> PageText {
    page_of(b"Known", codes, embedded)
}

/// The same with other text in Helvetica, whose letter Z is one that nobody knows.
fn page_of(latin_text: &[u8], codes: &[u8], embedded: bool) -> PageText {
    let [catalog, tree, page, content, latin, two, cid, about, file] =
        [1, 2, 3, 4, 5, 6, 7, 8, 9].map(Ref::new);
    let mut pdf = Pdf::new();
    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree).kids([page]).count(1);
    let mut p = pdf.page(page);
    p.media_box(Rect::new(0.0, 0.0, 400.0, 400.0));
    p.parent(tree).contents(content);
    let mut resources = p.resources();
    resources.fonts().pair(Name(b"L"), latin).pair(Name(b"T"), two);
    resources.finish();
    p.finish();
    let mut helvetica = pdf.type1_font(latin);
    helvetica.base_font(Name(b"Helvetica"));
    let mut encoding = helvetica.encoding_custom();
    encoding.base_encoding(Name(b"WinAnsiEncoding"));
    encoding
        .differences()
        .consecutive(b'Z', [Name(b"nobodyknows")]);
    encoding.finish();
    helvetica.finish();
    pdf.type0_font(two)
        .base_font(Name(b"Some"))
        .encoding_predefined(Name(b"Identity-H"))
        .descendant_font(cid);
    let mut font = pdf.cid_font(cid);
    font.subtype(CidFontType::Type2)
        .base_font(Name(b"Some"))
        .system_info(SystemInfo {
            registry: Str(b"Adobe"),
            ordering: Str(b"Identity"),
            supplement: 0,
        })
        .cid_to_gid_map_predefined(Name(b"Identity"));
    if embedded {
        font.font_descriptor(about);
        font.finish();
        let mut descriptor = pdf.font_descriptor(about);
        descriptor.name(Name(b"Some")).font_file2(file);
        descriptor.finish();
        let bytes = include_bytes!("../../wathaeq-slint/tests/NotoNaskhArabic.ttf");
        pdf.stream(file, bytes);
    } else {
        font.finish();
    }
    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"L"), 14.0);
    c.next_line(30.0, 300.0);
    c.show(Str(latin_text));
    c.set_font(Name(b"T"), 14.0);
    c.next_line(0.0, -40.0);
    c.show(Str(codes));
    c.end_text();
    pdf.stream(content, &c.finish());
    let doc = Document::open(pdf.finish(), Limits::attachment()).unwrap();
    doc.page_text(0).unwrap().clone()
}

#[test]
fn a_font_with_two_bytes_for_each_letter_is_never_guessed() {
    for embedded in [false, true] {
        // Places in the font, which would be "$%&" in ASCII.
        let text = page(&[0, 0x24, 0, 0x25, 0, 0x26], embedded);
        assert_eq!(text.text.trim(), "Known");
        assert!(text.unknown_letters && !text.truncated);
        // Beyond ASCII they were always left out.
        assert!(page(&[1, 0x24, 2, 0x25], embedded).unknown_letters);
        assert!(!page(&[], embedded).unknown_letters);
    }
}

#[test]
fn a_word_that_nobody_can_read_is_known() {
    assert!(page(&[0, 0x24, 0, 0x25], false).unread);
    assert!(page_of(b"LeZt", &[], false).unread, "inside a word");
    assert!(page_of(b"20Z6", &[], false).unread, "inside a number");
    // A bullet, on its own line or before a word.
    assert!(!page(&[0, 0x24], false).unread);
    assert!(!page_of(b"Z Known", &[], false).unread);
    assert!(!page(&[], false).unread);
}

#[test]
fn a_guess_says_that_it_is_one() {
    let known = page(&[], false);
    assert!(!known.guessed_letters && !known.unknown_letters);
    let guessed = page_of(b"LeZt", &[], false);
    assert_eq!(guessed.text.trim(), "LeZt");
    assert!(guessed.guessed_letters && guessed.unknown_letters);
    // Left out, not guessed.
    assert!(!page(&[0, 0x24], false).guessed_letters);
}
