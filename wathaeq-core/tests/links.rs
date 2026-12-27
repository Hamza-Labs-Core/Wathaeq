// SPDX-License-Identifier: MPL-2.0
//! Link edits across both writers, recovery and changes in page order.
use wathaeq_core::{EditSession, Limits, LinkTarget, Rect, SaveMode};
use LinkTarget::{ExternalUri as Web, InternalPage as Page};

fn sample() -> Vec<u8> {
    let bodies = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Rotate 90 /Annots 6 0 R >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] >>",
        "[<< /Subtype /Text /Rect [1 1 10 10] /Contents (Keep) >> << /Subtype /Link /Rect [0 0 1 1] >> 7 0 R << /Subtype /Link /Rect [10 10 30 40] /Dest [4 0 R /Fit] >>]",
        "<< /Subtype /Link /Rect [1 1 9 9] /A << /S /URI /URI (https://example.org/) >> >>",
    ];
    let mut out = String::from("%PDF-1.7\n");
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in bodies.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
    }
    let start = out.len();
    let size = bodies.len() + 1;
    out += &format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

fn session() -> EditSession {
    EditSession::open(sample(), Limits::attachment()).unwrap()
}

const AREA: Rect = Rect {
    x: 40.,
    y: 50.,
    w: 100.,
    h: 20.,
};

fn check(edit: &EditSession, page: usize, expected: &[LinkTarget]) {
    let live = edit.live_document().unwrap();
    let links = live.page_links(page).unwrap();
    assert_eq!(
        links.iter().map(|l| l.target.clone()).collect::<Vec<_>>(),
        expected
    );
    for mode in [SaveMode::Compact, SaveMode::Incremental] {
        let bytes = edit.save_bytes(mode).unwrap();
        if mode == SaveMode::Incremental {
            assert!(bytes.starts_with(&sample()));
        }
        let reopened = EditSession::open(bytes, Limits::attachment()).unwrap();
        assert_eq!(reopened.base_document().page_links(page).unwrap(), links);
        assert!(reopened.marks().0.iter().any(|m| m.text == "Keep"));
    }
}

#[test]
fn retarget_remove_and_undo_among_unrelated_annotations() {
    let mut e = session();
    let before = e.live_document().unwrap().page_links(0).unwrap()[0].rect;
    e.change_link(0, 0, Page(2)).unwrap();
    check(&e, 0, &[Page(2), Page(1)]);
    assert_eq!(
        e.live_document().unwrap().page_links(0).unwrap()[0].rect,
        before
    );
    e.remove_link(0, 0).unwrap();
    check(&e, 0, &[Page(1)]);
    e.change_link(0, 0, Web(" https://EXAMPLE.org ".into()))
        .unwrap();
    check(&e, 0, &[Web("https://example.org/".into())]);
    e.undo();
    check(&e, 0, &[Page(1)]);
    e.redo();
    check(&e, 0, &[Web("https://example.org/".into())]);
}

#[test]
fn both_ends_follow_their_pages_through_recovery() {
    let mut e = session();
    e.add_link(0, AREA, Page(2)).unwrap();
    assert_eq!(
        e.live_document().unwrap().page_links(0).unwrap()[2].rect,
        AREA
    );
    e.move_pages(&[2], 0).unwrap();
    let bytes = e.recovery_bytes(None).unwrap();
    let mut e = EditSession::from_recovery(&bytes, None, Limits::attachment()).unwrap();
    check(
        &e,
        1,
        &[Web("https://example.org/".into()), Page(2), Page(0)],
    );
    e.delete_pages(&[0]).unwrap();
    check(&e, 0, &[Web("https://example.org/".into()), Page(1)]);
}

#[test]
fn invalid_edits_are_atomic() {
    let mut e = session();
    let rev = e.revision();
    for address in [
        "javascript:alert(1)",
        "file:///secret",
        "data:,x",
        "bad",
        "https://example.org/a;b",
    ] {
        assert!(e.add_link(0, AREA, Web(address.into())).is_err());
        assert!(e.change_link(0, 0, Web(address.into())).is_err());
    }
    assert!(e.add_link(0, AREA, Page(3)).is_err());
    assert!(e
        .add_link(
            0,
            Rect {
                w: f32::NAN,
                ..AREA
            },
            Page(1)
        )
        .is_err());
    assert!(e.remove_link(0, 2).is_err());
    assert_eq!(e.revision(), rev);
}

#[test]
fn several_areas_are_one_undo_step_and_deleted_targets_do_not_shift_edits() {
    let mut e = session();
    e.add_links(1, &[AREA, Rect { y: 100., ..AREA }], Page(2))
        .unwrap();
    assert_eq!(e.live_document().unwrap().page_links(1).unwrap().len(), 2);
    e.undo();
    assert!(e.live_document().unwrap().page_links(1).unwrap().is_empty());
    e.redo();
    e.change_link(1, 1, Page(0)).unwrap();
    e.delete_pages(&[2]).unwrap();
    let link = e.live_document().unwrap().page_links(1).unwrap()[0].clone();
    assert_eq!(link.rect.y, 100.);
    e.remove_link(1, 0).unwrap();
    assert!(e.live_document().unwrap().page_links(1).unwrap().is_empty());
}
