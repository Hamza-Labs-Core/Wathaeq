// SPDX-License-Identifier: MPL-2.0
//! Copies of unsaved changes: everything is in them, and what was locked stays locked.
use wathaeq_core::{
    Allowed, Document, EditSession, Error, Limits, MarkKind, NewMark, Protection, Rect, SaveMode,
};

fn sample() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../docs/samples/agreement-ar.pdf"
    );
    std::fs::read(path).unwrap()
}

/// Something to type, different for each `n`.
fn word(n: u32) -> String {
    (0..8)
        .map(|i| char::from_u32(0x0628 + (n + i) % 16).unwrap())
        .collect()
}

fn session(bytes: Vec<u8>, word: Option<&str>) -> EditSession {
    let doc = Document::open_with(bytes.clone(), word, Limits::attachment()).unwrap();
    EditSession::try_from_document(doc.into(), bytes).unwrap()
}

fn mark(edit: &mut EditSession) {
    let rect = Rect {
        x: 50.0,
        y: 50.0,
        w: 150.0,
        h: 20.0,
    };
    let mark = NewMark {
        kind: MarkKind::Highlight,
        quads: vec![edit.base_document().display_quad(0, rect).unwrap()],
        color: [255, 220, 0],
        text: String::new(),
        author: String::new(),
        date: String::new(),
    };
    edit.add_mark(0, mark).unwrap();
}

/// The sample with this password for opening and these limits.
fn locked(open: &str, owner: &str, allowed: Allowed) -> Vec<u8> {
    let mut edit = session(sample(), None);
    edit.protect(Some(Protection::new(open, owner, allowed).unwrap()))
        .unwrap();
    edit.save_bytes(SaveMode::Compact).unwrap()
}

#[test]
fn a_copy_holds_the_changes_and_comes_back_unsaved() {
    let bytes = sample();
    let mut edit = session(bytes.clone(), None);
    mark(&mut edit);
    edit.rotate_pages(&[0], 90).unwrap();
    let snapshot = edit.snapshot();
    // What happens after it does not reach it.
    edit.undo();
    edit.undo();
    let copy = std::thread::spawn(move || snapshot.recovery_bytes(None).unwrap());
    let copy = copy.join().unwrap();
    assert!(copy.starts_with(&bytes), "the original stays as it was");

    let mut back = session(copy.clone(), None);
    assert!(!back.is_dirty() && !back.can_undo());
    back.mark_unsaved();
    assert!(back.is_dirty());
    assert_eq!(back.marks().0.len(), 1);
    assert_eq!(back.page_summaries()[0].rotation, 90);
    assert_eq!(back.save_bytes(SaveMode::Incremental).unwrap(), copy);
    back.mark_saved();
    assert!(!back.is_dirty());
}

#[test]
fn a_copy_of_a_locked_file_opens_with_the_same_password_only() {
    let bytes = locked(&word(1), &word(5), Allowed::default());
    let mut edit = session(bytes, Some(&word(1)));
    mark(&mut edit);
    assert!(edit.recovery_bytes(None).is_err());
    let lock = EditSession::lock_of(edit.base_document(), &word(1)).unwrap();
    let copy = edit.snapshot().recovery_bytes(Some(&lock)).unwrap();
    for wrong in [None, Some(word(5))] {
        let opened = Document::open_with(copy.clone(), wrong.as_deref(), Limits::attachment());
        assert!(matches!(opened, Err(Error::PasswordRequired)));
    }
    assert_eq!(session(copy, Some(&word(1))).marks().0.len(), 1);

    // Another password was chosen for the saved file: that one then.
    edit.protect(Some(
        Protection::new(&word(7), "", Allowed::default()).unwrap(),
    ))
    .unwrap();
    let copy = edit.snapshot().recovery_bytes(Some(&lock)).unwrap();
    assert!(Document::open_with(copy, Some(&word(7)), Limits::attachment()).is_ok());
}

#[test]
fn a_copy_never_allows_more_than_the_file() {
    let allowed = Allowed {
        print: false,
        copy: false,
        ..Allowed::default()
    };
    let mut edit = session(locked("", &word(5), allowed), None);
    mark(&mut edit);
    let lock = EditSession::lock_of(edit.base_document(), "").unwrap();
    assert!(!lock.asks_to_open());
    assert_eq!(lock.allowed(), allowed);
    let back = session(edit.recovery_bytes(Some(&lock)).unwrap(), None);
    assert!(!back.can_protect() && back.requires_decrypt_consent());
    assert!(EditSession::lock_of(session(sample(), None).base_document(), "").is_none());
}

#[test]
fn pages_of_another_locked_file_are_not_kept_openly() {
    let other = locked(&word(2), "", Allowed::default());
    let other = Document::open_with(other, Some(&word(2)), Limits::attachment()).unwrap();
    let other = std::sync::Arc::new(other);
    let mut open = session(sample(), None);
    open.insert_from_document(1, other.clone(), None).unwrap();
    assert!(open.recovery_bytes(None).is_err());

    let mut edit = session(
        locked(&word(1), "", Allowed::default()),
        Some(&word(1)),
    );
    edit.insert_from_document(1, other, None).unwrap();
    let lock = EditSession::lock_of(edit.base_document(), &word(1)).unwrap();
    assert!(edit.recovery_bytes(Some(&lock)).is_err());
    // Taken out again, nothing speaks against it.
    edit.undo();
    assert!(edit.recovery_bytes(Some(&lock)).is_ok());
}
