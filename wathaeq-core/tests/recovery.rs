// SPDX-License-Identifier: MPL-2.0
//! Copies of unsaved changes: everything is in them, and what was locked stays locked.
use std::sync::Arc;
use wathaeq_core::marks::{
    exchange::{export_session, import},
    Drawing,
};
use wathaeq_core::{
    encode_png, Allowed, BatesConfig, CropSpec, Document, EditSession, Error, HeaderFooterConfig,
    Limits, MarkKind, NewMark, OverlayLayer, PageLabelRange, PageLabelStyle, PageSize,
    PendingMarks, Protection, Rect, RedactArea, SaveMode, SaveOptions, SignPicture,
    WatermarkConfig, WatermarkContent,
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

/// No password.
fn none() -> String {
    String::new()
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

fn back(copy: &[u8], word: Option<&str>) -> Result<EditSession, Error> {
    EditSession::from_recovery(copy, word, Limits::attachment())
}

fn watermark(content: WatermarkContent) -> OverlayLayer {
    OverlayLayer::Watermark(WatermarkConfig {
        content,
        pages: Some(vec![0]),
        ..WatermarkConfig::default()
    })
}

#[test]
fn a_copy_holds_every_kind_of_change_and_comes_back_unsaved() {
    let mut edit = session(sample(), None);
    let before = edit.marks().0.len();
    mark(&mut edit);
    let quad = [50.0, 100.0, 150.0, 100.0, 50.0, 60.0, 150.0, 60.0];
    let drawn = SignPicture::Drawn {
        strokes: vec![vec![(0.0, 0.1), (30.0, 20.0), (60.5, 3.0)]],
        width: 2.5,
        ink: [0, 0, 90],
    };
    edit.add_signature(0, quad, Arc::new(drawn), "", "")
        .unwrap();
    let old = edit.marks().0[0].id;
    edit.delete_mark(old).unwrap();
    let png = encode_png(2, 1, &[255, 0, 0, 255, 0, 0, 0, 0]).unwrap();
    // An image and a file that are taken out again.
    edit.insert_image_page(0, &png, PageSize::A4, 10.0).unwrap();
    let other = Document::open(sample(), Limits::attachment()).unwrap();
    edit.insert_from_document(0, Arc::new(other), None).unwrap();
    edit.delete_pages(&[0, 1]).unwrap();
    // And those that stay.
    edit.insert_blank_pages(1, 1, PageSize::Custom(300.5, 200.25))
        .unwrap();
    edit.insert_image_page(2, &png, PageSize::A4, 10.0).unwrap();
    let other = Document::open(sample(), Limits::attachment()).unwrap();
    edit.insert_from_document(3, Arc::new(other), None).unwrap();
    edit.rotate_pages(&[0, 3], 90).unwrap();
    let margins = CropSpec::Margins {
        left: 10.1,
        top: 20.0,
        right: 0.0,
        bottom: 5.0,
    };
    edit.crop_pages(&[0], margins).unwrap();
    edit.set_page_labels(vec![PageLabelRange::new(
        1,
        PageLabelStyle::ArabicIndic,
        "ملحق-",
        3,
    )])
    .unwrap();
    edit.add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
        header_center: "Draft".into(),
        date_ymd: Some((2026, 12, 23)),
        ..HeaderFooterConfig::default()
    }))
    .unwrap();
    edit.add_overlay(OverlayLayer::Bates(BatesConfig::default()))
        .unwrap();
    edit.add_overlay(watermark(WatermarkContent::Image { bytes: png }))
        .unwrap();

    edit.add_bookmark(None, "ملحق", 1, Some((20.0, 90.5)))
        .unwrap();

    let snapshot = edit.snapshot();
    let saved = edit.save_bytes(SaveMode::Compact).unwrap();
    // What happens after it does not reach it.
    edit.undo();
    let copy = std::thread::spawn(move || snapshot.recovery_bytes(None).unwrap());
    let copy = copy.join().unwrap();

    let mut new = back(&copy, None).unwrap();
    assert!(new.is_dirty() && !new.can_undo());
    assert_eq!(new.page_count(), edit.page_count());
    assert!(new.marks().0.len() > before);
    assert_eq!(new.overlays().len(), 3);
    assert!(new.save_bytes(SaveMode::Compact).unwrap() == saved);
    // Work goes on from there.
    mark(&mut new);
    assert!(new.undo() && new.is_dirty());
    assert!(new.save_bytes(SaveMode::Compact).unwrap() == saved);
    new.mark_saved();
    assert!(!new.is_dirty());
}

#[test]
fn there_is_a_copy_also_when_saving_is_refused() {
    let mut edit = session(sample(), None);
    mark(&mut edit);
    let marks = edit.marks().0.len();
    let broken = WatermarkContent::PdfPage {
        bytes: b"not a PDF".to_vec(),
        page_index: 0,
    };
    edit.add_overlay(watermark(broken)).unwrap();
    assert!(edit.save_bytes(SaveMode::Incremental).is_err());
    assert!(edit.save_bytes(SaveMode::Compact).is_err());

    let mut new = back(&edit.recovery_bytes(None).unwrap(), None).unwrap();
    assert_eq!(new.overlays(), edit.overlays());
    assert_eq!(new.marks().0.len(), marks);
    // Without what stands in the way, it can be saved.
    new.remove_overlays(false).unwrap();
    assert!(new.save_bytes(SaveMode::Incremental).is_ok());
}

/// What 0.1.36 kept of a file with two pages: another file was merged in, a page was turned,
/// numbers and labels were added, and a line was highlighted.
const FROM_0_1_36: &[u8] = include_bytes!("data/recovery-1.unsaved");
/// The same changes as 0.1.38 keeps them. It was made out of the older copy by hand, with the
/// place for changed titles, which is empty.
const FROM_0_1_38: &[u8] = include_bytes!("data/recovery-2.unsaved");

/// Version 2 with an empty typed-text option after the mark artwork.
const BEFORE_LINKS: &[u8] = include_bytes!("data/recovery-3.unsaved");

/// An update must not cost anyone the changes that an older version kept.
#[test]
fn copies_of_older_versions_come_back() {
    for copy in [FROM_0_1_36, FROM_0_1_38, BEFORE_LINKS] {
        comes_back(copy);
    }
}

fn comes_back(copy: &[u8]) {
    let mut new = back(copy, None).unwrap();
    assert!(new.is_dirty() && !new.can_undo());
    assert_eq!((new.page_count(), new.overlays().len()), (3, 1));
    assert_eq!(new.marks().0.len(), 1);
    let labels = new.page_labels();
    assert_eq!((labels.len(), labels[0].prefix.as_str()), (1, "p-"));
    let outline = |bytes: Vec<u8>| -> Vec<String> {
        let doc = Document::open(bytes, Limits::attachment()).unwrap();
        let titles = doc.outline().iter();
        titles.map(|o| o.title.clone()).collect()
    };
    let saved = new.save_bytes(SaveMode::Compact).unwrap();
    assert_eq!(outline(saved), ["Second", "ملحق"]);
    // The titles can be changed from here on, and the new copy holds that too.
    new.rename_bookmark(0, "Two").unwrap();
    let copy = new.recovery_bytes(None).unwrap();
    let saved = back(&copy, None).unwrap().save_bytes(SaveMode::Compact);
    assert_eq!(outline(saved.unwrap()), ["Two", "ملحق"]);
}

/// Two places marked at once and one more, and what the window knows about them.
fn marks() -> PendingMarks {
    let area = |page, x| RedactArea {
        page,
        rect: Rect {
            x,
            y: 20.5,
            w: 60.0,
            h: 12.25,
        },
    };
    PendingMarks {
        areas: vec![area(0, 10.0), area(0, 30.0), area(0, 90.0)],
        steps: vec![2, 1],
        lost: vec![(2, 3)],
        looked: true,
        divided: vec![1],
        unchecked: vec![2, 3],
    }
}

/// Nothing is blacked out yet, so they are not in the document, only beside it.
#[test]
fn marks_to_black_out_come_back_beside_the_changes() {
    let mut edit = session(sample(), None);
    mark(&mut edit);
    let mut copy = edit.snapshot();
    copy.set_pending_marks(marks());
    let bytes = copy.recovery_bytes(None).unwrap();
    let mut new = back(&bytes, None).unwrap();
    assert!(new.is_dirty());
    assert_eq!(new.take_pending_marks(), marks());
    assert_eq!(new.take_pending_marks(), PendingMarks::default());
    let saved = |edit: &EditSession| edit.save_bytes(SaveMode::Compact).unwrap();
    assert!(saved(&new) == saved(&edit) && saved(&copy) == saved(&edit));
    // A later copy has only what it is given.
    assert_eq!(
        edit.snapshot().take_pending_marks(),
        PendingMarks::default()
    );
}

/// Whoever only marked something changed nothing, and must not be told to save.
#[test]
fn a_copy_with_marks_alone_is_no_changed_document() {
    let mut edit = session(sample(), None);
    edit.set_pending_marks(marks());
    assert!(!edit.is_dirty());
    let mut new = back(&edit.recovery_bytes(None).unwrap(), None).unwrap();
    assert!(!new.is_dirty() && !new.can_undo());
    assert_eq!(new.take_pending_marks(), marks());
    // Work goes on from there.
    mark(&mut new);
    assert!(new.is_dirty() && new.undo() && !new.is_dirty());

    // What was changed and saved is not in the file that was opened, so it comes back changed.
    let mut edit = session(sample(), None);
    mark(&mut edit);
    edit.mark_saved();
    let mut copy = edit.snapshot();
    copy.set_pending_marks(marks());
    let new = back(&copy.recovery_bytes(None).unwrap(), None).unwrap();
    assert!(new.is_dirty());
}

/// A mark that is nowhere would make the whole copy one that cannot be read.
#[test]
fn a_mark_that_fits_no_page_costs_nothing_else() {
    let mut edit = session(sample(), None);
    let mut wrong = marks();
    wrong.areas[1].page = 1000;
    wrong.areas[2].rect.w = f32::NAN;
    edit.set_pending_marks(wrong);
    mark(&mut edit);
    let mut new = back(&edit.recovery_bytes(None).unwrap(), None).unwrap();
    let left = new.take_pending_marks();
    assert_eq!((left.areas, left.steps), (vec![marks().areas[0]], vec![1]));
    assert_eq!(new.marks().0.len(), edit.marks().0.len());
}

#[test]
fn marks_in_the_copy_of_a_locked_file_are_locked_too() {
    let bytes = locked(&word(1), &word(5), Allowed::default());
    let mut edit = session(bytes, Some(&word(1)));
    edit.set_pending_marks(marks());
    let lock = EditSession::lock_of(edit.base_document(), &word(1)).unwrap();
    let copy = edit.recovery_bytes(Some(&lock)).unwrap();
    // The place of the first mark, as it is packed.
    let mut place = 10.0f32.to_le_bytes().to_vec();
    place.extend(20.5f32.to_le_bytes());
    assert!(!copy.windows(8).any(|w| w == place));
    assert!(matches!(back(&copy, None), Err(Error::PasswordRequired)));
    let mut new = back(&copy, Some(&word(1))).unwrap();
    assert_eq!(new.take_pending_marks(), marks());
    assert!(!new.is_dirty());
}

/// Where the number of the version, the check sum and the rest of a copy begin.
const PARTS: [usize; 3] = [16, 20, 52];
/// What version 8 added at the end of a copy without marks: five empty lists and two answers.
const ADDED: usize = 5 * 8 + 2;

/// Version 9 added the name of a comment, at the end of it. The one that [`mark`] makes has
/// none: a single zero among those for all that it lacks, which come after its colour.
fn without_name(mut copy: Vec<u8>) -> Vec<u8> {
    let color = [[255u8, 220, 0].as_slice(), &[0; 32]].concat();
    let at = copy.windows(color.len()).rposition(|w| w == color).unwrap();
    copy.remove(at + 3);
    copy
}

/// It also added where the strokes of a drawing begin, and whether its path is closed. This one
/// has a single open stroke: no starts, and a zero. The place is known by its style.
fn without_strokes(copy: &mut Vec<u8>, drawing: &Drawing) {
    let mut style = drawing.width.to_le_bytes().to_vec();
    style.extend(drawing.opacity.to_le_bytes());
    match drawing.fill {
        Some(color) => style.extend([1, color[0], color[1], color[2]]),
        None => style.push(0),
    }
    // After the starts and the answer come five things that the mark lacks, the last its name.
    let end = style.len();
    style.extend([0; 8 + 1 + 5]);
    let mut places = copy.windows(style.len()).enumerate();
    let (at, _) = places.find(|(_, w)| **w == style[..]).unwrap();
    assert!(!places.any(|(_, w)| *w == style[..]));
    copy.drain(at + end..at + end + 8 + 1 + 1);
}

/// A copy as version 8 made it.
fn from_version_8(edit: &EditSession, drawings: &[Drawing]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut copy = without_name(edit.recovery_bytes(None).unwrap());
    for drawing in drawings {
        without_strokes(&mut copy, drawing);
    }
    let [number, sum, body] = PARTS;
    copy[number..sum].copy_from_slice(&8u32.to_le_bytes());
    let new = Sha256::new()
        .chain_update(8u32.to_le_bytes())
        .chain_update(&copy[body..])
        .finalize();
    copy[sum..body].copy_from_slice(&new);
    copy
}

#[test]
fn a_copy_from_before_the_names_of_comments_comes_back() {
    let mut edit = session(sample(), None);
    mark(&mut edit);
    let pen = Drawing {
        points: vec![[60.0, 300.0], [90.0, 340.5], [120.0, 310.0]],
        width: 2.25,
        opacity: 0.625,
        fill: None,
    };
    let frame = Drawing {
        points: vec![[200.0, 300.0], [260.0, 350.0]],
        width: 3.5,
        opacity: 0.375,
        fill: Some([30, 200, 255]),
    };
    for (kind, drawing) in [(MarkKind::Ink, &pen), (MarkKind::Rectangle, &frame)] {
        edit.add_drawing(0, drawn(kind), drawing.clone()).unwrap();
    }
    let old = from_version_8(&edit, &[pen, frame]);
    assert_eq!(edit.recovery_bytes(None).unwrap().len() - old.len(), 21);
    let new = back(&old, None).unwrap();
    assert!(new.is_dirty());
    assert_eq!(new.marks(), edit.marks());
    let text = same_file(&new, &edit);
    assert_eq!(text.matches("<gesture>").count(), 1, "{text}");
    assert!(
        text.contains("<square") && !text.contains("<poly"),
        "{text}"
    );
    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let saved = session(new.save_bytes(mode).unwrap(), None);
        assert_eq!(saved.marks().0.len(), edit.marks().0.len());
    }
    // From here on it is kept as it is now.
    let again = back(&new.recovery_bytes(None).unwrap(), None).unwrap();
    assert_eq!(again.marks(), edit.marks());
}

fn drawn(kind: MarkKind) -> NewMark {
    NewMark {
        kind,
        quads: Vec::new(),
        color: [10, 20, 30],
        text: String::new(),
        author: String::new(),
        date: String::new(),
    }
}

/// The comments of both as they are exported, which has to be the same.
fn same_file(a: &EditSession, b: &EditSession) -> String {
    let [a, b] = [a, b].map(|edit| {
        let file = export_session(edit, &edit.marks().0, false).unwrap();
        String::from_utf8(file.bytes).unwrap()
    });
    assert_eq!(a, b);
    a
}

#[test]
fn names_strokes_and_polygons_come_back() {
    let mut edit = session(sample(), None);
    let xfdf = br##"<xfdf><annots><ink page="0" rect="0,0,9,9" name="mine"><inklist><gesture>1,1;5,5</gesture><gesture>6,6;8,8</gesture></inklist></ink><polygon page="0" rect="0,0,99,99" name="closed" interior-color="#10FF20"><vertices>50,50;90,50;70,90</vertices></polygon><polyline page="0" rect="0,0,99,99" name="open"><vertices>20,50;40,50;30,90</vertices></polyline><text page="0" rect="20,20,40,40" name="note"><contents>One</contents></text><text name="reply" inreplyto="note"><contents>Two</contents></text></annots></xfdf>"##;
    assert_eq!(import(&mut edit, xfdf).unwrap(), 5);
    let new = back(&edit.recovery_bytes(None).unwrap(), None).unwrap();
    assert_eq!(new.marks(), edit.marks());
    let text = same_file(&new, &edit);
    for name in ["mine", "closed", "open", "note", "reply"] {
        assert!(text.contains(&format!(r#" name="{name}""#)), "{text}");
    }
    assert_eq!(text.matches("<polygon").count(), 1, "{text}");
    assert_eq!(text.matches("<polyline").count(), 1, "{text}");
    assert_eq!(text.matches("<gesture>").count(), 2, "{text}");

    // One that came without a name still has none, and is known when it gets one.
    let xfdf = r#"<xfdf><annots><text page="0" rect="20,20,40,40" name="note"><contents>One</contents></text></annots></xfdf>"#;
    let plain = xfdf.replace(r#" name="note""#, "");
    let mut edit = session(sample(), None);
    assert_eq!(import(&mut edit, plain.as_bytes()).unwrap(), 1);
    let mut new = back(&edit.recovery_bytes(None).unwrap(), None).unwrap();
    assert_eq!(import(&mut new, xfdf.as_bytes()).unwrap(), 0);
}

/// A copy as version 7 made it, which had no marks and did not check its number.
fn from_version_7(edit: &EditSession) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut copy = without_name(edit.recovery_bytes(None).unwrap());
    let end = copy.len() - ADDED;
    assert!(copy[end..].iter().all(|byte| *byte == 0));
    copy.truncate(end);
    let [number, sum, body] = PARTS;
    copy[number..sum].copy_from_slice(&7u32.to_le_bytes());
    let new = Sha256::digest(&copy[body..]);
    copy[sum..body].copy_from_slice(&new);
    copy
}

#[test]
fn a_copy_from_before_the_marks_comes_back() {
    let mut edit = session(sample(), None);
    mark(&mut edit);
    let old = from_version_7(&edit);
    let mut new = back(&old, None).unwrap();
    assert!(new.is_dirty());
    assert_eq!(new.marks().0.len(), edit.marks().0.len());
    assert_eq!(new.take_pending_marks(), PendingMarks::default());

    // Another number would have the rest read in another way, so it is checked from now on.
    let mut copy = edit.recovery_bytes(None).unwrap();
    copy[PARTS[0]..PARTS[1]].copy_from_slice(&7u32.to_le_bytes());
    assert!(matches!(back(&copy, None), Err(Error::InvalidPdf(_))));
    let mut old = old;
    old[PARTS[0]..PARTS[1]].copy_from_slice(&8u32.to_le_bytes());
    assert!(matches!(back(&old, None), Err(Error::InvalidPdf(_))));
}

#[test]
fn a_copy_of_a_newer_version_is_known_by_its_beginning() {
    let mut edit = session(sample(), None);
    mark(&mut edit);
    let mut copy = edit.recovery_bytes(None).unwrap();
    assert!(!EditSession::is_newer_recovery(&copy));
    assert!(!EditSession::is_newer_recovery(FROM_0_1_36));
    assert!(!EditSession::is_newer_recovery(FROM_0_1_38));
    copy[16..20].copy_from_slice(&50u32.to_le_bytes());
    assert!(EditSession::is_newer_recovery(&copy[..64]));
    assert!(!EditSession::is_newer_recovery(&copy[..18]));
    assert!(matches!(back(&copy, None), Err(Error::NewerVersion)));
    // No version can have these: they are damaged.
    for version in [0, 1000, u32::MAX] {
        copy[16..20].copy_from_slice(&version.to_le_bytes());
        assert!(!EditSession::is_newer_recovery(&copy), "{version}");
        assert!(matches!(back(&copy, None), Err(Error::InvalidPdf(_))));
    }
}

#[test]
fn a_damaged_copy_is_refused() {
    let mut edit = session(sample(), None);
    mark(&mut edit);
    let copy = edit.recovery_bytes(None).unwrap();
    for at in [0, 17, 30, 60, copy.len() / 2, copy.len() - 1] {
        let mut wrong = copy.clone();
        wrong[at] ^= 1;
        assert!(
            matches!(back(&wrong, None), Err(Error::InvalidPdf(_))),
            "{at}"
        );
        assert!(back(&copy[..at], None).is_err(), "{at}");
    }
    assert!(back(&sample(), None).is_err());
}

#[test]
fn a_copy_of_a_locked_file_opens_with_the_same_password_only() {
    let bytes = locked(&word(1), &word(5), Allowed::default());
    let mut edit = session(bytes.clone(), Some(&word(1)));
    edit.rotate_pages(&[0], 90).unwrap();
    assert!(edit.recovery_bytes(None).is_err());
    let lock = EditSession::lock_of(edit.base_document(), &word(1)).unwrap();
    let copy = edit.snapshot().recovery_bytes(Some(&lock)).unwrap();
    for wrong in [None, Some(word(5))] {
        let opened = back(&copy, wrong.as_deref());
        assert!(matches!(opened, Err(Error::PasswordRequired)));
    }
    // Nothing of what is inside can be read, not even the file it is about.
    assert!(!copy.windows(32).any(|w| w == &bytes[..32]));
    let new = back(&copy, Some(&word(1))).unwrap();
    assert_eq!(new.page_summaries()[0].rotation, 90);

    // Another password was chosen for the saved file. The file still has the old one.
    edit.protect(Some(
        Protection::new(&word(7), &none(), Allowed::default()).unwrap(),
    ))
    .unwrap();
    let copy = edit.snapshot().recovery_bytes(Some(&lock)).unwrap();
    assert!(back(&copy, Some(&word(7))).is_err());
    let new = back(&copy, Some(&word(1))).unwrap();
    assert!(new.protection() == edit.protection());
}

#[test]
fn passwords_chosen_for_the_saved_file_are_not_forgotten() {
    let mut edit = session(sample(), None);
    let chosen = Protection::new(&word(3), &none(), Allowed::default()).unwrap();
    edit.protect(Some(chosen)).unwrap();
    let copy = edit.recovery_bytes(None).unwrap();
    assert!(matches!(back(&copy, None), Err(Error::PasswordRequired)));
    let new = back(&copy, Some(&word(3))).unwrap();
    let saved = new.save_bytes(SaveMode::Compact).unwrap();
    let opened = Document::open(saved.clone(), Limits::attachment());
    assert!(matches!(opened, Err(Error::PasswordRequired)));
    assert!(Document::open_with(saved, Some(&word(3)), Limits::attachment()).is_ok());
}

#[test]
fn a_copy_never_allows_more_than_the_file() {
    let allowed = Allowed {
        print: false,
        copy: false,
        ..Allowed::default()
    };
    let mut edit = session(locked(&none(), &word(5), allowed), None);
    edit.rotate_pages(&[0], 90).unwrap();
    let lock = EditSession::lock_of(edit.base_document(), &none()).unwrap();
    assert!(!lock.asks_to_open());
    assert_eq!(lock.allowed(), allowed);
    let new = back(&edit.recovery_bytes(Some(&lock)).unwrap(), None).unwrap();
    assert!(!new.can_protect() && new.requires_decrypt_consent());
    assert!(EditSession::lock_of(session(sample(), None).base_document(), &none()).is_none());
}

#[test]
fn pages_of_another_locked_file_stay_locked() {
    let limits = Limits::attachment();
    let asks = locked(&word(2), &none(), Allowed::default());
    let asks = Arc::new(Document::open_with(asks, Some(&word(2)), limits).unwrap());
    let mut edit = session(sample(), None);
    edit.insert_from_document(1, asks, None).unwrap();
    // Its password is not known, so nothing is kept.
    assert!(edit.recovery_bytes(None).is_err());
    edit.undo();
    assert!(edit.recovery_bytes(None).is_ok());

    // This one opens for everyone, with limits. They stay.
    let limited = Allowed {
        copy: false,
        ..Allowed::default()
    };
    let limited = Document::open(locked(&none(), &word(5), limited), limits).unwrap();
    edit.insert_from_document(1, Arc::new(limited), None)
        .unwrap();
    let new = back(&edit.recovery_bytes(None).unwrap(), None).unwrap();
    assert_eq!(new.page_count(), edit.page_count());
    assert!(!new.can_protect() && new.save_bytes(SaveMode::Compact).is_err());
    let anyway = SaveOptions {
        mode: SaveMode::Compact,
        allow_decrypt: true,
    };
    assert!(new.save_bytes_with_options(anyway).is_ok());
}
