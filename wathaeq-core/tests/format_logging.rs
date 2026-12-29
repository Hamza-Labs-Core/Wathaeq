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
    assert!(!log.contains("Canary"));
}
