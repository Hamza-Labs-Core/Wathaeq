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
    file(&objects)
}

/// A file of these objects. The first one is the catalog.
fn file(objects: &[Vec<u8>]) -> Vec<u8> {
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
            (
                "(mixed.txt)",
                "/Filter [/FlateDecode /NoSuchFilter]",
                Some(&packed),
            ),
            (
                "(plain.txt)",
                "/Filter [/FlateDecode] /DecodeParms [null]",
                Some(&packed),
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
    let plain = read(&doc, 6).unwrap();
    assert!(!plain.damaged && plain.bytes == [7; 9_000]);
    assert!(read(&doc, 7).is_err());
    let stop = AtomicBool::new(true);
    assert!(matches!(doc.attached_file(1, &stop), Err(Error::Cancelled)));
}

/// These names, all with the bytes of one stream.
fn sharing(count: usize, packed: &[u8], keys: &str) -> Vec<u8> {
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".to_vec(),
    ];
    let names: String = (0..count)
        .map(|i| format!("(f{i:05}) << /Type /Filespec /UF (a.txt) /EF << /F 5 0 R >> >> "))
        .collect();
    objects.push(format!("<< /Names [{names}] >>").into_bytes());
    let mut stream = format!(
        "<< /Type /EmbeddedFile {keys} /Length {} >>\nstream\n",
        packed.len()
    )
    .into_bytes();
    stream.extend_from_slice(packed);
    stream.extend_from_slice(b"\nendstream");
    objects.push(stream);
    file(&objects)
}

#[test]
fn many_names_for_the_same_bytes_stop_at_the_limit() {
    let zeros = vec![b' '; 5_000_000];
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(&zeros, 9);
    let many = sharing(1_024, &packed, "/Filter /FlateDecode");
    let doc = Document::open(many, Limits::standalone()).unwrap();
    assert_eq!(doc.embedded_files().len(), 1_024);
    assert!(!doc.has_more_embedded_files());
    let go = AtomicBool::new(false);
    let look = |most: usize| doc.look_at_attached(most, &go);
    // Under the first one, between two, and one byte short of all.
    for most in [4_999_999, 12_000_000, 5_119_999_999] {
        assert!(
            matches!(look(most), Err(Error::BudgetExceeded(_))),
            "{most}"
        );
    }
    // Unpacked once, so this takes no longer than one of them.
    let looks = look(5_120_000_000).unwrap();
    assert_eq!((looks.len(), looks[1_023].index), (1_024, 1_023));
    assert!(looks
        .iter()
        .all(|look| look.risk.is_none() && !look.other_content));
    let stop = AtomicBool::new(true);
    let stopped = doc.look_at_attached(5_120_000_000, &stop);
    assert!(matches!(stopped, Err(Error::Cancelled)));
}

#[test]
fn files_that_are_not_listed_or_not_here_are_known() {
    let more = Document::open(sharing(1_025, b"abc", ""), Limits::standalone()).unwrap();
    assert_eq!(more.embedded_files().len(), 1_024);
    assert!(more.has_more_embedded_files());
    // Its bytes are said to be in another file.
    let other = sharing(1, b"abc", "/F (other.txt)");
    let doc = Document::open(other, Limits::standalone()).unwrap();
    assert!(!doc.embedded_files()[0].is_here() && read(&doc, 0).is_err());
    let go = AtomicBool::new(false);
    assert!(doc.look_at_attached(100, &go).unwrap().is_empty());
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
            ("(invoice.pdf)", "", Some(b"PK\x03\x04 and so on")),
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
    assert!(read(&doc, 7).unwrap().other_content);
    // Looking at all of them tells the same.
    let looks = doc.look_at_attached(1_000_000, &AtomicBool::new(false));
    for look in looks.unwrap() {
        let file = read(&doc, look.index).unwrap();
        assert_eq!(
            (look.name, look.risk, look.misleading, look.other_content),
            (file.name, file.risk, file.misleading, file.other_content)
        );
    }
}

#[test]
fn comments_follow_named_files_and_share_their_extraction_and_limits() {
    let name = unicode("../تقرير.pdf.exe");
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles << /Names [(note) 5 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 200] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Annots 7 0 R >>".to_vec(),
        b"<< /F (note.txt) /EF << /F 6 0 R >> >>".to_vec(),
        b"<< /Length 4 >>\nstream\nnote\nendstream".to_vec(),
        b"[<< /Subtype /Text /FS 5 0 R >> << /Subtype /FileAttachment >> 8 0 R << /Subtype /FileAttachment /FS << /UF () /F (../other.txt) /Desc (fallback) /EF << /F 6 0 R >> >> >>]".to_vec(),
        b"<< /Type /Annot /Subtype /FileAttachment /Contents (comment) /FS 9 0 R >>".to_vec(),
        format!("<< /UF {name} /F (plain.txt) /Desc (description) /EF << /UF 10 0 R >> >>").into_bytes(),
        b"<< /Type /EmbeddedFile /Length 3 /Params << /Size 3 >> >>\nstream\nabc\nendstream".to_vec(),
    ];
    let doc = Document::open(file(&objects), Limits::attachment()).unwrap();
    let files = doc.embedded_files();
    assert_eq!(files.len(), 3);
    assert_eq!(doc.security_report().embedded_files, 3);
    assert_eq!(files[0].page, None);
    assert_eq!(read(&doc, 0).unwrap().bytes, b"note");
    assert_eq!(files[1].page, Some(1));
    assert_eq!(files[1].name, "تقرير.pdf.exe");
    assert_eq!(files[1].description.as_deref(), Some("comment"));
    assert_eq!(files[1].size_bytes, Some(3));
    assert!(files[1].potentially_executable && files[1].misleading);
    let program = read(&doc, 1).unwrap();
    assert_eq!(program.bytes, b"abc");
    assert_eq!(program.risk, Some(Risk::Program));
    assert_eq!(files[2].name, "other.txt");
    assert_eq!(files[2].description.as_deref(), Some("fallback"));
    assert_eq!(read(&doc, 2).unwrap().bytes, b"note");
    let looks = doc.look_at_attached(11, &AtomicBool::new(false)).unwrap();
    assert_eq!(looks[1].risk, Some(Risk::Program));
    let mut limits = Limits::attachment();
    limits.max_embedded_files = 2;
    let limited = Document::open(file(&objects), limits).unwrap();
    assert_eq!(limited.embedded_files(), &files[..2]);
    assert!(limited.has_more_embedded_files());
}

#[test]
fn comments_without_a_name_tree_never_read_external_files() {
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [<< /Subtype /FileAttachment /FS << /F (data.txt) /EF << /F 4 0 R >> >> >> << /Subtype /FileAttachment /FS << /F (external.txt) >> >>] >>".to_vec(),
        b"<< /Length 3 >>\nstream\n#!/\nendstream".to_vec(),
    ];
    let doc = Document::open(file(&objects), Limits::attachment()).unwrap();
    assert_eq!(doc.embedded_files()[0].page, Some(0));
    let script = read(&doc, 0).unwrap();
    assert_eq!(script.risk, Some(Risk::Script));
    assert!(script.misleading);
    assert!(!doc.embedded_files()[1].is_here());
    assert!(read(&doc, 1).is_err());
    // Attachments with no visible rectangle can still be removed from the file list.
    let mut edit = wathaeq_core::EditSession::open(file(&objects), Limits::standalone()).unwrap();
    edit.remove_attachment(0).unwrap();
    let changed = edit.live_document().unwrap();
    assert_eq!(changed.embedded_files().len(), 1);
    assert_eq!(changed.embedded_files()[0].name, "external.txt");
    let mut limits = Limits::attachment();
    limits.max_page_annotations = 1;
    let limited = Document::open(file(&objects), limits).unwrap();
    assert_eq!(limited.embedded_files().len(), 1);
    assert!(limited.has_more_embedded_files());
}

#[test]
fn attaching_and_removing_share_undo_recovery_and_preserve_original_files() {
    use wathaeq_core::{EditSession, MarkKind, SaveMode};
    let raw = file(&[
        b"<< /Type /Catalog /Pages 2 0 R /Names 4 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 8 0 R] /Count 2 /MediaBox [0 0 200 200] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Annots [9 0 R] >>".to_vec(),
        b"<< /Dests << /Names [(kept) [3 0 R /Fit]] >> /EmbeddedFiles << /Kids [5 0 R] >> >>"
            .to_vec(),
        b"<< /Limits [(one.txt) (one.txt)] /Names [(one.txt) 6 0 R] >>".to_vec(),
        b"<< /Type /Filespec /F (one.txt) /Custom (keep) /EF << /F 7 0 R >> >>".to_vec(),
        b"<< /Type /EmbeddedFile /Length 5 >>\nstream\n\x00\xFFabc\nendstream".to_vec(),
        b"<< /Type /Page /Parent 2 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /FileAttachment /Rect [5 5 20 20] /FS 6 0 R >>".to_vec(),
    ]);
    let limits = Limits::standalone();
    let mut edit = EditSession::open(raw.clone(), limits).unwrap();
    edit.attach_file("one.txt", b"second".as_slice().into(), None)
        .unwrap();
    let at = (1, [20., 40., 40., 40., 20., 20., 40., 20.]);
    edit.attach_file("مرفق.js", b"sample".as_slice().into(), Some(at))
        .unwrap();
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert!(bytes.starts_with(&raw));
    assert!(String::from_utf8_lossy(&bytes[raw.len()..]).contains("/Dests"));
    let doc = edit.live_document().unwrap();
    assert_eq!(doc.embedded_files().len(), 4);
    assert_eq!(read(&doc, 0).unwrap().bytes, b"\x00\xFFabc");
    assert_eq!(read(&doc, 1).unwrap().bytes, b"second");
    assert_eq!(read(&doc, 2).unwrap().bytes, b"\x00\xFFabc");
    assert_eq!(read(&doc, 3).unwrap().risk, Some(Risk::Script));
    assert!(edit
        .marks()
        .0
        .iter()
        .all(|m| m.kind == MarkKind::FileAttachment));
    let copy = edit.recovery_bytes(None).unwrap();
    let mut edit = EditSession::from_recovery(&copy, None, limits).unwrap();
    edit.remove_attachment(1).unwrap();
    assert_eq!(edit.live_document().unwrap().embedded_files().len(), 3);
    assert!(edit.undo());
    assert!(edit.redo());
    edit.reverse_pages(&[]).unwrap();
    let moved = edit.live_document().unwrap();
    assert_eq!(moved.embedded_files()[1].name, "مرفق.js");
    assert_eq!(moved.embedded_files()[1].page, Some(0));
    edit.remove_attachment(1).unwrap();
    edit.remove_attachment(1).unwrap();
    let kept = Document::open(edit.save_bytes(SaveMode::Compact).unwrap(), limits).unwrap();
    assert_eq!(kept.embedded_files().len(), 1);
    assert_eq!(read(&kept, 0).unwrap().bytes, b"\x00\xFFabc");
    assert!(edit.marks().0.is_empty());
}

#[test]
fn attachments_are_bounded_and_scriptable_names_warn_on_every_platform() {
    use wathaeq_core::{attachment_warning, EditSession};
    for ext in [
        "exe", "BAT", "cmd", "ps1", "VBS", "js", "sh", "app", "msi", "scr", "jar",
    ] {
        assert!(attachment_warning(&format!("report.pdf.{ext}")));
    }
    assert!(!attachment_warning("report.txt"));
    let mut limits = Limits::attachment();
    limits.max_embedded_files = 1;
    let mut edit = EditSession::open(pdf(&[("(old.txt)", "", Some(b"old"))]), limits).unwrap();
    assert!(edit
        .attach_file("new.txt", Vec::new().into(), None)
        .is_err());
    assert!(!edit.can_undo());
    edit.remove_attachment(0).unwrap();
    assert!(edit.live_document().unwrap().embedded_files().is_empty());
    edit.attach_file("data.txt", b"new".as_slice().into(), None)
        .unwrap();
    assert_eq!(
        read(&edit.live_document().unwrap(), 0).unwrap().bytes,
        b"new"
    );
}
