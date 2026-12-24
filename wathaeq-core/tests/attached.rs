// SPDX-License-Identifier: MPL-2.0
//! Reading the files inside a PDF.
use std::sync::atomic::AtomicBool;
use wathaeq_core::{AttachedFile, Document, Error, Limits, Risk};

/// A PDF with these files: a name as it is written in the PDF, what comes before the length of
/// the stream, and the stream. Without a stream the file is not in the PDF.
fn pdf(files: &[(&str, &str, Option<&[u8]>)]) -> Vec<u8> {
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".to_vec(),
    ];
    let names: String = (0..files.len())
        .map(|i| format!("(f{i:03}) {} 0 R ", 5 + 2 * i))
        .collect();
    objects.push(format!("<< /Names [{names}] >>").into_bytes());
    for (i, (name, keys, bytes)) in files.iter().enumerate() {
        let ef = match bytes {
            Some(_) => format!("/EF << /F {} 0 R >>", 6 + 2 * i),
            None => String::new(),
        };
        objects.push(format!("<< /Type /Filespec /UF {name} {ef} >>").into_bytes());
        let bytes = bytes.unwrap_or_default();
        let mut stream = format!(
            "<< /Type /EmbeddedFile {keys} /Length {} >>\nstream\n",
            bytes.len()
        )
        .into_bytes();
        stream.extend_from_slice(bytes);
        stream.extend_from_slice(b"\nendstream");
        objects.push(stream);
    }
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = "0000000000 65535 f \n".to_string();
    for (i, object) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(object);
        out.extend_from_slice(b"\nendobj\n");
    }
    let (start, size) = (out.len(), objects.len() + 1);
    out.extend_from_slice(
        format!(
            "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
        )
        .as_bytes(),
    );
    out
}

fn read(doc: &Document, index: usize) -> Result<AttachedFile, Error> {
    doc.attached_file(index, &AtomicBool::new(false))
}

/// `text` as a PDF writes names in any language.
fn unicode(text: &str) -> String {
    let hex: String = text.encode_utf16().map(|c| format!("{c:04X}")).collect();
    format!("<FEFF{hex}>")
}

#[test]
fn every_byte_comes_out() {
    let all: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(&all, 6);
    // Far more than a page may unpack to.
    let zeros = vec![b' '; 5_000_000];
    let tight = miniz_oxide::deflate::compress_to_vec_zlib(&zeros, 9);
    let name = unicode("جدول \u{200F}المبيعات.csv");
    let doc = Document::open(
        pdf(&[
            (&name, "", Some(&all)),
            ("(b.bin2)", "/Filter /FlateDecode", Some(&packed)),
            ("(c.txt)", "/Filter /FlateDecode", Some(&tight)),
            ("(empty.txt)", "", Some(b"")),
        ]),
        Limits::attachment(),
    )
    .unwrap();
    let names: Vec<&str> = doc
        .embedded_files()
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    assert_eq!(names, ["جدول المبيعات.csv", "b.bin2", "c.txt", "empty.txt"]);
    for (i, want) in [&all, &all, &zeros, &Vec::new()].into_iter().enumerate() {
        let file = read(&doc, i).unwrap();
        assert_eq!(&file.bytes, want, "{i}");
        assert!(file.risk.is_none() && !file.misleading && !file.damaged);
    }
}

#[test]
fn what_is_missing_or_damaged_is_said() {
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(&[7; 9_000], 6);
    let mut broken = packed.clone();
    broken[2..].fill(0xFF);
    let doc = Document::open(
        pdf(&[
            ("(elsewhere.txt)", "", None),
            (
                "(short.txt)",
                "/Params << /Size 90 >>",
                Some(b"less than that"),
            ),
            ("(broken.txt)", "/Filter /FlateDecode", Some(&broken)),
            ("(strange.txt)", "/Filter /NoSuchFilter", Some(b"abc")),
            (
                "(half.txt)",
                "/Filter /FlateDecode",
                Some(&packed[..packed.len() / 2]),
            ),
        ]),
        Limits::attachment(),
    )
    .unwrap();
    assert!(!doc.embedded_files()[0].is_here() && read(&doc, 0).is_err());
    let short = read(&doc, 1).unwrap();
    assert!(short.damaged && short.bytes == b"less than that");
    // Damaged ones never look like whole ones.
    assert!(read(&doc, 2).map_or(true, |file| file.damaged));
    assert!(read(&doc, 3).is_err());
    assert!(read(&doc, 4).unwrap().damaged);
    assert!(read(&doc, 5).is_err());
    let stop = AtomicBool::new(true);
    assert!(matches!(doc.attached_file(1, &stop), Err(Error::Cancelled)));
}

#[test]
fn names_and_contents_tell_what_can_run() {
    let mut program = b"MZ".to_vec();
    program.resize(200, 1);
    let turned = unicode("bill\u{202E}fdp.exe");
    let doc = Document::open(
        pdf(&[
            ("(..\\\\..\\\\Startup\\\\run.bat)", "", Some(b"echo")),
            (&turned, "", Some(&program)),
            ("(photo.jpg)", "", Some(&program)),
            ("(report.pdf.txt)", "", Some(b"hello")),
            ("(report.docx.pdf)", "", Some(b"%PDF-1.7 and so on")),
            ("(report.docx.pdf)", "", Some(b"something else")),
            ("(report.pdf.xyz)", "", Some(&program)),
        ]),
        Limits::attachment(),
    )
    .unwrap();
    let list = doc.embedded_files();
    assert_eq!(
        (list[0].name.as_str(), list[0].risk),
        ("run.bat", Some(Risk::Script))
    );
    assert_eq!(
        (list[1].name.as_str(), list[1].misleading),
        ("billfdp.exe", true)
    );
    // Only its bytes give this one away.
    assert!(!list[2].potentially_executable);
    let photo = read(&doc, 2).unwrap();
    assert!(photo.risk == Some(Risk::Program) && photo.misleading);
    // Two endings are fine when the last one is harmless and true.
    for i in [3, 4] {
        let double = read(&doc, i).unwrap();
        assert!(double.risk.is_none() && !double.misleading && !double.other_content);
        assert!(!list[i].potentially_executable);
    }
    assert!(read(&doc, 5).unwrap().other_content);
    let unknown = read(&doc, 6).unwrap();
    assert!(unknown.risk == Some(Risk::Program) && unknown.misleading);
}
