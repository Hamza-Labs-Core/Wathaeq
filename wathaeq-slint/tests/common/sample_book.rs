// SPDX-License-Identifier: MPL-2.0
//! A short book about calligraphy in either language, to turn the pages of.
use super::sample_form::{Page, FONT};
use std::fmt::Write;

const COVER: (&str, &str) = ("فن الخط العربي", "The Art of Calligraphy");
const CHAPTERS: [(&str, &str); 5] = [
    ("القلم والحبر", "Pen and ink"),
    ("ميزان الحروف", "The measure of letters"),
    ("خط النسخ", "The Naskh hand"),
    ("خط الثلث", "The Thuluth hand"),
    ("تركيب السطر", "Composing a line"),
];
const LINES: [(&str, &str); 4] = [
    (
        "يبدأ الخطاط بقلم مشذّب وحبر أسود",
        "The calligrapher begins with a cut reed",
    ),
    (
        "ويقيس كل حرف بنقطة القلم نفسه",
        "and measures each letter by its dots,",
    ),
    (
        "ثم يعيد السطر مرة بعد مرة",
        "then writes the line again and again",
    ),
    (
        "حتى تستقيم المسافات بين الكلمات",
        "until the space between words is even.",
    ),
];

/// `pages` pages, with `asks` in the catalog, such as the reading direction.
pub fn bytes(rtl: bool, pages: usize, asks: &str) -> Vec<u8> {
    let pick = |t: (&'static str, &'static str)| if rtl { t.0 } else { t.1 };
    let stream = |dict: &str, data: &[u8]| {
        let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
        out.extend_from_slice(data);
        out.extend_from_slice(b"\nendstream");
        out
    };
    let kids: String = (0..pages).map(|i| format!("{} 0 R ", 7 + 2 * i)).collect();
    let mut objects: Vec<Vec<u8>> = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {asks} >>").into(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>").into(),
        "<< /Type /Font /Subtype /Type0 /BaseFont /Alexandria /Encoding /Identity-H \
         /DescendantFonts [4 0 R] >>"
            .into(),
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Alexandria /CIDToGIDMap /Identity \
         /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
         /FontDescriptor 5 0 R >>"
            .into(),
        "<< /Type /FontDescriptor /FontName /Alexandria /Flags 4 /FontBBox [-1000 -500 2000 1200] \
         /ItalicAngle 0 /Ascent 968 /Descent -251 /CapHeight 700 /StemV 80 /FontFile2 6 0 R >>"
            .into(),
        stream(&format!("/Length1 {}", FONT.len()), FONT),
    ];
    for i in 0..pages {
        let mut p = Page {
            rtl,
            content: String::new(),
            fields: Vec::new(),
        };
        if i == 0 {
            p.content += "0.05 0.30 0.34 rg 0 0 595 842 re f 0.80 0.64 0.35 RG 3 w \
                40 40 515 762 re S 0.80 0.64 0.35 rg 48 420 160 4 re f\n";
            p.text(72., 330., 34., "1 1 1", pick(COVER));
        } else {
            let chapter = CHAPTERS[(i - 1) % CHAPTERS.len()];
            p.content +=
                "0.98 0.97 0.94 rg 0 0 595 842 re f 0.80 0.64 0.35 rg 72 700 451 1.5 re f\n";
            p.text(72., 126., 24., "0.05 0.30 0.34", pick(chapter));
            for n in 0..12 {
                let at = 190. + 42. * n as f32;
                p.text(
                    72.,
                    at,
                    14.,
                    "0.14 0.18 0.22",
                    pick(LINES[(n + i) % LINES.len()]),
                );
            }
            p.text(290., 790., 12., "0.45 0.40 0.30", &(i + 1).to_string());
        }
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents {} 0 R \
                 /Resources << /Font << /F1 3 0 R >> >> >>",
                8 + 2 * i
            )
            .into(),
        );
        objects.push(stream("", p.content.as_bytes()));
    }

    if asks.contains("/Outlines") {
        // Two chapters, right after the pages.
        let next = objects.len() + 2;
        objects.push(
            format!("<< /Title (Pen: and ink) /Dest [9 0 R /Fit] /Next {next} 0 R >>").into(),
        );
        objects.push("<< /Title (Composing) /Dest [15 0 R /Fit] >>".into());
    }

    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in objects.iter().enumerate() {
        writeln!(table, "{:010} 00000 n ", out.len()).unwrap();
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let (count, start) = (objects.len() + 1, out.len());
    out.extend_from_slice(
        format!(
            "xref\n0 {count}\n{table}trailer\n<< /Size {count} /Root 1 0 R >>\n\
             startxref\n{start}\n%%EOF\n"
        )
        .as_bytes(),
    );
    out
}
