// SPDX-License-Identifier: MPL-2.0
//! Which way the pages of a document turn, and whether the first stands alone.
use wathaeq_core::{Document, Limits};

fn sample(lang: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/../docs/samples/agreement-{lang}.pdf",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn open(bytes: Vec<u8>) -> Document {
    Document::open(bytes, Limits::standalone()).unwrap()
}

fn asking(asks: &str) -> Document {
    let mut out = b"%PDF-1.7\n".to_vec();
    let bodies = [
        format!("<< /Type /Catalog /Pages 2 0 R {asks} >>"),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".to_string(),
    ];
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in bodies.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let start = out.len();
    out.extend_from_slice(
        format!(
            "xref\n0 4\n{table}trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
        )
        .as_bytes(),
    );
    open(out)
}

#[test]
fn the_words_tell_the_direction_when_the_file_does_not() {
    assert!(open(sample("ar")).reads_from_right());
    assert!(!open(sample("en")).reads_from_right());
    assert!(!asking("").reads_from_right());
}

#[test]
fn the_file_says_how_it_wants_to_be_read() {
    assert!(asking("/ViewerPreferences << /Direction /R2L >>").reads_from_right());
    assert!(!asking("/ViewerPreferences << /Direction /L2R >>").reads_from_right());
    for (layout, alone) in [
        ("/TwoPageRight", true),
        ("/TwoColumnRight", true),
        ("/TwoPageLeft", false),
        ("/OneColumn", false),
    ] {
        assert_eq!(
            asking(&format!("/PageLayout {layout}")).first_page_alone(),
            alone
        );
    }
}
