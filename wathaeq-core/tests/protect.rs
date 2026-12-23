// SPDX-License-Identifier: MPL-2.0
//! Files saved with a password: they open with it, look the same, and give nothing away without it.
use wathaeq_core::{
    Allowed, Document, EditSession, Error, Limits, MarkKind, NewMark, Protection, Rect, SaveMode,
    SaveOptions,
};

fn sample(lang: &str) -> Vec<u8> {
    let path = format!(
        "{}/../docs/samples/agreement-{lang}.pdf",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(path).unwrap()
}

/// Something to type, different for each `n`.
fn word(n: u32) -> String {
    (0..8)
        .map(|i| char::from_u32(0x0628 + (n + i) % 16).unwrap())
        .collect()
}

fn open(bytes: &[u8], word: Option<&str>) -> Result<Document, Error> {
    Document::open_with(bytes.to_vec(), word, Limits::attachment())
}

fn texts(doc: &Document) -> Vec<String> {
    (0..doc.page_count())
        .map(|i| doc.page_text(i).unwrap().text.clone())
        .collect()
}

fn contains(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|w| w == part)
}

#[test]
fn both_passwords_open_the_file_and_nothing_shows_without_them() {
    for lang in ["ar", "en"] {
        let bytes = sample(lang);
        let mut edit = EditSession::open(bytes.clone(), Limits::attachment()).unwrap();
        assert!(edit.can_protect() && !edit.is_dirty());
        let allowed = Allowed {
            print: false,
            copy: false,
            ..Allowed::default()
        };
        let (user, owner) = (word(1), word(5));
        edit.protect(Some(Protection::new(&user, &owner, allowed).unwrap()))
            .unwrap();
        assert!(edit.is_dirty());
        // Every way of saving writes the whole file anew.
        for mode in [SaveMode::Incremental, SaveMode::Compact] {
            let saved = edit.save_bytes(mode).unwrap();
            for wrong in [None, Some(word(2))] {
                let opened = open(&saved, wrong.as_deref());
                assert!(matches!(opened, Err(Error::PasswordRequired)));
            }
            for part in ["ObjStm", "%PDF-1.4", &user, &owner] {
                assert!(!contains(&saved, part.as_bytes()), "{part}");
            }
            let before = Document::open(bytes.clone(), Limits::attachment()).unwrap();
            for right in [&user, &owner] {
                let doc = open(&saved, Some(right)).unwrap();
                assert_eq!(texts(&doc), texts(&before));
                assert_eq!(doc.metadata(), before.metadata());
                let encryption = &doc.security_report().encryption;
                assert_eq!(encryption.cipher.as_deref(), Some("AES-256"));
                assert!(encryption.encrypted && !encryption.weak_cipher);
                let p = encryption.permissions.unwrap();
                assert_eq!((p & 4, p & 16, p & 8, p & 32), (0, 0, 8, 32));
            }
        }
        // Two saves never look alike, even with the same words in them.
        assert_ne!(
            edit.save_bytes(SaveMode::Compact).unwrap(),
            edit.save_bytes(SaveMode::Compact).unwrap()
        );
        edit.mark_saved();
        assert!(!edit.is_dirty());
        edit.protect(None).unwrap();
        assert!(edit.is_dirty());
        open(&edit.save_bytes(SaveMode::Compact).unwrap(), None).unwrap();
    }
}

#[test]
fn a_file_with_only_limits_opens_without_a_password() {
    let mut edit = EditSession::open(sample("en"), Limits::attachment()).unwrap();
    let allowed = Allowed {
        change: false,
        ..Allowed::default()
    };
    edit.protect(Some(Protection::new("", &word(3), allowed).unwrap()))
        .unwrap();
    let saved = edit.save_bytes(SaveMode::Compact).unwrap();
    assert!(open(&saved, None).is_ok());

    // What its author keeps back can't be lifted by giving it another password.
    let mut again = EditSession::open(saved, Limits::attachment()).unwrap();
    assert!(!again.can_protect());
    let other = Protection::new(&word(4), "", Allowed::default()).unwrap();
    assert!(again.protect(Some(other)).is_err());
    assert!(again.protection().is_none());
}

#[test]
fn a_file_with_a_password_gets_another_one() {
    let mut edit = EditSession::open(sample("ar"), Limits::attachment()).unwrap();
    let lock = |n| Protection::new(&word(n), "", Allowed::default()).unwrap();
    edit.protect(Some(lock(1))).unwrap();
    let saved = edit.save_bytes(SaveMode::Compact).unwrap();
    let doc = open(&saved, Some(&word(1))).unwrap();
    let mut again = EditSession::from_document(doc.into(), saved);
    assert!(again.requires_decrypt_consent());
    again.protect(Some(lock(6))).unwrap();
    // No question about an open copy: there is none.
    let saved = again.save_bytes(SaveMode::Incremental).unwrap();
    assert!(open(&saved, Some(&word(1))).is_err());
    assert!(open(&saved, Some(&word(6))).is_ok());
    // Without one the question is still asked.
    again.protect(None).unwrap();
    assert!(again.save_bytes(SaveMode::Compact).is_err());
}

#[test]
fn changes_are_in_the_locked_file_and_the_window_still_shows_them() {
    let mut edit = EditSession::open(sample("en"), Limits::attachment()).unwrap();
    edit.protect(Some(
        Protection::new(&word(2), "", Allowed::default()).unwrap(),
    ))
    .unwrap();
    edit.rotate_pages(&[0], 90).unwrap();
    let shown = edit.live_document().unwrap();
    let (x, y, w, h) = (40., 40., 20., 20.);
    let quad = shown.display_quad(0, Rect { x, y, w, h }).unwrap();
    let note = NewMark {
        kind: MarkKind::Note,
        quads: vec![quad],
        color: [255, 226, 102],
        text: "ملاحظة".into(),
        author: String::new(),
        date: String::new(),
    };
    edit.add_mark(0, note).unwrap();
    assert_eq!(
        edit.live_document().unwrap().page_count(),
        edit.page_count()
    );
    let saved = edit
        .save_bytes_with_options(SaveOptions::default())
        .unwrap();
    let doc = open(&saved, Some(&word(2))).unwrap();
    let again = EditSession::from_document(doc.into(), saved);
    assert_eq!(again.page_summaries()[0].rotation, 90);
    assert!(again.marks().0.iter().any(|m| m.kind == MarkKind::Note));
}

#[test]
fn a_password_typed_in_two_parts_is_the_same() {
    let mut edit = EditSession::open(sample("en"), Limits::attachment()).unwrap();
    let whole = "\u{E9}".repeat(3);
    let parts = "e\u{301}".repeat(3);
    let lock = Protection::new(&parts, "", Allowed::default()).unwrap();
    edit.protect(Some(lock)).unwrap();
    let saved = edit.save_bytes(SaveMode::Compact).unwrap();
    assert!(open(&saved, Some(&whole)).is_ok());
    assert!(open(&saved, Some(&parts)).is_ok());
}
