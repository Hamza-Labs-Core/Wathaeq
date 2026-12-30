// SPDX-License-Identifier: MPL-2.0
#![cfg(all(
    feature = "write-text",
    feature = "logging",
    not(target_arch = "wasm32")
))]
use wathaeq_core::{
    epub, logging::init_file_logging, markdown, marks::exchange, EditSession, Limits,
};

#[test]
fn rotating_log_records_format_operations_without_book_or_annotation_content() {
    let dir = tempfile::tempdir().unwrap();
    let guard = init_file_logging(dir.path().into(), "formats.log")
        .unwrap()
        .unwrap();
    let limits = Limits::attachment();
    let bytes = markdown::open_to_pdf(b"# titleCanary\n\nbodyCanary", limits).unwrap();
    let mut edit = EditSession::open(bytes, limits).unwrap();
    exchange::import(&mut edit,br#"<xfdf><annots><text page="0" rect="5,10,25,30" title="authorCanary"><contents>noteCanary</contents></text></annots></xfdf>"#).unwrap();
    let doc = edit.live_document().unwrap();
    let json = exchange::export_web(&doc, &edit.marks().0).unwrap();
    // A reply goes along, and an attached file does not.
    let note = edit.marks().0[0].id;
    edit.add_reply(note, "replyCanary", "answererCanary", "D:20261230101500Z")
        .unwrap();
    let place = [60., 80., 80., 80., 60., 60., 80., 60.];
    edit.attach_file("fileCanary.csv", b"1".to_vec().into(), Some((0, place)))
        .unwrap();
    let rows = edit.marks().0;
    exchange::export_session(&edit, &rows, false).unwrap();
    exchange::export_session(&edit, &rows, true).unwrap();
    exchange::export_web_session(&edit, &rows).unwrap();
    exchange::import(&mut edit, &json).unwrap();
    let book = epub::export_epub(&doc).unwrap();
    epub::open_to_pdf(&book, limits).unwrap();
    drop(guard);
    let log = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect::<String>();
    for format in ["markdown", "epub", "annot.json", "xfdf"] {
        assert!(log.contains(format));
    }
    for format in ["xfdf", "fdf", "annot.json"] {
        let event = format!("format=\"{format}\" exported_count=2 skipped_count=1");
        let lines = log.lines().filter(|line| line.ends_with(&event));
        assert_eq!(lines.count(), 1, "{event}\n{log}");
    }
    assert!(!log.contains("Canary"));
}
