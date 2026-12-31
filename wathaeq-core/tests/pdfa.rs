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
    /// What the list of pages says beside its one page.
    pages: String,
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
            pages: String::new(),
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
            format!("<< /Type /Pages /Kids [3 0 R] /Count 1 {} >>", self.pages).into_bytes(),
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
fn boxed((part, level): (u8, char), name: &str, map: Option<&str>) -> Document {
    let mut file = File::new(part, level);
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
        let doc = boxed((2, level), "box-1", map);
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
        (
            "a packet that is no stream",
            "6.7.2",
            "6.6.2.1",
            false,
            |f| f.page += "/Metadata << /Type /Metadata /Subtype /XML >>",
        ),
        (
            "a packet that is not there",
            "6.7.2",
            "6.6.2.1",
            false,
            |f| f.page += "/Metadata 99 0 R",
        ),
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
        // Together they would look like a level.
        (
            "all of it in the level",
            vec![
                (part, "<pdfaid:part></pdfaid:part>"),
                (conformance, "<pdfaid:conformance>2B</pdfaid:conformance>"),
            ],
        ),
        (
            "all of it in the part",
            vec![
                (part, "<pdfaid:part>2b</pdfaid:part>"),
                (conformance, "<pdfaid:conformance></pdfaid:conformance>"),
            ],
        ),
        (
            "a level that part 1 does not have",
            vec![
                (part, "<pdfaid:part>1</pdfaid:part>"),
                (conformance, "<pdfaid:conformance>U</pdfaid:conformance>"),
            ],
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
    // A small letter is still that level, and breaks the rule on how it is written.
    for (part, level, clause) in [
        (1, 'b', "6.7.11"),
        (2, 'b', "6.6.4"),
        (2, 'u', "6.6.4"),
        (3, 'b', "6.6.4"),
        (3, 'u', "6.6.4"),
    ] {
        let found = verdict(&File::new(part, level));
        if !breaks(&found, clause) {
            wrong.push(format!("{part}{level}: {found:?}"));
        }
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
            archive::validate_builtin(&boxed((2, 'U'), "box-1", Some(map)), &AtomicBool::default());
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
fn what_is_shown_in_a_known_encoding_has_to_be_letters() {
    let japan = ("Adobe", "Japan1");
    let mut wrong = Vec::new();
    for part in [2, 3] {
        let passed = Check::Passed(format!("{part}u"));
        for (encoding, shown, passes) in [
            ("/UniJIS-UTF16-H", "3042", true),
            ("/UniJIS-UTF16-H", "D83DDE000041", true),
            ("/UniJIS-UTF16-H", "30", false),
            ("/UniJIS-UTF16-H", "304230", false),
            ("/UniJIS-UTF16-H", "D800", false),
            ("/UniJIS-UTF16-V", "DC00", false),
            ("/UniJIS-UTF16-V", "3042D83D0041", false),
            ("/UniJIS-UTF16-H", "0000", false),
            ("/UniJIS-UTF16-H", "FEFF3042", false),
            ("/UniJIS-UTF16-H", "FFFE", false),
            ("/UniJIS-UCS2-H", "3042", true),
            ("/UniJIS-UCS2-HW-V", "30420041", true),
            ("/UniJIS-UCS2-H", "30", false),
            // Pairs are only in the other one.
            ("/UniJIS-UCS2-H", "D83DDE00", false),
            ("/UniJIS-UCS2-HW-H", "D800", false),
            ("/UniJIS-UCS2-V", "0000", false),
            ("/UniJIS-UCS2-V", "FEFF", false),
            ("/UniJIS-UCS2-V", "FFFE", false),
        ] {
            let mut file = many(encoding, japan, None, shown);
            file.part = part;
            let found = verdict(&file);
            let right = if passes {
                found == passed
            } else {
                breaks(&found, "6.2.11.7.2")
            };
            if !right {
                wrong.push(format!("part {part}, {encoding}, {shown}: {found:?}"));
            }
        }
        // Each string is one of its own, and a map does not make letters of half a code.
        let mut halves = many("/UniJIS-UTF16-H", japan, None, "");
        halves.content = "BT 3 Tr /F 9 Tf [<D83D> 9 <DE00>] TJ ET".into();
        let map = Some("1 beginbfchar <0030> <0030> endbfchar");
        for mut file in [halves, many("/UniJIS-UTF16-H", japan, map, "30")] {
            file.part = part;
            let found = verdict(&file);
            if !breaks(&found, "6.2.11.7.2") {
                wrong.push(format!("part {part}, {}: {found:?}", file.content));
            }
        }
        // How these cut their bytes into codes is not in the file, and not known here.
        for (encoding, order) in [
            ("/90ms-RKSJ-H", "Japan1"),
            ("/EUC-H", "Japan1"),
            ("/H", "Japan1"),
            ("/V", "Japan1"),
            ("/GBK-EUC-H", "GB1"),
            ("/ETen-B5-H", "CNS1"),
            ("/KSC-EUC-V", "Korea1"),
        ] {
            // A map says what its own codes mean, and not which bytes are codes.
            let map = Some("1 beginbfchar <82A0> <3042> endbfchar");
            for (shown, map, expected) in [
                ("82A0", None, &Check::Incomplete),
                ("82A0", map, &Check::Incomplete),
                ("82", map, &Check::Incomplete),
                ("", None, &passed),
                ("", map, &passed),
            ] {
                let mut file = many(encoding, ("Adobe", order), map, shown);
                file.part = part;
                let found = verdict(&file);
                if found != *expected {
                    let map = map.is_some();
                    wrong.push(format!(
                        "part {part}, {encoding}, <{shown}>, map: {map}: {found:?}"
                    ));
                }
            }
            // A map that is wrong is no question.
            let map = Some("1 beginbfchar <82A0> <D83D> endbfchar");
            let mut file = many(encoding, ("Adobe", order), map, "82A0");
            file.part = part;
            let found = verdict(&file);
            if !breaks(&found, "6.2.11.7.2") {
                wrong.push(format!("part {part}, {encoding}, a wrong map: {found:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_name_of_a_letter_is_a_letter_that_there_is() {
    let mut wrong = Vec::new();
    for part in [2, 3] {
        for (name, passes) in [
            ("A", true),
            ("uni0041", true),
            ("uni00410042", true),
            ("u0041", true),
            ("u1F600", true),
            ("u10FFFF", true),
            ("uniD800", false),
            ("uni0041D800", false),
            ("uni0000", false),
            ("uniFEFF", false),
            ("uniFFFE", false),
            ("uni00410", false),
            ("uD800", false),
            ("u0000", false),
            ("u110000", false),
            ("u00D800", false),
            ("u00FEFF", false),
            ("u000000", false),
            ("u00041", true),
            ("u01F600", true),
        ] {
            let doc = boxed((part, 'U'), name, None);
            let found = archive::validate_builtin(&doc, &AtomicBool::default());
            let right = if passes {
                found == Check::Passed(format!("{part}u"))
            } else {
                breaks(&found, "6.2.11.7.2")
            };
            if !right {
                wrong.push(format!("part {part}, {name}: {found:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_range_of_letters_has_only_letters_between_its_ends() {
    let mut wrong = Vec::new();
    for (what, map, passes) in [
        (
            "a range",
            "1 beginbfrange <0000> <1000> <3000> endbfrange",
            true,
        ),
        (
            "second halves",
            "1 beginbfrange <0000> <00FF> <D83DDC00> endbfrange",
            true,
        ),
        // What is wrong in the first one is written over by the second one.
        (
            "a range with a hole",
            "2 beginbfrange <0000> <2000> <D000> <07FF> <1000> <E000> endbfrange",
            true,
        ),
        (
            "a list with a hole",
            "2 beginbfrange <0000> <0002> [<0041> <0000> <0043>] <0001> <0001> <0042> endbfrange",
            true,
        ),
        (
            "over all of the halves",
            "1 beginbfrange <0000> <2000> <D000> endbfrange",
            false,
        ),
        (
            "over the first mark",
            "1 beginbfrange <0000> <0002> <FEFE> endbfrange",
            false,
        ),
        (
            "over the second mark",
            "1 beginbfrange <0000> <0002> <FFFD> endbfrange",
            false,
        ),
        (
            "past the second halves",
            "1 beginbfrange <0000> <0400> <D83DDE00> endbfrange",
            false,
        ),
        (
            "past the last unit",
            "1 beginbfrange <0000> <FFFF> <0041> endbfrange",
            false,
        ),
        (
            "a list that is too short",
            "1 beginbfrange <0000> <0002> [<0041> <0042>] endbfrange",
            false,
        ),
    ] {
        let found = verdict(&many(
            "/UniJIS-UTF16-H",
            ("Adobe", "Japan1"),
            Some(map),
            "3042",
        ));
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

/// The font with two wide letters of its four, and this many bytes for the widths.
fn narrow(size: u8) -> Vec<u8> {
    let mut font = TABLES.to_vec();
    let entry = |name: &[u8; 4]| font.windows(4).position(|w| w == name).unwrap();
    let (about, widths) = (entry(b"hhea"), entry(b"hmtx"));
    let about = u32::from_be_bytes(font[about + 8..about + 12].try_into().unwrap()) as usize;
    font[about + 34..about + 36].copy_from_slice(&[0, 2]);
    font[widths + 12..widths + 16].copy_from_slice(&[0, 0, 0, size]);
    font
}

/// A font with tables and this many letters, which a compact font of the second version draws.
fn second(compact: &[u8], letters: u8) -> Vec<u8> {
    let mut about = vec![0; 36];
    about[35] = 1;
    let tables: [(&[u8; 4], Vec<u8>); 5] = [
        (b"CFF2", compact.to_vec()),
        (b"head", vec![0; 54]),
        (b"hhea", about),
        (b"hmtx", vec![0; 2 + 2 * usize::from(letters)]),
        (b"maxp", vec![0, 0, 0x50, 0, 0, letters]),
    ];
    let mut font = b"OTTO\0\x05\0\0\0\0\0\0".to_vec();
    let mut data = Vec::new();
    for (name, table) in &tables {
        font.extend_from_slice(name.as_slice());
        font.extend([0; 4]);
        font.extend((12 + 16 * tables.len() as u32 + data.len() as u32).to_be_bytes());
        font.extend((table.len() as u32).to_be_bytes());
        data.extend_from_slice(table);
    }
    font.extend(data);
    font
}

#[test]
fn the_tables_of_a_font_hold_what_they_say() {
    let found = |kind: &str, key: &str, entries: &str, program: &[u8]| {
        let mut file = File::new(2, 'B');
        printed(&mut file, kind, key, entries, program);
        verdict(&file)
    };
    let widths = |size| found("TrueType", "FontFile2", "", &narrow(size));
    assert_eq!(widths(12), Check::Passed("2b".into()));
    for size in [8, 10, 11] {
        let found = widths(size);
        assert!(breaks(&found, "6.2.11.4.1"), "{size}: {found:?}");
    }

    // The header, the facts with the places of the letters and of the fonts, a list with nothing in
    // it, a list with one letter, and a list with one font.
    let whole = [
        2, 0, 5, 0, 9, 28, 0, 18, 17, 28, 0, 26, 12, 36, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 2, 21, 0, 0,
        0, 1, 1, 1, 4, 139, 139, 18,
    ];
    // Two fonts, and at its end which of them the letter is from.
    let double = [
        2, 0, 5, 0, 14, 28, 0, 23, 17, 28, 0, 31, 12, 36, 28, 0, 45, 12, 37, 0, 0, 0, 0, 0, 0, 0,
        1, 1, 1, 2, 21, 0, 0, 0, 2, 1, 1, 4, 7, 139, 139, 18, 139, 139, 18, 0, 0,
    ];
    let compact = |program: &[u8], letters: u8| {
        let program = second(program, letters);
        found("Type1", "FontFile3", "/Subtype /OpenType", &program)
    };
    for program in [&whole[..], &double[..]] {
        assert_eq!(compact(program, 1), Check::Passed("2b".into()));
        let found = compact(program, 2);
        assert!(breaks(&found, "6.2.11.4.1"), "a letter less: {found:?}");
    }
    let mut wrong = Vec::new();
    // One font, and at its end that the letter is from it. Only more fonts than one have that.
    let single = [
        2, 0, 5, 0, 14, 28, 0, 23, 17, 28, 0, 31, 12, 36, 28, 0, 41, 12, 37, 0, 0, 0, 0, 0, 0, 0,
        1, 1, 1, 2, 21, 0, 0, 0, 1, 1, 1, 4, 139, 139, 18, 0, 0,
    ];
    for (what, at, byte, passes) in [
        ("a choice of one", 18, 37, false),
        ("a choice of one at the start", 16, 0, false),
        ("one without a choice", 18, 38, true),
    ] {
        let mut program = single;
        program[at] = byte;
        let found = compact(&program, 1);
        let right = if passes {
            found == Check::Passed("2b".into())
        } else {
            breaks(&found, "6.2.11.4.1")
        };
        if !right {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    for (what, at, byte) in [
        ("nothing that chooses", 18, 38),
        ("a choice at the start", 16, 0),
        ("a choice past the end", 16, 47),
    ] {
        let mut program = double;
        program[at] = byte;
        let found = compact(&program, 1);
        if !breaks(&found, "6.2.11.4.1") {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    for (what, at, byte) in [
        ("the first version", 0, 1),
        ("another version", 1, 1),
        ("a short header", 2, 4),
        ("facts past the end", 4, 99),
        ("no place of the letters", 8, 15),
        ("letters past the end", 7, 99),
        ("no letters", 7, 14),
        ("no place of the fonts", 13, 38),
        ("fonts at the start", 11, 0),
        ("fonts past the end", 11, 99),
        ("no fonts", 11, 14),
        ("a shared list past the end", 14, 1),
        ("more letters than bytes", 18, 255),
        ("a letter past the end", 24, 99),
        ("a font past the end", 32, 99),
    ] {
        let mut program = whole;
        program[at] = byte;
        let found = compact(&program, 1);
        if !breaks(&found, "6.2.11.4.1") {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    for size in [1, 4, 8, 14, 18, 25, 35] {
        let found = compact(&whole[..size], 1);
        if !breaks(&found, "6.2.11.4.1") {
            wrong.push(format!("{size} bytes: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A compact font of the second version with two fonts and four letters, and this at its end to
/// say which letter is from which.
fn chosen(choice: &[u8]) -> Vec<u8> {
    let mut font: Vec<u8> = vec![2, 0, 5, 0, 14];
    font.extend([28, 0, 23, 17, 28, 0, 37, 12, 36, 28, 0, 51, 12, 37]);
    font.extend([0; 4]);
    font.extend([0, 0, 0, 4, 1, 1, 2, 3, 4, 5, 21, 21, 21, 21]);
    font.extend([0, 0, 0, 2, 1, 1, 4, 7, 139, 139, 18, 139, 139, 18]);
    assert_eq!(font.len(), 51);
    font.extend(choice);
    font
}

#[test]
fn each_letter_of_a_compact_font_is_from_one_of_its_fonts() {
    let cases: &[(&str, &[u8], bool)] = &[
        ("0", &[0, 0, 1, 1, 0], true),
        ("0, one letter less", &[0, 0, 1, 1], false),
        ("0, a third font", &[0, 0, 1, 2, 0], false),
        ("3", &[3, 0, 2, 0, 0, 0, 0, 2, 1, 0, 4], true),
        ("3, one range", &[3, 0, 1, 0, 0, 1, 0, 4], true),
        ("3, no range", &[3, 0, 0, 0, 4], false),
        ("3, a later start", &[3, 0, 1, 0, 1, 0, 0, 4], false),
        ("3, twice", &[3, 0, 2, 0, 0, 0, 0, 0, 1, 0, 4], false),
        (
            "3, back",
            &[3, 0, 3, 0, 0, 0, 0, 2, 1, 0, 1, 0, 0, 4],
            false,
        ),
        (
            "3, past the letters",
            &[3, 0, 2, 0, 0, 0, 0, 4, 1, 0, 4],
            false,
        ),
        ("3, a third font", &[3, 0, 2, 0, 0, 0, 0, 2, 2, 0, 4], false),
        ("3, an early end", &[3, 0, 2, 0, 0, 0, 0, 2, 1, 0, 3], false),
        ("3, a late end", &[3, 0, 2, 0, 0, 0, 0, 2, 1, 0, 5], false),
        ("3, no end", &[3, 0, 2, 0, 0, 0, 0, 2, 1, 0], false),
        ("3, half a range", &[3, 0, 2, 0, 0, 0, 0, 2], false),
        (
            "4",
            &[
                4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 1, 0, 0, 0, 4,
            ],
            true,
        ),
        (
            "4, one byte for a font",
            &[4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 0, 0, 0, 4],
            false,
        ),
        ("4, no range", &[4, 0, 0, 0, 0, 0, 0, 0, 4], false),
        (
            "4, a later start",
            &[4, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 4],
            false,
        ),
        (
            "4, twice",
            &[
                4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 4,
            ],
            false,
        ),
        (
            "4, past the letters",
            &[
                4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 1, 0, 0, 0, 4,
            ],
            false,
        ),
        (
            "4, a font with a high number",
            &[
                4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 0, 0, 0, 0, 4,
            ],
            false,
        ),
        (
            "4, another end",
            &[
                4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 1, 0, 0, 0, 5,
            ],
            false,
        ),
        (
            "4, half an end",
            &[4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 1, 0, 0],
            false,
        ),
        (
            "4, more ranges than bytes",
            &[4, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4],
            false,
        ),
        ("another way", &[1, 0, 1, 1, 0], false),
        ("nothing", &[], false),
    ];
    let mut wrong = Vec::new();
    for &(what, choice, passes) in cases {
        let mut file = File::new(2, 'B');
        let program = second(&chosen(choice), 4);
        let entries = "/Subtype /OpenType";
        printed(&mut file, "Type1", "FontFile3", entries, &program);
        let found = verdict(&file);
        let right = if passes {
            found == Check::Passed("2b".into())
        } else {
            breaks(&found, "6.2.11.4.1")
        };
        if !right {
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

/// Where the entry of this tag is in the list of the colour profile.
fn tag(name: &[u8; 4]) -> usize {
    let mut entries = (132..ICC.len()).step_by(12);
    entries.find(|at| ICC[*at..].starts_with(name)).unwrap()
}

/// The profile with this for one of its tags, which can get another name with it.
fn retagged(name: &[u8; 4], new: &[u8; 4], tagged: &[u8]) -> Vec<u8> {
    let mut icc = ICC.to_vec();
    let at = tag(name);
    icc[at..at + 4].copy_from_slice(new);
    icc[at + 4..at + 8].copy_from_slice(&(ICC.len() as u32).to_be_bytes());
    icc[at + 8..at + 12].copy_from_slice(&(tagged.len() as u32).to_be_bytes());
    icc.extend_from_slice(tagged);
    let all = icc.len() as u32;
    icc[..4].copy_from_slice(&all.to_be_bytes());
    icc
}

/// Three colours to three others by all of the parts that there can be: the last curves at 32, a
/// matrix at 68, the curves before it at 116, a table at 164, and the first curves at 208.
fn mixed() -> Vec<u8> {
    let mut out = tagged(b"mAB ", &[3, 3, 0, 0], 32);
    for (entry, at) in [(15, 32), (19, 68), (23, 116), (27, 164), (31, 208)] {
        out[entry] = at;
    }
    for _ in 0..3 {
        out.extend(tagged(b"curv", &[], 12));
    }
    out.extend([0; 48]);
    for _ in 0..3 {
        out.extend(tagged(b"para", &[], 16));
    }
    // Two points for each colour, and one byte for each of the 24 numbers.
    let mut table = vec![0; 44];
    table[..3].fill(2);
    table[16] = 1;
    out.extend(table);
    // One number, and two empty bytes before the next curve.
    for _ in 0..3 {
        out.extend(tagged(b"curv", &[0, 0, 0, 1], 16));
    }
    out.truncate(254);
    out
}

/// What a tag has: its kind, four empty bytes, these bytes, and zeros up to this size.
fn tagged(kind: &[u8; 4], begins: &[u8], size: usize) -> Vec<u8> {
    let mut out = [&kind[..], &[0; 4], begins].concat();
    out.resize(size, 0);
    out
}

#[test]
fn the_tags_of_a_colour_profile_are_what_they_should_be() {
    let mut wrong = Vec::new();
    let mut check = |what: String, icc: Vec<u8>, passes: bool| {
        let mut file = File::new(2, 'B');
        file.icc = icc;
        let found = verdict(&file);
        let right = if passes {
            found == Check::Passed("2b".into())
        } else {
            breaks(&found, "6.2.3")
        };
        if !right {
            wrong.push(format!("{what}: {found:?}"));
        }
    };
    for (name, kind) in [
        (b"desc", b"text"),
        (b"cprt", b"desc"),
        (b"wtpt", b"curv"),
        (b"rXYZ", b"curv"),
        (b"gXYZ", b"para"),
        (b"bXYZ", b"text"),
        (b"rTRC", b"XYZ "),
        (b"gTRC", b"text"),
        (b"bTRC", b"mluc"),
    ] {
        let what = String::from_utf8_lossy(name);
        let entry = tag(name);
        let start = u32::from_be_bytes(ICC[entry + 4..entry + 8].try_into().unwrap()) as usize;
        check(
            format!("{what} of another kind"),
            profiled(start, kind),
            false,
        );
        check(
            format!("{what} without its empty bytes"),
            profiled(start + 7, &[1]),
            false,
        );
    }
    // Cut off, though the counts in them say how much there should be.
    for (name, size) in [
        (b"desc", 12),
        (b"desc", 16),
        (b"desc", 94),
        (b"cprt", 7),
        (b"cprt", 8),
        (b"wtpt", 19),
        (b"rXYZ", 12),
        (b"rTRC", 12),
        (b"gTRC", 374),
        (b"bTRC", 11),
    ] {
        let what = String::from_utf8_lossy(name);
        let icc = profiled(tag(name) + 8, &u32::to_be_bytes(size));
        check(format!("{what} with {size} bytes"), icc, false);
    }
    // A text of one letter in one language, right after the list.
    let one = [
        0, 0, 0, 1, 0, 0, 0, 12, 101, 110, 85, 83, 0, 0, 0, 2, 0, 0, 0, 28,
    ];
    let text = |at: usize, byte: u8| {
        let mut text = one;
        text[at] = byte;
        text
    };
    // Three colours to three others, by a table with two points for each colour.
    let small: &[u8] = &[3, 3, 2, 0];
    let deep = |before: [u8; 2], after: [u8; 2]| {
        let mut table = tagged(b"mft2", small, 48);
        table.extend(before);
        table.extend(after);
        table[8..].to_vec()
    };
    // A description without a word, which says that this much of it is in a script of its own.
    let script = |count: u8| {
        let mut begins = vec![0; 15];
        begins[14] = count;
        begins
    };
    // The name, the kind, how it begins, its size, and whether all of it is there.
    let (xyz, curve, words, table) = (b"wtpt", b"rTRC", b"desc", b"A2B0");
    for (name, kind, begins, size, passes) in [
        (xyz, b"XYZ ", vec![], 20, true),
        (xyz, b"XYZ ", vec![], 19, false),
        (curve, b"curv", vec![0, 0, 0, 0], 12, true),
        (curve, b"curv", vec![0, 0, 0, 1], 14, true),
        (curve, b"curv", vec![0, 0, 0, 1], 13, false),
        (curve, b"curv", vec![0, 0, 0, 2], 14, false),
        (curve, b"curv", vec![255; 4], 40, false),
        (curve, b"curv", vec![], 11, false),
        (curve, b"para", vec![0, 0], 16, true),
        (curve, b"para", vec![0, 0], 15, false),
        (curve, b"para", vec![0, 1], 24, true),
        (curve, b"para", vec![0, 1], 23, false),
        (curve, b"para", vec![0, 2], 28, true),
        (curve, b"para", vec![0, 2], 27, false),
        (curve, b"para", vec![0, 3], 32, true),
        (curve, b"para", vec![0, 3], 31, false),
        (curve, b"para", vec![0, 4], 40, true),
        (curve, b"para", vec![0, 4], 39, false),
        (curve, b"para", vec![0, 5], 80, false),
        (curve, b"para", vec![0, 0, 0, 1], 16, false),
        (words, b"desc", vec![], 90, true),
        (words, b"desc", vec![], 89, false),
        (words, b"desc", vec![0, 0, 0, 1], 91, true),
        (words, b"desc", vec![0, 0, 0, 1], 90, false),
        (words, b"desc", vec![0, 0, 0, 1], 13, false),
        (
            words,
            b"desc",
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            92,
            true,
        ),
        (
            words,
            b"desc",
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            91,
            false,
        ),
        (
            words,
            b"desc",
            vec![0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255],
            120,
            false,
        ),
        (words, b"desc", script(67), 90, true),
        (words, b"desc", script(68), 90, false),
        (words, b"desc", vec![255; 4], 40, false),
        (words, b"mluc", one.to_vec(), 30, true),
        (words, b"mluc", one.to_vec(), 29, false),
        (words, b"mluc", text(3, 0).to_vec(), 30, false),
        (words, b"mluc", text(3, 2).to_vec(), 30, false),
        (words, b"mluc", text(0, 255).to_vec(), 30, false),
        (words, b"mluc", text(7, 11).to_vec(), 30, false),
        (words, b"mluc", text(19, 27).to_vec(), 30, false),
        (words, b"mluc", text(16, 255).to_vec(), 30, false),
        (b"cprt", b"text", vec![], 9, true),
        (b"cprt", b"text", vec![65, 66], 11, true),
        (b"cprt", b"text", vec![], 8, false),
        (b"cprt", b"text", vec![65, 66], 10, false),
        (table, b"mft1", small.to_vec(), 1608, true),
        (table, b"mft1", small.to_vec(), 1607, false),
        (table, b"mft1", vec![], 48, false),
        (table, b"mft1", vec![0, 3, 2, 0], 1608, false),
        (table, b"mft1", vec![3, 0, 2, 0], 1608, false),
        (table, b"mft1", vec![3, 3, 0, 0], 1608, false),
        (table, b"mft1", vec![3, 3, 2, 1], 1608, false),
        (table, b"mft1", vec![255, 3, 255, 0], 1608, false),
        (table, b"mft2", deep([0, 2], [0, 2]), 124, true),
        (table, b"mft2", deep([0, 2], [0, 2]), 123, false),
        (table, b"mft2", deep([0, 3], [0, 2]), 124, false),
        (table, b"mft2", deep([0, 1], [0, 2]), 124, false),
        (table, b"mft2", deep([0, 2], [0, 1]), 124, false),
        (table, b"mft2", deep([16, 1], [0, 2]), 40_000, false),
    ] {
        // The table is there instead of the curves.
        let old = if name == table { b"rXYZ" } else { name };
        let icc = retagged(old, name, &tagged(kind, &begins, size));
        let (name, kind) = (String::from_utf8_lossy(name), String::from_utf8_lossy(kind));
        let begins = &begins[..begins.len().min(8)];
        let what = format!("{name} as {kind} with {begins:?} and {size} bytes");
        check(what, icc, passes);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_table_of_curves_in_a_colour_profile_has_all_of_its_parts() {
    let found = |tag: &[u8]| {
        let mut file = File::new(2, 'B');
        file.icc = retagged(b"rXYZ", b"A2B0", tag);
        verdict(&file)
    };
    let passed = Check::Passed("2b".into());
    let whole = mixed();
    assert_eq!(found(&whole), passed);
    let mut wrong = Vec::new();
    for (what, at, byte, passes) in [
        // The table has points for three.
        ("two colours", 8, 2, false),
        ("points for a colour more", 167, 1, false),
        ("points for the last colour", 179, 1, false),
        // A matrix is always for three.
        ("two other colours", 9, 2, false),
        ("another kind", 1, b'B', false),
        ("no colours", 8, 0, false),
        ("four colours", 8, 4, false),
        ("17 colours", 8, 17, false),
        ("no other colours", 9, 0, false),
        ("four other colours", 9, 4, false),
        ("17 other colours", 9, 17, false),
        ("something in an empty place", 11, 1, false),
        ("no last curves", 15, 0, false),
        ("last curves in the head", 15, 31, false),
        ("last curves elsewhere", 15, 36, false),
        ("a matrix in the head", 19, 31, false),
        ("a matrix past the end", 19, 207, false),
        ("curves in the head", 23, 31, false),
        ("curves elsewhere", 23, 120, false),
        ("a table in the head", 27, 31, false),
        ("a table past the end", 27, 235, false),
        ("first curves past the end", 31, 224, false),
        ("a curve of another kind", 32, b'x', false),
        ("a curve without its empty bytes", 39, 1, false),
        ("a curve that covers the next one", 43, 1, false),
        ("a curve past the end", 67, 255, false),
        ("a kind of curve that is not known", 125, 5, false),
        ("a curve with another empty place", 127, 1, false),
        ("a longer kind of curve", 125, 1, false),
        ("no points", 165, 0, false),
        ("more points than numbers", 165, 255, false),
        ("no size of a number", 180, 0, false),
        ("a size of three bytes", 180, 3, false),
        ("a table with an empty place", 181, 1, false),
        ("one number more in the last curve", 251, 2, false),
    ] {
        let mut tag = whole.clone();
        tag[at] = byte;
        let found = found(&tag);
        let right = if passes {
            found == passed
        } else {
            breaks(&found, "6.2.3")
        };
        if !right {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    for size in [12, 32, 60, 100, 160, 200, 253] {
        let found = found(&whole[..size]);
        if !breaks(&found, "6.2.3") {
            wrong.push(format!("{size} bytes: {found:?}"));
        }
    }
    // Only a table makes three colours of two.
    let cases: [(&[usize], bool); 4] = [
        (&[], true),
        (&[19, 23], true),
        (&[27, 31], false),
        (&[19, 23, 27, 31], false),
    ];
    for (gone, passes) in cases {
        let mut tag = whole.clone();
        tag[8] = 2;
        tag[166] = 0;
        for entry in gone {
            tag[*entry] = 0;
        }
        let found = found(&tag);
        let right = if passes {
            found == passed
        } else {
            breaks(&found, "6.2.3")
        };
        if !right {
            wrong.push(format!("two colours, without {gone:?}: {found:?}"));
        }
    }
    // The matrix is there with the curves before it, and the table with those before that. Each
    // pair can be missing, but not one of the two.
    let parts = [
        (19_usize, "matrix"),
        (23, "curves"),
        (27, "table"),
        (31, "first"),
    ];
    for missing in 0..16_u8 {
        let mut tag = whole.clone();
        let mut what = String::from("without:");
        let gone = parts.map(|(entry, name)| {
            let gone = missing & (1_u8 << ((entry - 19) / 4)) != 0;
            if gone {
                tag[entry] = 0;
                what += &format!(" {name}");
            }
            gone
        });
        let found = found(&tag);
        let right = if gone[0] == gone[1] && gone[2] == gone[3] {
            found == passed
        } else {
            breaks(&found, "6.2.3")
        };
        if !right {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    // The last curves alone.
    let mut alone = whole[..68].to_vec();
    for entry in [19, 23, 27, 31] {
        alone[entry] = 0;
    }
    assert_eq!(found(&alone), passed);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The page has its own colours instead of those of a device, and no intent.
fn own_colours() -> File {
    let mut file = File::new(2, 'B');
    file.catalog.clear();
    file.resources += "/ColorSpace << /DefaultRGB [/ICCBased 8 0 R] >>";
    file.more.push(stream("/N 3", ICC));
    file
}

/// How one, three and four inks become the three colours of a profile.
const MIX_ONE: &str = "/FunctionType 4 /Domain [0 1] /Range [0 1 0 1 0 1]";
const MIX_THREE: &str = "/FunctionType 4 /Domain [0 1 0 1 0 1] /Range [0 1 0 1 0 1]";
const MIX_FOUR: &str = "/FunctionType 4 /Domain [0 1 0 1 0 1 0 1] /Range [0 1 0 1 0 1]";

#[test]
fn colours_that_stand_for_those_of_a_device_have_to_fit() {
    assert_eq!(verdict(&own_colours()), Check::Passed("2b".into()));
    // Inks can stand for them too, when there are as many and what they become is known.
    for (space, mix, content) in [
        (
            "/DefaultCMYK [/DeviceN [/Cyan /Magenta /Yellow /Black] [/ICCBased 8 0 R] 9 0 R]",
            stream(MIX_FOUR, "{ pop }"),
            "0 0 0 1 k 0 0 9 9 re f",
        ),
        (
            "/DefaultRGB [/DeviceN [/Cyan /Magenta /Yellow] [/ICCBased 8 0 R] 9 0 R]",
            stream(MIX_THREE, "{ }"),
            "0.2 0.4 0.6 rg 0 0 9 9 re f",
        ),
        (
            "/DefaultGray [/Separation /Black [/ICCBased 8 0 R] 9 0 R]",
            stream(MIX_ONE, "{ dup dup }"),
            "0.5 g 0 0 9 9 re f",
        ),
    ] {
        for part in [2, 3] {
            let mut file = File::new(part, 'B');
            file.catalog.clear();
            file.resources = format!("/ColorSpace << {space} >>");
            file.content = content.into();
            file.more = vec![stream("/N 3", ICC), mix.clone()];
            let expected = Check::Passed(format!("{part}b"));
            assert_eq!(verdict(&file), expected, "{space}");
        }
    }
    broken(&[
        ("one number for three", "6.2.3.3", "6.2.4.3", false, |f| {
            f.resources +=
                "/ColorSpace << /DefaultRGB [/CalGray << /WhitePoint [0.95 1 1.09] >>] >>";
        }),
        ("Lab", "6.2.3.3", "6.2.4.3", false, |f| {
            f.resources += "/ColorSpace << /DefaultRGB [/Lab << /WhitePoint [0.95 1 1.09] >>] >>";
        }),
        ("three inks for four", "6.2.3.3", "6.2.4.3", false, |f| {
            f.resources += "/ColorSpace << /DefaultCMYK \
                            [/DeviceN [/Cyan /Magenta /Yellow] [/ICCBased 8 0 R] 9 0 R] >>";
            f.content = "0 0 0 1 k 0 0 9 9 re f".into();
            f.more.push(stream("/N 3", ICC));
            f.more.push(stream(MIX_THREE, "{ }"));
        }),
        ("one ink for three", "6.2.3.3", "6.2.4.3", false, |f| {
            f.resources += "/ColorSpace << /DefaultRGB \
                            [/Separation /Black [/ICCBased 8 0 R] 9 0 R] >>";
            f.more.push(stream("/N 3", ICC));
            f.more.push(stream(MIX_ONE, "{ dup dup }"));
        }),
        ("a list of colours", "6.2.3.3", "6.2.4.3", false, |f| {
            f.resources += "/ColorSpace << /DefaultGray [/Indexed /DeviceRGB 0 <000000>] >>";
        }),
        ("a pattern", "6.2.3.3", "6.2.4.3", false, |f| {
            f.resources += "/ColorSpace << /DefaultGray [/Pattern] >>";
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
fn inks_say_what_they_look_like_in_other_colours() {
    let black = |function: &str| format!("[/Separation /Black /DeviceRGB {function}]");
    let two = |function: &str| format!("[/DeviceN [/Cyan /Black] /DeviceRGB {function}]");
    let one = "<< /FunctionType 2 /Domain [0 1] /C0 [1 1 1] /C1 [0 0 0] /N 1 >>";
    let range = "/Range [0 1 0 1 0 1]";
    let nothing = "/FunctionType 4 /Domain [0 1]";
    let mut wrong = Vec::new();
    // The colour, the entries of the function in object 8, and whether they fit together.
    for (what, space, entries, passes) in [
        ("powers", black(one), String::new(), true),
        (
            "parts",
            black(&format!(
                "<< /FunctionType 3 /Domain [0 1] /Functions [{one}] /Bounds [] /Encode [0 1] >>"
            )),
            String::new(),
            true,
        ),
        ("a program", black("8 0 R"), MIX_ONE.into(), true),
        (
            "samples",
            black("8 0 R"),
            format!("/FunctionType 0 /Domain [0 1] {range} /Size [1] /BitsPerSample 8"),
            true,
        ),
        (
            "two inks",
            two("8 0 R"),
            format!("/FunctionType 4 /Domain [0 1 0 1] {range}"),
            true,
        ),
        ("no function", black(""), String::new(), false),
        ("no function of two", two(""), String::new(), false),
        (
            "one that is not there",
            black("99 0 R"),
            String::new(),
            false,
        ),
        ("a name", black("/Identity"), String::new(), false),
        ("a number", black("1"), String::new(), false),
        (
            "a program that is none",
            black("<< /FunctionType 4 /Domain [0 1] >>"),
            String::new(),
            false,
        ),
        (
            "a kind that is not there",
            black("8 0 R"),
            format!("/FunctionType 1 /Domain [0 1] {range}"),
            false,
        ),
        (
            "no kind",
            black("8 0 R"),
            format!("/Domain [0 1] {range}"),
            false,
        ),
        ("no range", black("8 0 R"), nothing.into(), false),
        (
            "an empty range",
            black("8 0 R"),
            format!("{nothing} /Range []"),
            false,
        ),
        (
            "half a range",
            black("8 0 R"),
            format!("{nothing} /Range [0 1 0]"),
            false,
        ),
        (
            "a range that goes back",
            black("8 0 R"),
            format!("{nothing} /Range [0 1 1 0 0 1]"),
            false,
        ),
        (
            "no domain",
            black("8 0 R"),
            format!("/FunctionType 4 {range}"),
            false,
        ),
        (
            "a domain for two",
            black("8 0 R"),
            format!("/FunctionType 4 /Domain [0 1 0 1] {range}"),
            false,
        ),
        ("a domain for one", two("8 0 R"), MIX_ONE.into(), false),
        (
            "a domain that goes back",
            black("8 0 R"),
            format!("/FunctionType 4 /Domain [1 0] {range}"),
            false,
        ),
        (
            "a domain with a name",
            black("8 0 R"),
            format!("/FunctionType 4 /Domain [0 /A 1] {range}"),
            false,
        ),
        (
            "an ink without a name",
            format!("[/Separation (Black) /DeviceRGB {one}]"),
            String::new(),
            false,
        ),
        (
            "no inks",
            format!("[/DeviceN [] /DeviceRGB {one}]"),
            String::new(),
            false,
        ),
    ] {
        for (part, clause) in [(1, "6.2.3.4"), (2, "6.2.4.4"), (3, "6.2.4.4")] {
            let mut file = File::new(part, 'B');
            file.resources += &format!("/ColorSpace << /C {space} >>");
            file.content = "/C cs 0 0 9 9 re f".into();
            file.more.push(stream(&entries, "{ dup dup }"));
            let found = verdict(&file);
            let right = if passes {
                found == Check::Passed(format!("{part}b"))
            } else {
                breaks(&found, clause)
            };
            if !right {
                wrong.push(format!("{what}, part {part}: {found:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn what_inks_become_has_a_number_for_each_colour() {
    const GRAY: &str = "[/CalGray << /WhitePoint [0.95 1 1.09] >>]";
    const LAB: &str = "[/Lab << /WhitePoint [0.95 1 1.09] >>]";
    const ENDS: &str = "/C0 [1 1 1] /C1 [0 0 0]";
    let ink = |space: &str, function: &str| format!("[/Separation /Black {space} {function}]");
    let rgb = |function: &str| ink("/DeviceRGB", function);
    let two = |function: &str| format!("[/DeviceN [/Cyan /Black] /DeviceRGB {function}]");
    let powers = |more: &str| format!("<< /FunctionType 2 /Domain [0 1] {more} >>");
    let one = powers(&format!("{ENDS} /N 1"));
    let joined = |functions: &str, more: &str| {
        format!("<< /FunctionType 3 /Domain [0 1] /Functions [{functions}] {more} >>")
    };
    let pair = format!("{one} {one}");
    let three = format!("{pair} {one}");
    let nested = |depth: usize| {
        (0..depth).fold(one.clone(), |inside, _| {
            joined(&inside, "/Bounds [] /Encode [0 1]")
        })
    };
    let samples = |more: &str| format!("/FunctionType 0 /Domain [0 1] {more}");
    let range = "/Range [0 1 0 1 0 1]";
    let sized = format!("{range} /Size [2] /BitsPerSample 8");
    // The function in object 8 has these entries and this data. Object 9 is a profile with three
    // colours, and object 10 a function that is made of itself.
    let painted = |part: u8, space: &str, entries: &str, data: &[u8]| {
        let mut file = File::new(part, 'B');
        file.resources += &format!("/ColorSpace << /C {space} >>");
        file.content = "/C cs 0 0 9 9 re f /C cs 0 0 9 9 re f".into();
        file.more = vec![
            stream(entries, data),
            stream("/N 3", ICC),
            joined("10 0 R", "/Bounds [] /Encode [0 1]").into_bytes(),
        ];
        verdict(&file)
    };
    let mut wrong = Vec::new();
    let mut check_data = |what: &str, space: &str, entries: &str, data: &[u8], passes: bool| {
        for (part, clause) in [(1, "6.2.3.4"), (2, "6.2.4.4"), (3, "6.2.4.4")] {
            let found = painted(part, space, entries, data);
            let right = if passes {
                found == Check::Passed(format!("{part}b"))
            } else {
                breaks(&found, clause)
            };
            if !right {
                wrong.push(format!("{what}, part {part}: {found:?}"));
            }
        }
    };

    let mut check = |what: &str, space: String, entries: &str, passes: bool| {
        check_data(what, &space, entries, b"{ dup dup }", passes);
    };

    // From one number to another by a power. Without its ends it goes from 0 to 1, for one colour.
    for (what, space, more, passes) in [
        ("gray without ends", GRAY, "/N 1", true),
        ("gray with ends", GRAY, "/C0 [1] /C1 [0] /N 1", true),
        (
            "gray with three ends",
            GRAY,
            "/C0 [1 1 1] /C1 [0 0 0] /N 1",
            false,
        ),
        ("a power with a point", GRAY, "/N 1.5", true),
        ("no power", GRAY, "", false),
        ("a power that is a name", GRAY, "/N /A", false),
        ("no ends", "/DeviceRGB", "/N 1", false),
        ("no first end", "/DeviceRGB", "/C1 [0 0 0] /N 1", false),
        ("no last end", "/DeviceRGB", "/C0 [1 1 1] /N 1", false),
        (
            "a short end",
            "/DeviceRGB",
            "/C0 [1 1] /C1 [0 0 0] /N 1",
            false,
        ),
        (
            "a name in an end",
            "/DeviceRGB",
            "/C0 [1 1 1] /C1 [0 /A 0 0] /N 1",
            false,
        ),
        (
            "a name for a number",
            "/DeviceRGB",
            "/C0 [1 1 1] /C1 [0 /A 0] /N 1",
            false,
        ),
        ("a range", GRAY, "/N 1 /Range [0 1]", true),
        (
            "a range for three",
            GRAY,
            "/N 1 /Range [0 1 0 1 0 1]",
            false,
        ),
        ("a range that goes back", GRAY, "/N 1 /Range [1 0]", false),
        ("a range that is none", GRAY, "/N 1 /Range 1", false),
    ] {
        check(what, ink(space, &powers(more)), "", passes);
    }

    // Nothing is divided by zero, and a number below zero has no root.
    for (domain, power, passes) in [
        ("0 1", "-1", false),
        ("-1 1", "-1", false),
        ("-1 0", "-1", false),
        ("-2 -1", "-1", true),
        ("0.5 1", "-1", true),
        ("0 1", "0", true),
        ("-1 1", "2", true),
        ("0 1", "0.5", true),
        ("-1 1", "0.5", false),
        ("-2 -1", "0.5", false),
        ("-2 -1", "-0.5", false),
        ("0 1", "-0.5", false),
        ("0.5 1", "-0.5", true),
    ] {
        let function = format!("<< /FunctionType 2 /Domain [{domain}] /N {power} >>");
        let what = format!("{domain} to the power of {power}");
        check(&what, ink(GRAY, &function), "", passes);
    }

    // What the inks become.
    for (what, space, passes) in [
        ("Lab", ink(LAB, &one), true),
        ("a profile", ink("[/ICCBased 9 0 R]", &one), true),
        (
            "one number for a profile",
            ink("[/ICCBased 9 0 R]", &powers("/N 1")),
            false,
        ),
        ("three numbers for gray", ink(GRAY, &one), false),
        ("three numbers for four", ink("/DeviceCMYK", &one), false),
        ("a name", format!("{} /D {LAB}", ink("/D", &one)), true),
        (
            "the name of a name",
            format!("{} /D /E /E {LAB}", ink("/D", &one)),
            true,
        ),
        (
            "the name of gray",
            format!("{} /D {GRAY}", ink("/D", &one)),
            false,
        ),
        ("a name that nothing has", ink("/D", &one), false),
        (
            "a name of itself",
            format!("{} /D /D", ink("/D", &one)),
            false,
        ),
        ("the ink itself", ink("/C", &one), false),
        (
            "a list",
            ink("[/Indexed /DeviceRGB 0 <000000>]", &powers("/N 1")),
            false,
        ),
        ("a pattern", ink("/Pattern", &powers("/N 1")), false),
        (
            "another ink",
            ink(&ink(GRAY, &powers("/N 1")), &powers("/N 1")),
            false,
        ),
        (
            "other inks",
            ink(
                &format!("[/DeviceN [/Cyan] {GRAY} {}]", powers("/N 1")),
                &powers("/N 1"),
            ),
            false,
        ),
    ] {
        check(what, space, "", passes);
    }

    // One function after another.
    for (what, functions, more, passes) in [
        ("two parts", &pair, "/Bounds [0.5] /Encode [0 1 1 0]", true),
        (
            "three parts",
            &three,
            "/Bounds [0.5 0.7] /Encode [0 1 0 1 0 1]",
            true,
        ),
        (
            "bounds that go back",
            &three,
            "/Bounds [0.7 0.5] /Encode [0 1 0 1 0 1]",
            false,
        ),
        (
            "a bound past the end",
            &pair,
            "/Bounds [1.5] /Encode [0 1 0 1]",
            false,
        ),
        (
            "a bound before the start",
            &pair,
            "/Bounds [-1] /Encode [0 1 0 1]",
            false,
        ),
        (
            "a bound that is a name",
            &pair,
            "/Bounds [/A] /Encode [0 1 0 1]",
            false,
        ),
        (
            "a bound at the start",
            &pair,
            "/Bounds [0] /Encode [0 1 0 1]",
            false,
        ),
        // The last part has its end too, so that can be all there is of it.
        (
            "a bound at the end",
            &pair,
            "/Bounds [1] /Encode [0 1 0 1]",
            true,
        ),
        (
            "the last of two bounds at the end",
            &three,
            "/Bounds [0.5 1] /Encode [0 1 0 1 0 1]",
            true,
        ),
        (
            "two bounds at the end",
            &three,
            "/Bounds [1 1] /Encode [0 1 0 1 0 1]",
            false,
        ),
        (
            "the same bound twice",
            &three,
            "/Bounds [0.5 0.5] /Encode [0 1 0 1 0 1]",
            false,
        ),
        ("a bound less", &pair, "/Bounds [] /Encode [0 1 0 1]", false),
        ("a bound more", &one, "/Bounds [0.5] /Encode [0 1]", false),
        ("no bounds", &one, "/Encode [0 1]", false),
        (
            "half of the codes",
            &pair,
            "/Bounds [0.5] /Encode [0 1]",
            false,
        ),
        ("no codes", &one, "/Bounds []", false),
        ("no parts", &String::new(), "/Bounds [] /Encode []", false),
        (
            "a name for a part",
            &format!("{one} /A"),
            "/Bounds [0.5] /Encode [0 1 0 1]",
            false,
        ),
        (
            "a name with the parts",
            &format!("{one} /A"),
            "/Bounds [] /Encode [0 1]",
            false,
        ),
        (
            "a part for gray",
            &powers("/N 1"),
            "/Bounds [] /Encode [0 1]",
            false,
        ),
        (
            "a part of two numbers",
            &format!("<< /FunctionType 2 /Domain [0 1 0 1] {ENDS} /N 1 >>"),
            "/Bounds [] /Encode [0 1]",
            false,
        ),
        (
            "a program",
            &"8 0 R".to_string(),
            "/Bounds [] /Encode [0 1]",
            true,
        ),
    ] {
        check(what, rgb(&joined(functions, more)), MIX_ONE, passes);
    }
    // There is only one number to begin with, so there is no place for two functions.
    for (functions, more, passes) in [
        (&one, "/Bounds [] /Encode [0 1]", true),
        (&pair, "/Bounds [0] /Encode [0 1 0 1]", false),
    ] {
        let function =
            format!("<< /FunctionType 3 /Domain [0 0] /Functions [{functions}] {more} >>");
        check(&format!("{more} at zero"), rgb(&function), "", passes);
    }
    check("many inside each other", rgb(&nested(8)), "", true);
    check("too many inside each other", rgb(&nested(9)), "", false);
    check("a function of itself", rgb("10 0 R"), "", false);

    // These have one number only to begin with.
    let both = "/Domain [0 1 0 1]";
    for (what, function) in [
        (
            "a power of two inks",
            format!("<< /FunctionType 2 {both} {ENDS} /N 1 >>"),
        ),
        (
            "parts for two inks",
            format!("<< /FunctionType 3 {both} /Functions [{one}] /Bounds [] /Encode [0 1] >>"),
        ),
    ] {
        check(what, two(&function), "", false);
    }

    // Samples, and programs.
    for (what, entries, passes) in [
        ("samples", samples(&sized), true),
        (
            "samples that go back",
            samples(&format!("{sized} /Encode [1 0] /Decode [1 0 1 0 1 0]")),
            true,
        ),
        (
            "half a code",
            samples(&format!("{sized} /Encode [1]")),
            false,
        ),
        (
            "codes for two",
            samples(&format!("{sized} /Encode [0 1 0 1]")),
            false,
        ),
        (
            "one decoded",
            samples(&format!("{sized} /Decode [0 1]")),
            false,
        ),
        ("in lines", samples(&format!("{sized} /Order 1")), true),
        ("in curves", samples(&format!("{sized} /Order 3")), true),
        ("in order 2", samples(&format!("{sized} /Order 2")), false),
        ("in order 0", samples(&format!("{sized} /Order 0")), false),
        (
            "in half an order",
            samples(&format!("{sized} /Order 1.5")),
            false,
        ),
        (
            "in an order with a name",
            samples(&format!("{sized} /Order /Linear")),
            false,
        ),
        (
            "no size",
            samples(&format!("{range} /BitsPerSample 8")),
            false,
        ),
        (
            "a size of none",
            samples(&format!("{range} /Size [0] /BitsPerSample 8")),
            false,
        ),
        (
            "half a size",
            samples(&format!("{range} /Size [1.5] /BitsPerSample 8")),
            false,
        ),
        (
            "two sizes",
            samples(&format!("{range} /Size [2 2] /BitsPerSample 8")),
            false,
        ),
        (
            "a size in no list",
            samples(&format!("{range} /Size 2 /BitsPerSample 8")),
            false,
        ),
        ("no bits", samples(&format!("{range} /Size [2]")), false),
        (
            "five bits",
            samples(&format!("{range} /Size [2] /BitsPerSample 5")),
            false,
        ),
        (
            "12 bits",
            samples(&format!("{range} /Size [2] /BitsPerSample 12")),
            true,
        ),
        (
            "samples for gray",
            samples("/Range [0 1] /Size [2] /BitsPerSample 8"),
            false,
        ),
        (
            "samples without a range",
            samples("/Size [2] /BitsPerSample 8"),
            false,
        ),
        (
            "a program for gray",
            "/FunctionType 4 /Domain [0 1] /Range [0 1]".into(),
            false,
        ),
        (
            "a program for four",
            "/FunctionType 4 /Domain [0 1] /Range [0 1 0 1 0 1 0 1]".into(),
            false,
        ),
        (
            "a power in a stream",
            format!("/FunctionType 2 /Domain [0 1] {range} {ENDS} /N 1"),
            false,
        ),
    ] {
        check(what, rgb("8 0 R"), &entries, passes);
    }
    let entries = format!("/FunctionType 0 {both} {range} /Size [2] /BitsPerSample 8");
    check("one size for two inks", two("8 0 R"), &entries, false);
    let huge = "9999999999999999999";
    let entries = format!("/FunctionType 0 {both} {range} /Size [{huge} {huge}] /BitsPerSample 32");
    check("more samples than there are", two("8 0 R"), &entries, false);

    // The samples follow each other without a gap, and all of them are there.
    let entries = format!("/FunctionType 0 {both} {range} /Size [2 3] /BitsPerSample 8");
    for (size, passes) in [(17, false), (18, true), (19, true)] {
        let what = format!("two inks with {size} bytes");
        check_data(&what, &two("8 0 R"), &entries, &vec![0; size], passes);
    }
    for (bits, least) in [(1, 2), (2, 3), (4, 5), (8, 9), (12, 14), (16, 18), (32, 36)] {
        let entries = samples(&format!("{range} /Size [3] /BitsPerSample {bits}"));
        for (size, passes) in [(least - 1, false), (least, true)] {
            let what = format!("samples of {bits} bits with {size} bytes");
            check_data(&what, &rgb("8 0 R"), &entries, &vec![0; size], passes);
        }
    }
    // What counts is how many there are when they are unpacked.
    let entries = samples(&format!(
        "{range} /Size [1] /BitsPerSample 8 /Filter /ASCIIHexDecode"
    ));
    check_data("digits", &rgb("8 0 R"), &entries, b"000000>", true);
    check_data("digits less", &rgb("8 0 R"), &entries, b"0000>", false);
    // Nobody knows how many there are when they can't be read, or are elsewhere.
    for (more, expected) in [
        ("/Filter /DCTDecode", Check::Incomplete),
        (
            "/F (a)",
            Check::Violations(vec!["6.1.7.1 (stream /F)".into()]),
        ),
    ] {
        let entries = samples(&format!("{sized} {more}"));
        let found = painted(2, &rgb("8 0 R"), &entries, b"");
        if found != expected {
            wrong.push(format!("{more}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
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
fn files_belong_only_to_some_parts_of_the_document() {
    const FORM: &str = "/Type /XObject /Subtype /Form /BBox [0 0 9 9]";
    const IMAGE: &str = "/Type /XObject /Subtype /Image /Width 1 /Height 1 \
                         /ColorSpace /DeviceGray /BitsPerComponent 8";
    /// Where the file belongs, whether it may, and what makes it so.
    type Place = (&'static str, bool, fn(&mut File));
    // Object 8 is the file. What is added here begins with object 10.
    let cases: [Place; 38] = [
        ("the document", true, |f| f.catalog += " /AF [8 0 R]"),
        ("a page", true, |f| f.page += "/AF [8 0 R]"),
        ("a picture", true, |f| {
            f.resources += "/XObject << /X 10 0 R >>";
            f.more.push(stream(&format!("{IMAGE} /AF [8 0 R]"), "a"));
        }),
        ("the mask of a picture", true, |f| {
            f.resources += "/XObject << /X 10 0 R >>";
            f.more.push(stream(&format!("{IMAGE} /SMask 11 0 R"), "a"));
            f.more.push(stream(&format!("{IMAGE} /AF [8 0 R]"), "a"));
        }),
        ("a form", true, |f| {
            f.resources += "/XObject << /X 10 0 R >>";
            f.more.push(stream(&format!("{FORM} /AF [8 0 R]"), ""));
        }),
        ("a form in a form that is in itself", true, |f| {
            f.resources += "/XObject << /X 10 0 R >>";
            let inside = "/Resources << /XObject << /X 10 0 R /Y 11 0 R >> >>";
            f.more.push(stream(&format!("{FORM} {inside}"), ""));
            f.more.push(stream(&format!("{FORM} /AF [8 0 R]"), ""));
        }),
        ("a note", true, |f| {
            f.page += "/Annots [<< /Type /Annot /Subtype /Square /Rect [0 0 9 9] /F 4 \
                       /AP << /N 10 0 R >> /AF [8 0 R] >>]";
            f.more.push(stream(FORM, ""));
        }),
        ("the look of a note", true, |f| {
            f.page += "/Annots [<< /Type /Annot /Subtype /Square /Rect [0 0 9 9] /F 4 \
                       /AP << /N 10 0 R >> >>]";
            f.more.push(stream(&format!("{FORM} /AF [8 0 R]"), ""));
        }),
        ("a list of properties", true, |f| {
            f.resources += "/Properties << /P << /AF [8 0 R] >> >>";
            f.content = "/AF /P BDC 0 0 9 9 re f EMC".into();
        }),
        ("a list of properties for one point", false, |f| {
            f.resources += "/Properties << /P 10 0 R >>";
            f.content = "/AF /P DP 0 0 9 9 re f".into();
            f.more.push(b"<< /AF [8 0 R] >>".to_vec());
        }),
        ("a list of properties for another mark", false, |f| {
            f.resources += "/Properties << /P << /AF [8 0 R] >> >>";
            f.content = "/Span /P BDC 0 0 9 9 re f EMC".into();
        }),
        // Only what begins and ends can have files, and only when it says which.
        ("files for one point", false, |f| {
            f.resources += "/Properties << /P [8 0 R] >>";
            f.content = "/AF /P DP 0 0 9 9 re f".into();
        }),
        ("a point without files", false, |f| {
            f.content = "/AF MP 0 0 9 9 re f".into();
        }),
        ("a part without properties", false, |f| {
            f.content = "/AF BMC 0 0 9 9 re f EMC".into();
        }),
        ("a part that forgets its properties", false, |f| {
            f.content = "/AF BDC 0 0 9 9 re f EMC".into();
        }),
        ("other marks", true, |f| {
            f.catalog += " /AF [8 0 R]";
            f.resources += "/Properties << /P << /MCID 0 >> >>";
            f.content = "/A MP /A /P DP /A BMC 0 0 9 9 re f EMC".into();
        }),
        // The name can also be that of the file, or of the files.
        ("a file with a name", true, |f| {
            f.resources += "/Properties << /P 8 0 R >>";
            f.content = "/AF /P BDC 0 0 9 9 re f EMC".into();
        }),
        ("files with a name", true, |f| {
            f.resources += "/Properties << /P [8 0 R] >>";
            f.content = "/AF /P BDC 0 0 9 9 re f EMC".into();
        }),
        ("files with a name and a number", true, |f| {
            f.resources += "/Properties << /P 10 0 R >>";
            f.content = "/AF /P BDC 0 0 9 9 re f EMC".into();
            f.more.push(b"[8 0 R]".to_vec());
        }),
        ("no files with a name", false, |f| {
            f.resources += "/Properties << /P [] >>";
            f.content = "/AF /P BDC 0 0 9 9 re f EMC".into();
        }),
        ("a page between the files", false, |f| {
            f.resources += "/Properties << /P [8 0 R 3 0 R] >>";
            f.content = "/AF /P BDC 0 0 9 9 re f EMC".into();
        }),
        ("properties without files", false, |f| {
            f.resources += "/Properties << /P << /MCID 0 >> >>";
            f.content = "/AF /P BDC 0 0 9 9 re f EMC".into();
        }),
        ("a name that is not there", false, |f| {
            f.content = "/AF /P BDC 0 0 9 9 re f EMC".into();
        }),
        ("properties without files in the drawing", false, |f| {
            f.content = "/AF << /MCID 0 >> BDC 0 0 9 9 re f EMC".into();
        }),
        ("a list of properties in a form", true, |f| {
            f.resources += "/XObject << /X 10 0 R >>";
            f.content = "/X Do".into();
            let inside = "/Resources << /Properties << /P << /AF [8 0 R] >> >> >>";
            f.more.push(stream(
                &format!("{FORM} {inside}"),
                "/AF /P BDC 0 0 9 9 re f EMC",
            ));
        }),
        ("a list of properties that nothing has", false, |f| {
            f.resources += "/Properties << /P << /AF [8 0 R] >> >>";
        }),
        ("a list beside the one that is used", false, |f| {
            f.resources += "/Properties << /P << /AF [8 0 R] >> /Q << /MCID 0 >> >>";
            f.content = "/Span /Q BDC 0 0 9 9 re f EMC".into();
        }),
        // No file can be inside a drawing itself.
        ("properties in the drawing", false, |f| {
            f.content = "/AF << /AF [<< /Type /Filespec /EF << /F (a) >> >>] >> BDC \
                         0 0 9 9 re f EMC"
                .into();
        }),
        ("a part of the structure that goes around", true, |f| {
            f.catalog += " /StructTreeRoot 10 0 R";
            f.more.extend([
                b"<< /Type /StructTreeRoot /K 11 0 R >>".to_vec(),
                b"<< /Type /StructElem /S /Document /P 10 0 R /K [3 12 0 R 11 0 R] >>".to_vec(),
                b"<< /S /P /P 11 0 R /AF [8 0 R] >>".to_vec(),
            ]);
        }),
        ("a font", false, |f| {
            f.resources += "/Font << /F 10 0 R >>";
            f.more.push(
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /AF [8 0 R] >>".to_vec(),
            );
        }),
        ("the document information", false, |f| {
            f.trailer += " /Info 10 0 R";
            f.more.push(b"<< /Title (a) /AF [8 0 R] >>".to_vec());
        }),
        ("an action", false, |f| {
            f.catalog += " /OpenAction << /Type /Action /S /GoTo /D [3 0 R /Fit] /AF [8 0 R] >>";
        }),
        ("a graphics state", false, |f| {
            f.resources += "/ExtGState << /G << /AF [8 0 R] >> >>";
        }),
        ("the list of pages", false, |f| f.pages += "/AF [8 0 R]"),
        ("the root of the structure", false, |f| {
            f.catalog += " /StructTreeRoot << /Type /StructTreeRoot /AF [8 0 R] >>";
        }),
        ("a place in the structure", false, |f| {
            f.catalog += " /StructTreeRoot << /Type /StructTreeRoot \
                          /K << /Type /MCR /MCID 0 /Pg 3 0 R /AF [8 0 R] >> >>";
        }),
        ("something that nothing leads to", false, |f| {
            f.more.push(b"<< /AF [8 0 R] >>".to_vec());
        }),
        ("a picture that nothing leads to", false, |f| {
            f.more.push(stream(&format!("{IMAGE} /AF [8 0 R]"), "a"));
        }),
    ];
    let mut wrong = Vec::new();
    for (what, passes, change) in cases {
        let mut file = File::new(3, 'B');
        file.attach("/AFRelationship /Data", MODIFIED, b"canary");
        change(&mut file);
        // The file belongs to the document too, so only the other place can be wrong.
        if !passes {
            file.catalog += " /AF [8 0 R]";
        }
        let found = verdict(&file);
        let expected = if passes {
            Check::Passed("3b".into())
        } else {
            Check::Violations(vec!["6.8 (/AF)".into()])
        };
        if found != expected {
            wrong.push(format!("{what}: {found:?}"));
        }
    }
    // A form that has no names itself can't take those of the page.
    let mut file = File::new(3, 'B');
    file.attach("/AFRelationship /Data", MODIFIED, b"canary");
    file.resources += "/XObject << /X 10 0 R >> /Properties << /P [8 0 R] >>";
    file.content = "/X Do".into();
    file.more.push(stream(FORM, "/AF /P BDC 0 0 9 9 re f EMC"));
    let found = verdict(&file);
    if !breaks(&found, "6.2.2") {
        wrong.push(format!("the names of the page: {found:?}"));
    }
    // Before part 3 the mark means nothing.
    for content in ["/AF MP", "/AF /P DP", "/AF BMC EMC", "/AF BDC EMC"] {
        let mut file = File::new(2, 'B');
        file.resources += "/Properties << /P << /MCID 0 >> >>";
        file.content = content.into();
        let found = verdict(&file);
        if found != Check::Passed("2b".into()) {
            wrong.push(format!("{content}, part 2: {found:?}"));
        }
    }
    // A drawing can't point to anything by its number, so this one can't be read.
    let mut file = File::new(3, 'B');
    file.attach("/AFRelationship /Data", MODIFIED, b"canary");
    file.content = "/AF << /AF [8 0 R] >> BDC 0 0 9 9 re f EMC".into();
    let found = verdict(&file);
    if matches!(found, Check::Passed(_)) {
        wrong.push(format!("a number in the drawing: {found:?}"));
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
    turns.more.push(b"[/DeviceRGB]".to_vec());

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
