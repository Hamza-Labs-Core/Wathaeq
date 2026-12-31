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
            more: Vec::new(),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let xmp = format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
             <x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n\
             <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n\
             <rdf:Description rdf:about=\"\" xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\">\n\
             <pdfaid:part>{}</pdfaid:part><pdfaid:conformance>{}</pdfaid:conformance>\n\
             </rdf:Description>{}</rdf:RDF></x:xmpmeta>\n<?xpacket end=\"w\"?>",
            self.part, self.level, self.xmp
        );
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
            stream("/Type /Metadata /Subtype /XML", xmp),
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
