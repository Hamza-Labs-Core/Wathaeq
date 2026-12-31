// SPDX-License-Identifier: MPL-2.0
//! The built-in PDF/A check: small files that keep to a profile, and one file for each rule that
//! is broken. Where veraPDF is there, it has to say the same about them.
#![cfg(not(target_arch = "wasm32"))]

use std::sync::atomic::AtomicBool;
use wathaeq_core::archive::{self, Check, Validator};
use wathaeq_core::{Document, Limits};

const ICC: &[u8] = include_bytes!("../icc/sRGB-v2-magic.icc");

/// A page with a coloured box, and everything that the profile asks for. Objects 8.. are `more`.
struct File {
    part: u8,
    level: char,
    head: Vec<u8>,
    tail: &'static str,
    trailer: String,
    catalog: String,
    intents: String,
    icc: Vec<u8>,
    page: String,
    resources: String,
    content: String,
    /// What the packet says beside the part and the level.
    xmp: String,
    /// What the file says of the packet. With a filter for digits, the packet is written so.
    packet: String,
    /// Parts of the packet that are written in another way.
    swaps: Vec<(&'static str, &'static str)>,
    more: Vec<Vec<u8>>,
}

fn stream(entries: &str, data: impl AsRef<[u8]>) -> Vec<u8> {
    let data = data.as_ref();
    let mut out = format!("<< {entries} /Length {} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

impl File {
    fn new(part: u8, level: char) -> Self {
        let version = if part == 1 { "1.4" } else { "1.7" };
        let mut head = format!("%PDF-{version}\n%").into_bytes();
        head.extend_from_slice(&[0xE2, 0xE3, 0xCF, 0xD3, b'\n']);
        Self {
            part,
            level,
            head,
            tail: "%%EOF\n",
            trailer: "/ID [<00112233445566778899AABBCCDDEEFF> <00112233445566778899AABBCCDDEEFF>]"
                .into(),
            catalog: "/OutputIntents [6 0 R]".into(),
            intents: "/DestOutputProfile 7 0 R".into(),
            icc: ICC.to_vec(),
            page: String::new(),
            resources: String::new(),
            content: "0.2 0.4 0.6 rg 20 20 100 50 re f".into(),
            xmp: String::new(),
            packet: "/Type /Metadata /Subtype /XML".into(),
            swaps: Vec::new(),
            more: Vec::new(),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut xmp = format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
             <x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n\
             <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n\
             <rdf:Description rdf:about=\"\" xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\">\n\
             <pdfaid:part>{}</pdfaid:part><pdfaid:conformance>{}</pdfaid:conformance>\n\
             </rdf:Description>{}</rdf:RDF></x:xmpmeta>\n<?xpacket end=\"w\"?>",
            self.part, self.level, self.xmp
        );
        for (old, new) in &self.swaps {
            assert!(xmp.contains(old), "{old}");
            xmp = xmp.replace(old, new);
        }
        if self.packet.contains("/ASCIIHexDecode") {
            xmp = xmp.bytes().map(|b| format!("{b:02X}")).collect();
            xmp.push('>');
        }
        let mut objects = vec![
            format!(
                "<< /Type /Catalog /Pages 2 0 R /Metadata 5 0 R {} >>",
                self.catalog
            )
            .into_bytes(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R \
                 /Resources << {} >> {} >>",
                self.resources, self.page
            )
            .into_bytes(),
            stream("", &self.content),
            stream(&self.packet, xmp),
            format!(
                "<< /Type /OutputIntent /S /GTS_PDFA1 /OutputConditionIdentifier (sRGB) {} >>",
                self.intents
            )
            .into_bytes(),
            stream("/N 3", &self.icc),
        ];
        objects.extend(self.more.iter().cloned());

        let mut out = self.head.clone();
        let mut table = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (i, body) in objects.iter().enumerate() {
            table += &format!("{:010} 00000 n \n", out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let start = out.len();
        out.extend_from_slice(table.as_bytes());
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R {} >>\nstartxref\n{start}\n{}",
                objects.len() + 1,
                self.trailer,
                self.tail
            )
            .as_bytes(),
        );
        out
    }

    /// A file that is attached the way part 3 asks for it, as objects 8 and 9.
    fn attach(&mut self, specification: &str, entries: &str, data: &[u8]) {
        self.catalog += " /Names << /EmbeddedFiles << /Names [(a.txt) 8 0 R] >> >>";
        self.more.push(
            format!(
                "<< /Type /Filespec /F (a.txt) /UF (a.txt) /EF << /F 9 0 R /UF 9 0 R >> \
                 {specification} >>"
            )
            .into_bytes(),
        );
        self.more
            .push(stream(&format!("/Type /EmbeddedFile {entries}"), data));
    }
}

const MODIFIED: &str = "/Subtype /text#2Fplain /Params << /ModDate (D:20270101120000Z) >>";

fn open(file: &File) -> Document {
    Document::open(file.bytes(), Limits::attachment()).unwrap()
}

fn verdict(file: &File) -> Check {
    archive::validate_builtin(&open(file), &AtomicBool::default())
}

/// It breaks a rule of this clause.
fn breaks(found: &Check, clause: &str) -> bool {
    let named = |rule: &String| rule.starts_with(&format!("{clause} "));
    matches!(found, Check::Violations(rules) if rules.iter().any(named))
}

/// What veraPDF says, on one system only: each file starts it anew.
fn oracle(doc: &Document) -> Option<Check> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    archive::validate_verapdf(doc, &AtomicBool::default())
}

const PROFILES: [(u8, char, &str); 5] = [
    (1, 'B', "1b"),
    (2, 'B', "2b"),
    (2, 'U', "2u"),
    (3, 'B', "3b"),
    (3, 'U', "3u"),
];

#[test]
fn a_small_file_passes_each_profile_without_another_program() {
    let mut wrong = Vec::new();
    for (part, level, name) in PROFILES {
        let doc = open(&File::new(part, level));
        let built_in = archive::validate_builtin(&doc, &AtomicBool::default());
        let expected = Check::Passed(name.into());
        if built_in != expected {
            wrong.push(format!("{name}: {built_in:?}"));
        }
        if let Some(other) = oracle(&doc).filter(|other| *other != expected) {
            wrong.push(format!("{name}, veraPDF: {other:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_answer_names_who_checked_and_a_stopped_check_is_no_pass() {
    let doc = open(&File::new(2, 'B'));
    let found = archive::validate(&doc, &AtomicBool::default());
    assert_eq!(found.result, Check::Passed("2b".into()));
    let expected = if archive::verapdf_available() {
        Validator::VeraPdf
    } else {
        Validator::BuiltIn
    };
    assert_eq!(found.by, expected);
    assert_eq!(Validator::BuiltIn.name(), "Wathaeq");
    assert_eq!(Validator::VeraPdf.name(), "veraPDF");

    let stopped = AtomicBool::new(true);
    assert_eq!(archive::validate_builtin(&doc, &stopped), Check::Incomplete);
    assert_eq!(archive::validate(&doc, &stopped).result, Check::Incomplete);
}

/// Something that breaks a rule: its name, the clause in part 1, the clause in parts 2 and 3, and
/// whether veraPDF names the same clause.
type Case = (
    &'static str,
    &'static str,
    &'static str,
    bool,
    fn(&mut File),
);

/// Every case has to be found under its clause, and only by it. An empty clause is no rule there.
fn broken(cases: &[Case]) {
    let mut wrong = Vec::new();
    for (name, one, later, known, change) in cases {
        for (part, clause) in [(1, one), (2, later), (3, later)] {
            if clause.is_empty() {
                continue;
            }
            let mut file = File::new(part, 'B');
            change(&mut file);
            let doc = open(&file);
            let names = |found: &Check| {
                matches!(found, Check::Violations(rules)
                    if rules.iter().any(|rule| rule.starts_with(&format!("{clause} "))))
            };
            let built_in = archive::validate_builtin(&doc, &AtomicBool::default());
            if !names(&built_in) {
                wrong.push(format!("{name}, part {part}, {clause}: {built_in:?}"));
            }
            // Part 3 has the same rules as part 2, but for attached files.
            if !*known || part == 3 {
                continue;
            }
            if let Some(other) = oracle(&doc).filter(|other| !names(other)) {
                wrong.push(format!("{name}, part {part}, {clause}, veraPDF: {other:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_file_itself_has_to_be_plain_and_complete() {
    broken(&[
        ("no comment with bytes", "6.1.2", "6.1.2", true, |f| {
            f.head.truncate(9)
        }),
        ("something after the end", "6.1.3", "6.1.3", true, |f| {
            f.tail = "%%EOF\nmore\n"
        }),
        ("no identifier", "6.1.3", "6.1.3", true, |f| {
            f.trailer.clear()
        }),
        ("LZW", "6.1.10", "6.1.7.2", true, |f| {
            f.catalog += " /WQTest 8 0 R";
            f.more.push(stream(
                "/Filter [/ASCIIHexDecode /LZWDecode]",
                "800B6050220C0C8501>",
            ));
        }),
        ("a stream elsewhere", "6.1.7", "6.1.7.1", true, |f| {
            f.catalog += " /WQTest 8 0 R";
            f.more.push(stream("/F (other.bin)", "x"));
        }),
        ("JPEG 2000", "6.1.10", "", false, |f| {
            f.resources += "/XObject << /X 8 0 R >>";
            f.content = "/X Do".into();
            f.more.push(stream(
                "/Type /XObject /Subtype /Image /Width 1 /Height 1 /Filter /JPXDecode",
                "x",
            ));
        }),
        ("layers", "6.1.13", "", true, |f| {
            f.catalog += " /OCProperties << /OCGs [] /D << /Name (a) >> >>";
        }),
    ]);
}

#[test]
fn nothing_runs_when_an_archive_is_opened() {
    broken(&[
        ("JavaScript", "6.6.1", "6.5.1", true, |f| {
            f.catalog += " /OpenAction << /Type /Action /S /JavaScript /JS (1) >>";
        }),
        ("Launch", "6.6.1", "6.5.1", true, |f| {
            f.catalog += " /OpenAction << /Type /Action /S /Launch /F (a.exe) >>";
        }),
        ("Sound", "6.6.1", "6.5.1", true, |f| {
            f.catalog += " /OpenAction << /Type /Action /S /Sound /Sound 8 0 R >>";
            f.more.push(stream("/Type /Sound /R 8000", "x"));
        }),
        ("Movie", "6.6.1", "6.5.1", true, |f| {
            f.catalog += " /OpenAction << /Type /Action /S /Movie /T (a) >>";
        }),
        ("a named action", "6.6.1", "6.5.1", true, |f| {
            f.catalog += " /OpenAction << /Type /Action /S /Named /N /Print >>";
        }),
        // The second of two actions, which is easily passed over.
        ("Launch after GoTo", "6.6.1", "6.5.1", true, |f| {
            f.catalog += " /OpenAction << /Type /Action /S /GoTo /D [3 0 R /Fit] \
                           /Next [<< /Type /Action /S /Launch /F (a.exe) >>] >>";
        }),
        ("scripts by name", "6.6.1", "6.5.1", false, |f| {
            f.catalog += " /Names << /JavaScript << /Names [(a) 8 0 R] >> >>";
            f.more.push(b"<< /S /JavaScript /JS (1) >>".to_vec());
        }),
        ("actions of the file", "6.6.2", "6.5.2", true, |f| {
            f.catalog += " /AA << /WC << /S /GoTo /D [3 0 R /Fit] >> >>";
        }),
        ("a page with actions", "", "6.5.2", true, |f| {
            f.page += "/AA << /O << /S /GoTo /D [3 0 R /Fit] >> >>";
        }),
        ("a form that changes itself", "6.9", "6.4.1", true, |f| {
            f.catalog += " /AcroForm << /Fields [] /NeedAppearances true >>";
        }),
        ("an XFA form", "", "6.4.2", true, |f| {
            f.catalog += " /AcroForm << /Fields [] /XFA 8 0 R >>";
            f.more.push(stream("", "<a/>"));
        }),
    ]);
}

#[test]
fn colours_mean_the_same_on_every_device() {
    broken(&[
        ("no intent", "6.2.3.3", "6.2.4.3", true, |f| {
            f.catalog.clear()
        }),
        ("CMYK for an RGB intent", "6.2.3.3", "6.2.4.3", true, |f| {
            f.content = "0 0 0 1 k 0 0 9 9 re f".into();
        }),
        ("CMYK in a form", "6.2.3.3", "6.2.4.3", true, |f| {
            f.resources += "/XObject << /X 8 0 R >>";
            f.content = "/X Do".into();
            f.more.push(stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 9 9]",
                "0 0 0 1 k 0 0 9 9 re f",
            ));
        }),
        ("a profile that is none", "6.2.2", "6.2.3", false, |f| {
            f.icc = vec![7; 200];
        }),
        ("two profiles", "6.2.2", "6.2.3", true, |f| {
            f.catalog = "/OutputIntents [6 0 R 8 0 R]".into();
            f.more.push(
                b"<< /Type /OutputIntent /S /GTS_PDFX /OutputConditionIdentifier (sRGB) \
                  /DestOutputProfile 9 0 R >>"
                    .to_vec(),
            );
            f.more.push(stream("/N 3", ICC));
        }),
        ("a transfer function", "6.2.8", "6.2.5", true, |f| {
            f.resources += "/ExtGState << /G << /TR /Identity >> >>";
            f.content = "/G gs 0 0 9 9 re f".into();
        }),
        ("smoothing", "6.2.4", "6.2.8", true, |f| {
            f.resources += "/XObject << /X 8 0 R >>";
            f.content = "9 0 0 9 0 0 cm /X Do".into();
            f.more.push(stream(
                "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB \
                 /BitsPerComponent 8 /Interpolate true",
                "abc",
            ));
        }),
        ("an unknown operator", "6.2.10", "6.2.2", true, |f| {
            f.content = "0 0 9 9 re f 1 wq".into();
        }),
    ]);
}

#[test]
fn part_one_has_no_transparency() {
    broken(&[
        ("a pale fill", "6.4", "", true, |f| {
            f.resources += "/ExtGState << /G << /ca 0.5 >> >>";
            f.content = "/G gs 0 0 9 9 re f".into();
        }),
        ("a pale line", "6.4", "", true, |f| {
            f.resources += "/ExtGState << /G << /CA 0.5 >> >>";
            f.content = "/G gs 0 0 9 9 re S".into();
        }),
        ("another mode", "6.4", "", true, |f| {
            f.resources += "/ExtGState << /G << /BM /Multiply >> >>";
            f.content = "/G gs 0 0 9 9 re f".into();
        }),
        ("a soft mask", "6.4", "", true, |f| {
            f.resources += "/XObject << /X 8 0 R >>";
            f.content = "9 0 0 9 0 0 cm /X Do".into();
            f.more.push(stream(
                "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB \
                 /BitsPerComponent 8 /SMask 9 0 R",
                "abc",
            ));
            f.more.push(stream(
                "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray \
                 /BitsPerComponent 8",
                "a",
            ));
        }),
        ("a page group", "6.4", "", true, |f| {
            f.page += "/Group << /Type /Group /S /Transparency /CS /DeviceRGB >>";
        }),
    ]);
    // The later parts allow all of this.
    let mut file = File::new(2, 'B');
    file.resources += "/ExtGState << /G << /ca 0.5 /CA 0.5 /BM /Multiply >> >>";
    file.content = "/G gs 0 0 9 9 re f".into();
    file.page += "/Group << /Type /Group /S /Transparency /CS /DeviceRGB >>";
    assert_eq!(
        archive::validate_builtin(&open(&file), &AtomicBool::default()),
        Check::Passed("2b".into())
    );
}

#[test]
fn notes_can_be_printed_and_have_a_look() {
    broken(&[
        ("a hidden note", "6.5.3", "6.3.2", true, |f| {
            f.page += "/Annots [<< /Type /Annot /Subtype /Square /Rect [0 0 9 9] /F 2 \
                       /AP << /N 8 0 R >> >>]";
            f.more.push(stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 9 9]",
                "0 0 9 9 re f",
            ));
        }),
        ("a note without a look", "", "6.3.3", true, |f| {
            f.page += "/Annots [<< /Type /Annot /Subtype /Square /Rect [0 0 9 9] /F 4 >>]";
        }),
        ("a sound", "6.5.2", "6.3.1", true, |f| {
            f.page += "/Annots [<< /Type /Annot /Subtype /Sound /Rect [0 0 9 9] /F 4 \
                       /Sound 8 0 R /AP << /N 9 0 R >> >>]";
            f.more.push(stream("/Type /Sound /R 8000", "x"));
            f.more
                .push(stream("/Type /XObject /Subtype /Form /BBox [0 0 9 9]", ""));
        }),
    ]);
}

#[test]
fn the_packet_and_the_document_information_agree() {
    let said = |title: &str| {
        format!(
            "<rdf:Description rdf:about=\"\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
             xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\">\
             <xmp:CreateDate>2027-01-02T03:04:05+02:00</xmp:CreateDate><dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">{title}</rdf:li></rdf:Alt>\
             </dc:title></rdf:Description>"
        )
    };
    let stop = AtomicBool::default();
    let file = |part, title: &str| {
        let mut file = File::new(part, 'B');
        file.trailer += " /Info 8 0 R";
        // The same moment, as each of the two writes it.
        file.more
            .push(b"<< /Title (Canary report) /CreationDate (D:20270102030405+02'00') >>".to_vec());
        file.xmp = said(title);
        open(&file)
    };
    let same = file(1, "Canary report");
    assert_eq!(
        archive::validate_builtin(&same, &stop),
        Check::Passed("1b".into())
    );
    let other = file(1, "Another");
    let Check::Violations(rules) = archive::validate_builtin(&other, &stop) else {
        panic!("another title in the packet passed");
    };
    assert!(rules.iter().any(|rule| rule.starts_with("6.7.3 ")));
    // The rules name parts of the format and never what the document says.
    assert!(!rules.iter().any(|rule| rule.contains("Canary")));
    for doc in [&same, &other] {
        if let Some(found) = oracle(doc) {
            let passed = matches!(found, Check::Passed(_));
            assert_eq!(passed, std::ptr::eq(doc, &same), "{found:?}");
        }
    }

    let mut none = File::new(2, 'B');
    none.level = 'X';
    assert!(matches!(
        archive::validate_builtin(&open(&none), &stop),
        Check::Violations(rules) if rules.iter().any(|rule| rule.contains("pdfaid"))
    ));
}

#[test]
fn fonts_are_in_the_file() {
    broken(&[("a font by name only", "6.3.4", "6.2.11.4.1", true, |f| {
        f.resources += "/Font << /F 8 0 R >>";
        f.content = "BT /F 9 Tf (A) Tj ET".into();
        f.more
            .push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
    })]);
    // Letters that nobody sees need no font program.
    let mut file = File::new(2, 'B');
    file.resources += "/Font << /F 8 0 R >>";
    file.content = "BT 3 Tr /F 9 Tf (A) Tj ET".into();
    file.more
        .push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
    let found = archive::validate_builtin(&open(&file), &AtomicBool::default());
    let missing = |rule: &String| rule.starts_with("6.2.11.4.1 ");
    assert!(!matches!(found, Check::Violations(rules) if rules.iter().any(missing)));
}

/// A font whose letter is a box, with or without a note on what it means.
fn boxed(level: char, name: &str, map: Option<&str>) -> Document {
    let mut file = File::new(2, level);
    file.resources += "/Font << /F 8 0 R >>";
    file.content = "0 0 0 rg BT /F 9 Tf (A) Tj ET".into();
    let unicode = if map.is_some() {
        "/ToUnicode 10 0 R"
    } else {
        ""
    };
    file.more.push(
        format!(
            "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] \
             /FontMatrix [0.001 0 0 0.001 0 0] /FirstChar 65 /LastChar 65 /Widths [1000] \
             /Encoding << /Type /Encoding /Differences [65 /{name}] >> \
             /CharProcs << /{name} 9 0 R >> /Resources << >> {unicode} >>"
        )
        .into_bytes(),
    );
    file.more
        .push(stream("", "1000 0 0 0 1000 1000 d1 100 100 800 800 re f"));
    file.more.push(stream(
        "",
        format!(
            "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
             /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
             /CMapName /Adobe-Identity-UCS def /CMapType 2 def\n\
             1 begincodespacerange <00> <FF> endcodespacerange\n{}\n\
             endcmap CMapName currentdict /CMap defineresource pop end end",
            map.unwrap_or_default()
        ),
    ));
    open(&file)
}

#[test]
fn the_u_levels_know_what_every_letter_means() {
    let one = "1 beginbfchar <41> <0041> endbfchar";
    let range = "1 beginbfrange <40> <42> <0040> endbfrange";
    let list = "1 beginbfrange <41> <42> [<0041> <00660069>] endbfrange";
    let other = "1 beginbfchar <42> <0042> endbfchar";
    let zero = "1 beginbfchar <41> <0000> endbfchar";
    let mut wrong = Vec::new();
    for (what, level, map, passes) in [
        ("a map", 'U', Some(one), true),
        ("a range", 'U', Some(range), true),
        ("a list", 'U', Some(list), true),
        ("no map", 'U', None, false),
        ("no map at level b", 'B', None, true),
        ("another letter", 'U', Some(other), false),
        ("no letter", 'U', Some(zero), false),
    ] {
        let doc = boxed(level, "box-1", map);
        let level = level.to_ascii_lowercase();
        let found = archive::validate_builtin(&doc, &AtomicBool::default());
        let right = |found: &Check| match found {
            Check::Passed(name) => passes && *name == format!("2{level}"),
            Check::Violations(rules) => {
                !passes && rules.iter().all(|rule| rule.starts_with("6.2.11.7"))
            }
            Check::Incomplete => false,
        };
        if !right(&found) {
            wrong.push(format!("{what}: {found:?}"));
        }
        if let Some(other) = oracle(&doc).filter(|other| !right(other)) {
            wrong.push(format!("{what}, veraPDF: {other:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn attached_files_say_what_they_are_for() {
    let stop = AtomicBool::default();
    let good = "/AFRelationship /Data";
    let linked = " /AF [8 0 R]";
    let mut wrong = Vec::new();
    for (what, part, specification, entries, link, clause) in [
        ("complete", 3, good, MODIFIED, linked, ""),
        ("no purpose", 3, "", MODIFIED, linked, "6.8"),
        ("no type", 3, good, "", linked, "6.8"),
        ("not linked", 3, good, MODIFIED, "", "6.8"),
        ("no archive in part 2", 2, good, MODIFIED, linked, "6.8"),
        ("nothing in part 1", 1, good, MODIFIED, "", "6.1.11"),
    ] {
        let mut file = File::new(part, 'B');
        file.catalog += link;
        file.attach(specification, entries, b"canary");
        let doc = open(&file);
        let right = |found: &Check| match found {
            Check::Passed(_) => clause.is_empty(),
            Check::Violations(rules) => {
                !clause.is_empty()
                    && rules
                        .iter()
                        .any(|rule| rule.starts_with(&format!("{clause} ")))
            }
            Check::Incomplete => false,
        };
        let found = archive::validate_builtin(&doc, &stop);
        if !right(&found) {
            wrong.push(format!("{what}: {found:?}"));
        }
        if let Some(other) = oracle(&doc).filter(|other| !right(other)) {
            wrong.push(format!("{what}, veraPDF: {other:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    // An archive inside an archive is what part 2 allows.
    let mut file = File::new(2, 'B');
    file.attach(
        "/AFRelationship /Data",
        "/Subtype /application#2Fpdf",
        &File::new(1, 'B').bytes(),
    );
    assert_eq!(
        archive::validate_builtin(&open(&file), &stop),
        Check::Passed("2b".into())
    );
    let mut inner = File::new(1, 'B');
    inner.trailer.clear();
    let mut file = File::new(2, 'B');
    file.attach("", "/Subtype /application#2Fpdf", &inner.bytes());
    assert!(matches!(
        archive::validate_builtin(&open(&file), &stop),
        Check::Violations(rules) if rules.iter().any(|rule| rule.starts_with("6.8 "))
    ));
}

#[test]
fn the_packet_is_written_as_the_rules_say() {
    broken(&[
        ("a packet without a type", "6.7.2", "6.6.2.1", false, |f| {
            f.packet = "/Subtype /XML".into()
        }),
        ("a packet of another type", "6.7.2", "6.6.2.1", false, |f| {
            f.packet = "/Type /Metadata /Subtype /Text".into()
        }),
        // Part 1 wants to find it without unpacking anything.
        ("a packed packet", "6.7.2", "", false, |f| {
            f.packet += " /Filter /ASCIIHexDecode"
        }),
        ("the size of the packet", "6.7.5", "6.6.2.1", false, |f| {
            f.swaps.push(("begin=", "bytes=\"9\" begin="))
        }),
        ("the encoding of it", "6.7.5", "6.6.2.1", false, |f| {
            f.swaps
                .push((" id=\"W5M0", " encoding = 'UTF-8' id=\"W5M0"))
        }),
    ]);
    let mut packed = File::new(2, 'B');
    packed.packet += " /Filter /ASCIIHexDecode";
    assert_eq!(verdict(&packed), Check::Passed("2b".into()));
    // The word is part of a value here, and no name of one.
    let mut quoted = File::new(2, 'B');
    quoted.swaps.push(("id=\"W5M0", "id=\"encoding bytes W5M0"));
    assert_eq!(verdict(&quoted), Check::Passed("2b".into()));
}

#[test]
fn the_level_is_said_once_and_in_its_place() {
    let part = "<pdfaid:part>2</pdfaid:part>";
    let conformance = "<pdfaid:conformance>B</pdfaid:conformance>";
    let attributes = "xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\" pdfaid:part=\"2\" \
                      pdfaid:conformance=\"B\">";
    let mut short = File::new(2, 'B');
    short.swaps = vec![
        (
            "xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\">",
            attributes,
        ),
        (part, ""),
        (conformance, ""),
    ];
    assert_eq!(verdict(&short), Check::Passed("2b".into()));

    let cases = [
        (
            "no envelope",
            vec![("<rdf:RDF ", "<x:RDF "), ("</rdf:RDF>", "</x:RDF>")],
        ),
        (
            "in no description",
            vec![
                ("<rdf:Description ", "<rdf:Bag "),
                ("</rdf:Description>", "</rdf:Bag>"),
            ],
        ),
        (
            "deeper than a description",
            vec![
                (part, "<rdf:Bag><pdfaid:part>2</pdfaid:part>"),
                (
                    conformance,
                    "<pdfaid:conformance>B</pdfaid:conformance></rdf:Bag>",
                ),
            ],
        ),
        (
            "the part twice",
            vec![(
                part,
                "<pdfaid:part>2</pdfaid:part><pdfaid:part>2</pdfaid:part>",
            )],
        ),
        (
            "two parts",
            vec![(
                part,
                "<pdfaid:part>2</pdfaid:part><pdfaid:part>1</pdfaid:part>",
            )],
        ),
        (
            "two levels",
            vec![(
                conformance,
                "<pdfaid:conformance>B</pdfaid:conformance>\
                 <pdfaid:conformance>U</pdfaid:conformance>",
            )],
        ),
        (
            "two envelopes",
            vec![(
                "</rdf:RDF>",
                "</rdf:RDF><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"/>",
            )],
        ),
    ];
    let mut wrong = Vec::new();
    let is_told = |found: &Check| {
        matches!(found, Check::Violations(rules)
            if rules.iter().any(|rule| rule.contains("pdfaid")))
    };
    for (what, swaps) in cases {
        let mut file = File::new(2, 'B');
        file.swaps = swaps;
        let found = verdict(&file);
        if !is_told(&found) {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    // Once as an element, and once more in another description.
    let mut file = File::new(2, 'B');
    file.xmp = "<rdf:Description rdf:about=\"\" xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\" \
                pdfaid:part=\"3\"/>"
        .into();
    let found = verdict(&file);
    if !is_told(&found) {
        wrong.push(format!("in two descriptions: {found:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_title_and_an_author_are_read_from_their_lists() {
    let title = |inner: &str| format!("<dc:title>{inner}</dc:title>");
    let creator = |inner: &str| format!("<dc:creator>{inner}</dc:creator>");
    let right_title = title(
        "<rdf:Alt><rdf:li xml:lang=\"ar\">Other</rdf:li>\
         <rdf:li xml:lang=\"x-default\">Canary</rdf:li></rdf:Alt>",
    );
    let right_creator = creator("<rdf:Seq><rdf:li>Somebody</rdf:li></rdf:Seq>");
    let mut wrong = Vec::new();
    for (what, title, creator, broken) in [
        ("both", right_title.clone(), right_creator.clone(), ""),
        (
            "a title for everybody that is another one",
            title(
                "<rdf:Alt><rdf:li xml:lang=\"ar\">Canary</rdf:li>\
                 <rdf:li xml:lang=\"x-default\">Other</rdf:li></rdf:Alt>",
            ),
            right_creator.clone(),
            "/Info /Title",
        ),
        (
            "a title for one language only",
            title("<rdf:Alt><rdf:li xml:lang=\"en\">Canary</rdf:li></rdf:Alt>"),
            right_creator.clone(),
            "/Info /Title",
        ),
        (
            "a title without a list",
            title("Canary"),
            right_creator,
            "/Info /Title",
        ),
        (
            "authors without an order",
            right_title.clone(),
            creator("<rdf:Bag><rdf:li>Somebody</rdf:li></rdf:Bag>"),
            "/Info /Author",
        ),
        (
            "two authors",
            right_title,
            creator("<rdf:Seq><rdf:li>Somebody</rdf:li><rdf:li>Another</rdf:li></rdf:Seq>"),
            "/Info /Author",
        ),
    ] {
        let mut file = File::new(1, 'B');
        file.trailer += " /Info 8 0 R";
        file.more
            .push(b"<< /Title (Canary) /Author (Somebody) >>".to_vec());
        file.xmp = format!(
            "<rdf:Description rdf:about=\"\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\
             {title}{creator}</rdf:Description>"
        );
        let found = verdict(&file);
        let right = match &found {
            Check::Passed(_) => broken.is_empty(),
            Check::Violations(rules) => {
                !broken.is_empty() && *rules == [format!("6.7.3 ({broken})")]
            }
            Check::Incomplete => false,
        };
        if !right {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_map_of_letters_is_read_to_its_end_or_not_believed() {
    let mut wrong = Vec::new();
    for (what, map, passes) in [
        ("a pair", "1 beginbfchar <41> <D83DDE00> endbfchar", true),
        (
            "a later entry inside an earlier one",
            "2 beginbfrange <00> <FF> <0100> <41> <41> <0041> endbfrange",
            true,
        ),
        (
            "an earlier entry inside a later one",
            "2 beginbfrange <41> <41> <0041> <00> <FF> <0100> endbfrange",
            true,
        ),
        (
            "an entry before a short one",
            "2 beginbfrange <00> <50> <0100> <30> <35> <0041> endbfrange",
            true,
        ),
        (
            "a list before another entry",
            "2 beginbfrange <30> <31> [<0030> <0031>] <41> <42> <0041> endbfrange",
            true,
        ),
        (
            "a letter that is not shown has none",
            "2 beginbfchar <42> <0000> <41> <0041> endbfchar",
            true,
        ),
        ("three digits", "1 beginbfchar <41> <004> endbfchar", false),
        ("no digits", "1 beginbfchar <41> <00G1> endbfchar", false),
        ("nothing", "1 beginbfchar <41> <> endbfchar", false),
        ("one byte", "1 beginbfchar <41> <41> endbfchar", false),
        ("half a pair", "1 beginbfchar <41> <D83D> endbfchar", false),
        (
            "the halves the other way",
            "1 beginbfchar <41> <DE00D83D> endbfchar",
            false,
        ),
        ("a mark", "1 beginbfchar <41> <FEFF> endbfchar", false),
        ("a name", "1 beginbfchar <41> /A endbfchar", false),
        (
            "codes of two lengths",
            "1 beginbfrange <41> <0042> <0041> endbfrange",
            false,
        ),
        (
            "a range that goes back",
            "1 beginbfrange <42> <41> <0041> endbfrange",
            false,
        ),
        (
            "past the last letter",
            "1 beginbfrange <40> <41> <FFFF> endbfrange",
            false,
        ),
        (
            "into the halves of pairs",
            "1 beginbfrange <40> <41> <D7FF> endbfrange",
            false,
        ),
        (
            "a list that is too short",
            "1 beginbfrange <40> <42> [<0040>] endbfrange",
            false,
        ),
        (
            "a list with a letter that is none",
            "1 beginbfrange <40> <42> [<0040> <D83D> <0042>] endbfrange",
            false,
        ),
        ("no end", "1 beginbfchar <41>", false),
    ] {
        // The name of the letter says nothing, so only the map can.
        let found =
            archive::validate_builtin(&boxed('U', "box-1", Some(map)), &AtomicBool::default());
        let right = if passes {
            found == Check::Passed("2u".into())
        } else {
            breaks(&found, "6.2.11.7.2")
        };
        if !right {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Letters of a font with many, which nobody sees, so that only their meaning counts.
fn many(encoding: &str, (registry, order): (&str, &str), map: Option<&str>, shown: &str) -> File {
    let mut file = File::new(2, 'U');
    file.resources += "/Font << /F 8 0 R >>";
    file.content = format!("BT 3 Tr /F 9 Tf <{shown}> Tj ET");
    let unicode = if map.is_some() {
        "/ToUnicode 10 0 R"
    } else {
        ""
    };
    let about =
        format!("/CIDSystemInfo << /Registry ({registry}) /Ordering ({order}) /Supplement 0 >>");
    let codes = |body: &str| {
        format!(
            "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n{body}\n\
             endcmap CMapName currentdict /CMap defineresource pop end end"
        )
    };
    file.more = vec![
        format!(
            "<< /Type /Font /Subtype /Type0 /BaseFont /Canary /Encoding {encoding} \
             /DescendantFonts [9 0 R] {unicode} >>"
        )
        .into_bytes(),
        format!("<< /Type /Font /Subtype /CIDFontType0 /BaseFont /Canary {about} >>").into_bytes(),
        stream("", codes(map.unwrap_or_default())),
        stream(
            &format!("/Type /CMap /CMapName /Canary {about}"),
            codes(
                "1 begincodespacerange <0000> <00FF> endcodespacerange\n\
                 1 begincidrange <0000> <00FF> 0 endcidrange",
            ),
        ),
    ];
    file
}

#[test]
fn a_collection_that_is_known_needs_no_map_and_others_do() {
    let japan = ("Adobe", "Japan1");
    let (whole, half) = (
        Some("1 beginbfchar <3042> <3042> endbfchar"),
        Some("1 beginbfchar <3042> <D83D> endbfchar"),
    );
    let mut wrong = Vec::new();
    for (what, encoding, info, map, passes) in [
        ("its own encoding", "/UniJIS-UTF16-H", japan, None, true),
        ("and a map", "/UniJIS-UTF16-H", japan, whole, true),
        (
            "a map that is broken",
            "/UniJIS-UTF16-H",
            japan,
            half,
            false,
        ),
        (
            "another registry",
            "/UniJIS-UTF16-H",
            ("Canary", "Japan1"),
            None,
            false,
        ),
        (
            "another order",
            "/UniJIS-UTF16-H",
            ("Adobe", "Canary"),
            None,
            false,
        ),
        (
            "no collection",
            "/Identity-H",
            ("Adobe", "Identity"),
            None,
            false,
        ),
        (
            "no collection, with a map",
            "/Identity-H",
            ("Adobe", "Identity"),
            whole,
            true,
        ),
    ] {
        let found = verdict(&many(encoding, info, map, "3042"));
        let right = if passes {
            found == Check::Passed("2u".into())
        } else {
            breaks(&found, "6.2.11.7.2")
        };
        if !right {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    // The encoding of another collection, or one that says nothing of letters: no pass.
    for encoding in ["/UniGB-UTF16-H", "/Identity-H"] {
        let found = verdict(&many(encoding, japan, None, "3042"));
        if matches!(found, Check::Passed(_)) {
            wrong.push(format!("{encoding}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bytes_that_are_no_code_of_the_font_have_no_meaning() {
    let map = Some("1 beginbfrange <0000> <00FF> <0100> endbfrange");
    let own = ("Adobe", "Identity");
    let inside = verdict(&many("11 0 R", own, map, "00410042"));
    assert_eq!(inside, Check::Passed("2u".into()));
    for shown in ["0141", "004101", "FFFF"] {
        let found = verdict(&many("11 0 R", own, map, shown));
        assert!(breaks(&found, "6.2.11.7.2"), "{shown}: {found:?}");
    }
}

/// A visible letter A of a font with this program.
fn printed(file: &mut File, kind: &str, key: &str, entries: &str, program: &[u8]) {
    file.resources += "/Font << /F 8 0 R >>";
    file.content = "0 0 0 rg BT /F 9 Tf (A) Tj ET".into();
    file.more = vec![
        format!(
            "<< /Type /Font /Subtype /{kind} /BaseFont /Canary /FirstChar 65 /LastChar 65 \
             /Widths [500] /Encoding /WinAnsiEncoding /FontDescriptor 9 0 R >>"
        )
        .into_bytes(),
        format!(
            "<< /Type /FontDescriptor /FontName /Canary /Flags 32 /FontBBox [0 0 1000 1000] \
             /ItalicAngle 0 /Ascent 900 /Descent -100 /CapHeight 700 /StemV 80 /{key} 10 0 R >>"
        )
        .into_bytes(),
        stream(entries, program),
    ];
}

const TABLES: &[u8] = include_bytes!("../../wathaeq-slint/assets/fonts/WathaeqSigns.ttf");

/// The font with the name of one of its tables written over.
fn without(table: &[u8; 4]) -> Vec<u8> {
    let mut font = TABLES.to_vec();
    let at = font.windows(4).position(|w| w == table).unwrap();
    font[at..at + 4].copy_from_slice(b"none");
    font
}

/// A compact font with the letter list at its byte `letters`, which is 23.
fn compact(letters: u8) -> Vec<u8> {
    let mut font = vec![1, 0, 4, 1];
    font.extend([0, 1, 1, 1, 2, b'A']);
    font.extend([0, 1, 1, 1, 5, 28, 0, letters, 17]);
    font.extend([0, 0, 0, 0]);
    font.extend([0, 1, 1, 1, 2, 14]);
    font
}

#[test]
fn a_font_program_has_all_of_its_parts() {
    let whole = |kind: &str, key: &str, entries: &str, program: &[u8]| {
        let mut file = File::new(2, 'B');
        printed(&mut file, kind, key, entries, program);
        verdict(&file)
    };
    let long = format!("/Length1 {}", TABLES.len());
    let compact_kind = "/Subtype /Type1C";
    let clear = b"%!PS-AdobeFont-1.0: Canary\ncurrentfile eexec\n".as_slice();
    let hidden = [clear, b"\x9a\x1f\x33\x07"].concat();
    let lengths = format!("/Length1 {} /Length2 4 /Length3 0", clear.len());
    for (kind, key, entries, program) in [
        ("TrueType", "FontFile2", long.as_str(), TABLES),
        ("Type1", "FontFile3", compact_kind, &compact(23)[..]),
        ("Type1", "FontFile", lengths.as_str(), &hidden[..]),
    ] {
        let found = whole(kind, key, entries, program);
        assert_eq!(found, Check::Passed("2b".into()), "{key}");
    }

    let half = &TABLES[..TABLES.len() / 2];
    let (no_places, no_widths) = (without(b"loca"), without(b"hmtx"));
    let mut wrong = Vec::new();
    for (what, kind, key, entries, program, clause) in [
        (
            "half a font",
            "TrueType",
            "FontFile2",
            "",
            half,
            "6.2.11.4.1",
        ),
        (
            "no places",
            "TrueType",
            "FontFile2",
            "",
            &no_places[..],
            "6.2.11.4.1",
        ),
        (
            "no widths",
            "TrueType",
            "FontFile2",
            "",
            &no_widths[..],
            "6.2.11.4.1",
        ),
        (
            "text",
            "TrueType",
            "FontFile2",
            "",
            &b"canary"[..],
            "6.2.11.4.1",
        ),
        (
            "letters elsewhere",
            "Type1",
            "FontFile3",
            compact_kind,
            &compact(99)[..],
            "6.2.11.4.1",
        ),
        (
            "half a compact font",
            "Type1",
            "FontFile3",
            compact_kind,
            &compact(23)[..20],
            "6.2.11.4.1",
        ),
        (
            "no lengths",
            "Type1",
            "FontFile",
            "",
            &hidden[..],
            "6.2.11.4.1",
        ),
        (
            "nothing hidden",
            "Type1",
            "FontFile",
            lengths.as_str(),
            clear,
            "6.2.11.4.1",
        ),
        // A whole program, but of another kind than the font.
        (
            "a compact program",
            "TrueType",
            "FontFile3",
            compact_kind,
            &compact(23)[..],
            "6.2.11.2",
        ),
        (
            "tables",
            "Type1",
            "FontFile2",
            long.as_str(),
            TABLES,
            "6.2.11.2",
        ),
        (
            "no kind",
            "Type1",
            "FontFile3",
            "",
            &compact(23)[..],
            "6.2.11.2",
        ),
    ] {
        let found = whole(kind, key, entries, program);
        if !breaks(&found, clause) {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The colour profile with these bytes written over.
fn profiled(at: usize, bytes: &[u8]) -> Vec<u8> {
    let mut icc = ICC.to_vec();
    icc[at..at + bytes.len()].copy_from_slice(bytes);
    icc
}

#[test]
fn a_colour_profile_is_whole_and_fits_its_place() {
    // The size, the version, the colours, the space between them, the count of the tags, the
    // name of the first one, and where it is.
    for (what, at, bytes) in [
        ("a size past the end", 0, &[0, 1, 0, 0][..]),
        ("version 1", 8, &[1][..]),
        ("other colours", 16, &b"CMYK"[..]),
        ("no space between", 20, &b"RGB "[..]),
        ("no mark", 36, &b"none"[..]),
        ("more tags than bytes", 128, &[255, 255, 255, 255][..]),
        ("no name", 132, &b"none"[..]),
        ("a tag past the end", 136, &[0, 0, 255, 0][..]),
        ("a tag in the list", 136, &[0, 0, 0, 132][..]),
    ] {
        let icc = profiled(at, bytes);
        let mut intent = File::new(2, 'B');
        intent.icc = icc.clone();
        let found = verdict(&intent);
        assert!(breaks(&found, "6.2.3"), "{what}: {found:?}");

        let mut space = File::new(2, 'B');
        space.resources += "/ColorSpace << /C [/ICCBased 8 0 R] >>";
        space.content = "/C cs 0 0 0 sc 0 0 9 9 re f".into();
        space.more.push(stream("/N 3", icc));
        let found = verdict(&space);
        assert!(breaks(&found, "6.2.4.2"), "{what}: {found:?}");
    }
}

/// The page has its own colours instead of those of a device, and no intent.
fn own_colours() -> File {
    let mut file = File::new(2, 'B');
    file.catalog.clear();
    file.resources += "/ColorSpace << /DefaultRGB [/ICCBased 8 0 R] >>";
    file.more.push(stream("/N 3", ICC));
    file
}

#[test]
fn colours_that_stand_for_those_of_a_device_have_to_fit() {
    assert_eq!(verdict(&own_colours()), Check::Passed("2b".into()));
    broken(&[
        ("one number for three", "6.2.3.3", "6.2.4.3", false, |f| {
            f.resources +=
                "/ColorSpace << /DefaultRGB [/CalGray << /WhitePoint [0.95 1 1.09] >>] >>";
        }),
        ("Lab", "6.2.3.3", "6.2.4.3", false, |f| {
            f.resources += "/ColorSpace << /DefaultRGB [/Lab << /WhitePoint [0.95 1 1.09] >>] >>";
        }),
        ("a broken profile", "6.2.3.2", "6.2.4.2", false, |f| {
            f.resources += "/ColorSpace << /DefaultRGB [/ICCBased 8 0 R] >>";
            f.more.push(stream("/N 3", vec![7; 200]));
        }),
        // The form names no resources, and gets the colours of the page.
        ("colours of the page", "", "6.2.2", false, |f| {
            f.resources += "/ColorSpace << /DefaultRGB [/ICCBased 8 0 R] >> \
                            /XObject << /X 9 0 R >>";
            f.content = "/X Do".into();
            f.more.push(stream("/N 3", ICC));
            f.more.push(stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 9 9]",
                "0.2 0.4 0.6 rg 0 0 9 9 re f",
            ));
        }),
    ]);
}

#[test]
fn what_lets_something_through_needs_a_space_to_mix_in() {
    let form = "/Type /XObject /Subtype /Form /BBox [0 0 9 9] /Resources << >>";
    let square = |more: &str| {
        format!(
            "/Annots [<< /Type /Annot /Subtype /Square /Rect [0 0 9 9] /F 4 \
             /AP << /N 9 0 R >> {more} >>]"
        )
    };
    let mut wrong = Vec::new();
    for (what, page, content, entries, passes) in [
        ("a form", String::new(), "/X Do", "", true),
        (
            "a group",
            String::new(),
            "/X Do",
            "/Group << /S /Transparency >>",
            false,
        ),
        ("a note", square("/CA 1"), "", "", true),
        ("a pale note", square("/CA 0.5"), "", "", false),
    ] {
        let mut file = own_colours();
        file.resources += "/XObject << /X 9 0 R >>";
        file.page = page;
        file.content = content.into();
        file.more.push(stream(&format!("{form} {entries}"), ""));
        let found = verdict(&file);
        let right = if passes {
            found == Check::Passed("2b".into())
        } else {
            breaks(&found, "6.2.10")
        };
        if !right {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    broken(&[
        // For a picture the key itself is not allowed, whatever it says.
        ("no mask, said aloud", "6.4", "", false, |f| {
            f.resources += "/XObject << /X 8 0 R >>";
            f.content = "9 0 0 9 0 0 cm /X Do".into();
            f.more.push(stream(
                "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB \
                 /BitsPerComponent 8 /SMask /None",
                "abc",
            ));
        }),
        ("a button that acts", "6.9", "6.4.1", false, |f| {
            f.page += "/Annots [<< /Type /Annot /Subtype /Widget /FT /Btn /T (a) \
                       /Rect [0 0 9 9] /F 4 /AP << /N 8 0 R >> \
                       /A << /Type /Action /S /GoTo /D [3 0 R /Fit] >> >>]";
            f.more
                .push(stream("/Type /XObject /Subtype /Form /BBox [0 0 9 9]", ""));
        }),
    ]);
}

#[test]
fn files_that_belong_to_the_document_are_named_in_a_list() {
    let whole = "/Type /Filespec /F (a) /UF (a) /AFRelationship /Data";
    let inside = "/EF << /F 9 0 R /UF 9 0 R >>";
    let list = "/AF [8 0 R]".to_string();
    let mut wrong = Vec::new();
    for (what, catalog, file, entries, passes) in [
        (
            "a list",
            list.clone(),
            format!("{whole} {inside}"),
            MODIFIED,
            true,
        ),
        (
            "a file in the list itself",
            format!("/AF [<< {whole} {inside} >>]"),
            String::new(),
            MODIFIED,
            true,
        ),
        (
            "no list",
            "/AF 8 0 R".into(),
            format!("{whole} {inside}"),
            MODIFIED,
            false,
        ),
        (
            "a list of the file",
            list.clone(),
            format!("{whole} {inside} /AF [8 0 R]"),
            MODIFIED,
            false,
        ),
        (
            "a file that is elsewhere",
            list.clone(),
            whole.to_string(),
            MODIFIED,
            false,
        ),
        (
            "one that is not there",
            list.clone(),
            format!("{whole} /EF << /F 9 0 R /UF 99 0 R >>"),
            MODIFIED,
            false,
        ),
        (
            "one that is no stream",
            list.clone(),
            format!("{whole} /EF << /F 9 0 R /UF 8 0 R >>"),
            MODIFIED,
            false,
        ),
        (
            "nothing inside",
            list.clone(),
            format!("{whole} /EF << >>"),
            MODIFIED,
            false,
        ),
        (
            "half a type",
            list.clone(),
            format!("{whole} {inside}"),
            "/Subtype /text",
            false,
        ),
        (
            "a type with a space",
            list.clone(),
            format!("{whole} {inside}"),
            "/Subtype /text#2Fpl#20ain",
            false,
        ),
        (
            "a type of three parts",
            list,
            format!("{whole} {inside}"),
            "/Subtype /text#2Fplain#2Fmore",
            false,
        ),
    ] {
        let mut document = File::new(3, 'B');
        document.catalog += &format!(" {catalog}");
        document.more = vec![
            format!("<< {file} >>").into_bytes(),
            stream(&format!("/Type /EmbeddedFile {entries}"), "canary"),
        ];
        let found = verdict(&document);
        let right = if passes {
            found == Check::Passed("3b".into())
        } else {
            breaks(&found, "6.8")
        };
        if !right {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_drawing_or_a_colour_made_of_itself_is_no_pass() {
    let form = |inside: &str| {
        stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [0 0 9 9] \
                 /Resources << /XObject << /X {inside} >> >>"
            ),
            "/X Do",
        )
    };
    let mut alone = File::new(2, 'B');
    alone.resources += "/XObject << /X 8 0 R >>";
    alone.content = "/X Do".into();
    alone.more.push(form("8 0 R"));

    let mut both = File::new(2, 'B');
    both.resources += "/XObject << /X 8 0 R >>";
    both.content = "/X Do".into();
    both.more = vec![form("9 0 R"), form("8 0 R")];

    let mut space = File::new(2, 'B');
    space.resources += "/ColorSpace << /C 8 0 R >>";
    space.content = "/C cs 0 sc 0 0 9 9 re f".into();
    space.more.push(b"[/Indexed 8 0 R 1 <0001>]".to_vec());

    let mut default = File::new(2, 'B');
    default.resources += "/ColorSpace << /DefaultRGB /DeviceRGB >>";

    let mut turns = File::new(2, 'B');
    turns.resources += "/ColorSpace << /DefaultRGB 8 0 R >>";
    turns
        .more
        .push(b"[/DeviceN [/Cyan /Magenta /Yellow] /DeviceRGB 9 0 R]".to_vec());
    turns.more.push(stream(
        "/FunctionType 4 /Domain [0 1 0 1 0 1] /Range [0 1 0 1 0 1]",
        "{ }",
    ));

    for (what, file) in [
        ("a form in itself", alone),
        ("two forms in each other", both),
        ("a space over itself", space),
        ("a default that is itself", default),
        ("a default over itself", turns),
    ] {
        assert_eq!(verdict(&file), Check::Incomplete, "{what}");
    }
}

#[test]
fn actions_and_layers_that_go_around_are_all_looked_at() {
    let around = |second: &str| {
        let mut file = File::new(2, 'B');
        file.catalog += " /OpenAction 8 0 R";
        file.more = vec![
            b"<< /Type /Action /S /GoTo /D [3 0 R /Fit] /Next 9 0 R >>".to_vec(),
            format!("<< /Type /Action {second} /Next [8 0 R 9 0 R] >>").into_bytes(),
        ];
        verdict(&file)
    };
    assert_eq!(
        around("/S /GoTo /D [3 0 R /Fit]"),
        Check::Passed("2b".into())
    );
    let found = around("/S /Launch /F (a.exe)");
    assert!(breaks(&found, "6.5.1"), "{found:?}");

    let layers = |order: &str| {
        let mut file = File::new(2, 'B');
        file.catalog += " /OCProperties << /OCGs [9 0 R 10 0 R] \
                          /D << /Name (a) /Order 8 0 R >> >>";
        file.more = vec![
            order.as_bytes().to_vec(),
            b"<< /Type /OCG /Name (one) >>".to_vec(),
            b"<< /Type /OCG /Name (two) >>".to_vec(),
        ];
        verdict(&file)
    };
    assert_eq!(
        layers("[9 0 R 8 0 R [(more) 10 0 R 8 0 R]]"),
        Check::Passed("2b".into())
    );
    let found = layers("[9 0 R 8 0 R]");
    assert!(breaks(&found, "6.9"), "{found:?}");
}
