// SPDX-License-Identifier: MPL-2.0
use pdf_writer::{Pdf, Rect, Ref};
use wathaeq_core::{Document, EditSession, Limits, MarkKind, NewMark, SaveMode, SignPicture};
use wathaeq_render::{render_checked, RenderOptions};

#[test]
fn comments_and_signature_match_pixel_for_pixel() {
    let mut pdf = Pdf::new();
    let [root, pages, page] = [1, 2, 3].map(Ref::new);
    pdf.catalog(root).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    pdf.page(page)
        .parent(pages)
        .media_box(Rect::new(0., 0., 300., 300.));
    let limits = Limits::standalone();
    let mut edit = EditSession::open(pdf.finish(), limits).unwrap();
    edit.add_mark(
        0,
        NewMark {
            kind: MarkKind::Highlight,
            quads: vec![[20., 80., 120., 80., 20., 60., 120., 60.]],
            color: [255, 200, 0],
            text: "comment".into(),
            author: String::new(),
            date: String::new(),
        },
    )
    .unwrap();
    edit.add_signature(
        0,
        [30., 200., 130., 200., 30., 150., 130., 150.],
        SignPicture::Drawn {
            strokes: vec![vec![(0., 0.), (50., 25.), (100., 0.)]],
            width: 3.,
            ink: [0, 0, 180],
        }
        .into(),
        "",
        "",
    )
    .unwrap();
    let before = edit.save_bytes(SaveMode::Compact).unwrap();
    let after = edit.flattened(false, &false.into(), &mut |_| {}).unwrap();
    assert!(EditSession::open(after.clone(), limits)
        .unwrap()
        .marks()
        .0
        .is_empty());
    let draw = |bytes| {
        let doc = Document::open(bytes, limits).unwrap();
        let image = render_checked(&doc, 0, 2., RenderOptions::default(), &false.into()).unwrap();
        assert!(!image.partial);
        image.rgba
    };
    let old = draw(before);
    assert!(old
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[0] > 200 && p[2] < 50));
    assert!(old
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[0] < 50 && p[2] > 100));
    assert!(old == draw(after));
}

#[test]
fn selected_widget_state_keeps_its_position_over_transformed_content() {
    use wathaeq_core::{PdfBuilder, PdfVal as V};
    let mut b = PdfBuilder::new();
    let limits = Limits::standalone();
    let mut widget = V::Dict(vec![]);
    widget.dict_set(b"Type", V::name(b"Annot"));
    widget.dict_set(b"Subtype", V::name(b"Widget"));
    widget.dict_set(b"FT", V::name(b"Btn"));
    widget.dict_set(b"T", V::text_str("Accept"));
    widget.dict_set(b"Rect", V::rect(50., 30., 70., 50.));
    widget.dict_set(b"AS", V::name(b"Yes"));
    widget.dict_set(b"V", V::name(b"Yes"));
    let mut states = V::Dict(vec![]);
    for (state, color) in [("Yes", "0 1 0"), ("Off", "1 0 0")] {
        let id = b.add_object(V::Stream {
            dict: vec![
                (b"Type".to_vec(), V::name(b"XObject")),
                (b"Subtype".to_vec(), V::name(b"Form")),
                (b"BBox".to_vec(), V::rect(0., 0., 10., 10.)),
                (b"Resources".to_vec(), V::Dict(vec![])),
            ],
            data: format!("{color} rg 0 0 10 10 re f").into_bytes(),
        });
        states.dict_set(state.as_bytes(), V::obj_ref(id));
    }
    widget.dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), states)]));
    let fields = V::Array(vec![V::obj_ref(b.add_object(widget))]);
    let content = b.add_object(V::Stream {
        dict: vec![],
        data: b"1 0 0 1 40 0 cm".to_vec(),
    });
    let pages = b.add_object(V::Dict(vec![]));
    let mut page = V::Dict(vec![]);
    page.dict_set(b"Type", V::name(b"Page"));
    page.dict_set(b"Parent", V::obj_ref(pages));
    page.dict_set(b"MediaBox", V::rect(0., 0., 100., 100.));
    page.dict_set(b"Contents", V::obj_ref(content));
    page.dict_set(b"Resources", V::Dict(vec![]));
    page.dict_set(b"Annots", fields.clone());
    let id = b.add_object(page);
    b.set_object(
        pages,
        V::Dict(vec![
            (b"Type".to_vec(), V::name(b"Pages")),
            (b"Count".to_vec(), V::Int(1)),
            (b"Kids".to_vec(), V::Array(vec![V::obj_ref(id)])),
        ]),
    );
    let root = b.add_object(V::Dict(vec![
        (b"Type".to_vec(), V::name(b"Catalog")),
        (b"Pages".to_vec(), V::obj_ref(pages)),
        (
            b"AcroForm".to_vec(),
            V::Dict(vec![(b"Fields".to_vec(), fields)]),
        ),
    ]));
    b.set_catalog_id(root);
    let before = b.finish_compact(limits).unwrap();
    let edit = EditSession::open(before.clone(), limits).unwrap();
    let after = edit.flattened(false, &false.into(), &mut |_| {}).unwrap();
    let draw = |bytes| {
        let doc = Document::open(bytes, limits).unwrap();
        render_checked(&doc, 0, 1., RenderOptions::default(), &false.into())
            .unwrap()
            .rgba
    };
    let old = draw(before);
    let center = (60 * 100 + 60) * 4;
    assert_eq!(&old[center..center + 4], &[0, 255, 0, 255]);
    assert!(old == draw(after));
}
