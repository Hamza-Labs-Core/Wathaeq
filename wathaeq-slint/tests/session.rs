// SPDX-License-Identifier: MPL-2.0
//! Session tests for `wathaeq-slint` (raster cache, search, selection, link classification, security cues).

use pdf_writer::{Content, Finish, Name, Pdf, Rect as WriterRect, Ref, Str};
use wathaeq_core::Limits;
use wathaeq_slint::{ActivatedTarget, Session};

fn sample_pdf_with_link() -> Vec<u8> {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages = Ref::new(2);
    let page = Ref::new(3);
    let content = Ref::new(4);
    let font = Ref::new(5);
    let uri_annot = Ref::new(6);
    let bad_annot = Ref::new(7);

    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    {
        let mut p = pdf.page(page);
        p.media_box(WriterRect::new(0.0, 0.0, 400.0, 300.0));
        p.parent(pages);
        p.contents(content);
        p.annotations([uri_annot, bad_annot]);
        p.resources().fonts().pair(Name(b"F1"), font);
    }

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    c.next_line(30.0, 250.0);
    c.show(Str(b"Wathaeq Viewer Specification"));
    c.end_text();
    pdf.stream(content, &c.finish());

    {
        let mut a = pdf.indirect(uri_annot).dict();
        a.pair(Name(b"Subtype"), Name(b"Link"));
        a.insert(Name(b"Rect")).array().items([20.0, 200.0, 180.0, 230.0]);
        let mut act = a.insert(Name(b"A")).dict();
        act.pair(Name(b"S"), Name(b"URI"));
        act.pair(Name(b"URI"), Str(b"https://hamzalabs.dev/wathaeq"));
    }
    {
        let mut a = pdf.indirect(bad_annot).dict();
        a.pair(Name(b"Subtype"), Name(b"Link"));
        a.insert(Name(b"Rect")).array().items([20.0, 100.0, 180.0, 130.0]);
        let mut act = a.insert(Name(b"A")).dict();
        act.pair(Name(b"S"), Name(b"URI"));
        act.pair(Name(b"URI"), Str(b"javascript:alert(1)"));
    }

    pdf.finish()
}

#[test]
fn session_search_highlights_rotation_and_link_safety() {
    let mut session = Session::open_with_limits(
        sample_pdf_with_link(),
        Limits::attachment(),
        "spec.pdf".to_string(),
    )
    .expect("session opens");

    assert_eq!(session.title(), "spec.pdf");
    assert_eq!(session.page_metrics().len(), 1);
    assert_eq!(session.page_metrics()[0].w, 400.0);
    assert_eq!(session.page_metrics()[0].h, 300.0);

    // Search
    let (page, _y, status) = session.find("specification", false, false);
    assert_eq!(page, 0);
    assert_eq!(status, "Match 1 of 1");
    let boxes = session.highlights_for_page(0);
    assert!(!boxes.is_empty());
    assert!(boxes.iter().any(|b| b.active));

    // Safe link activates; javascript: link is blocked silently
    // PDF y=200..230 on 300pt page maps to rendered top-left y=70..100.
    assert_eq!(
        session.activate(0, 50.0, 85.0),
        Some(ActivatedTarget::ExternalUri(
            "https://hamzalabs.dev/wathaeq".to_string()
        ))
    );
    // PDF y=100..130 maps to rendered y=170..200.
    assert_eq!(session.activate(0, 50.0, 185.0), None);

    // Rotation swaps metrics
    session.set_rotation(90);
    assert_eq!(session.page_metrics()[0].w, 300.0);
    assert_eq!(session.page_metrics()[0].h, 400.0);

    // Security cue reflects clean document
    let (alert, label, _summary) = session.security_display(false);
    assert!(!alert);
    assert!(label.contains("Protected"));
}
