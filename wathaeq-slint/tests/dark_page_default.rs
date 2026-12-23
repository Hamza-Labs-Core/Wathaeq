// SPDX-License-Identifier: MPL-2.0
//! The dark theme shows dark pages until the reader chooses white ones.
use maktab_kit::settings;
use maktab_kit::shared::{Choices, DarkPage, Store, Theme};
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str};
use slint::ComponentHandle;
use std::time::Duration;
use wathaeq_slint::{new_window, PageView, Session, ViewerWindow};

/// A page with a line of text over whatever `art` draws.
fn pdf(art: impl Fn(&mut Content)) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let [root, pages, page, stream, font, photo] = [1, 2, 3, 4, 5, 6].map(Ref::new);
    pdf.catalog(root).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    let mut p = pdf.page(page);
    p.parent(pages)
        .media_box(Rect::new(0., 0., 200., 200.))
        .contents(stream);
    let mut resources = p.resources();
    resources.fonts().pair(Name(b"F1"), font);
    resources.x_objects().pair(Name(b"Im1"), photo);
    resources.finish();
    p.finish();
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    let mut image = pdf.image_xobject(photo, &[200, 120, 40, 60, 90, 180]);
    image.width(2).height(1).bits_per_component(8);
    image.color_space().device_rgb();
    image.finish();
    let mut content = Content::new();
    art(&mut content);
    content
        .begin_text()
        .set_font(Name(b"F1"), 20.)
        .next_line(20., 100.);
    content.show(Str(b"Agreement")).end_text();
    pdf.stream(stream, &content.finish());
    pdf.finish()
}

fn theme(theme: Theme) {
    settings::change(Choices {
        theme: Some(theme),
        ..Choices::default()
    });
    settle();
}

/// The page follows on the next turn of the event loop.
fn settle() {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
}

fn mode(ui: &ViewerWindow) -> i32 {
    settle();
    ui.get_paper_mode()
}

fn pixels(file: &[u8], mode: i32) -> Vec<u8> {
    let mut session = Session::open(file.to_vec()).unwrap();
    session.set_reading_paper(mode);
    session
        .raster_sync(0, 1., false)
        .unwrap()
        .to_rgba8()
        .unwrap()
        .as_bytes()
        .to_vec()
}

#[test]
fn dark_theme_starts_with_dark_pages_and_keeps_a_chosen_white_page() {
    let home = std::env::temp_dir().join(format!("wathaeq-page-{}", std::process::id()));
    let store = Store::at(&home);
    settings::start_in(Some(Store::at(&home)), Choices::default());
    i_slint_backend_testing::init_no_event_loop();

    // Nothing chosen: Graphite in the dark theme, the original page in the light one.
    let ui = new_window().unwrap();
    theme(Theme::Dark);
    assert_eq!(mode(&ui), 1);
    theme(Theme::Light);
    assert_eq!(mode(&ui), 0);
    let kept = store.read().unwrap();
    assert_eq!((kept.dark_page, kept.dark_pages), (None, None));

    // The button and its shortcut flip to white, for every window and every Maktab app.
    theme(Theme::Dark);
    ui.global::<PageView>().invoke_choose(0);
    assert_eq!(mode(&ui), 0);
    assert_eq!(mode(&new_window().unwrap()), 0);
    assert_eq!(store.read().unwrap().dark_pages, Some(false));
    // So is another dark page.
    ui.global::<PageView>().invoke_choose(2);
    assert_eq!(mode(&new_window().unwrap()), 2);
    // White pages that another app chose are followed, here and in a new window.
    store
        .change(&Choices {
            dark_pages: Some(false),
            ..Choices::default()
        })
        .unwrap();
    settings::refresh();
    assert_eq!(mode(&ui), 0);
    assert_eq!(mode(&new_window().unwrap()), 0);
    assert_eq!(store.read().unwrap().dark_page, DarkPage::from_number(2));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn dark_pages_are_readable_and_leave_pictures_alone() {
    // A page without a background goes dark, with readable text.
    let theme = maktab_kit::paper::theme(1).unwrap();
    let plain = pdf(|_| {});
    let dark = pixels(&plain, 1);
    assert_eq!(dark[..3], theme.page);
    let ink = dark
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| maktab_kit::paper::contrast([px[0], px[1], px[2]], theme.page))
        .fold(0., f32::max);
    assert!(ink >= 4.5, "{ink}");
    // A page with its own background, a photo page and a scan stay as they are.
    let designed = pdf(|c| {
        c.set_fill_rgb(0.1, 0.3, 0.6)
            .rect(0., 0., 200., 200.)
            .fill_nonzero();
        c.set_fill_rgb(1., 1., 1.);
    });
    let picture = |w: f32, h: f32| {
        pdf(move |c| {
            c.save_state()
                .transform([w, 0., 0., h, 0., 0.])
                .x_object(Name(b"Im1"))
                .restore_state();
        })
    };
    for file in [designed, picture(200., 120.), picture(200., 200.)] {
        assert!(pixels(&file, 1) == pixels(&file, 0));
    }
}

#[test]
fn an_empty_page_goes_dark_too() {
    let mut pdf = Pdf::new();
    let [root, pages, page] = [1, 2, 3].map(Ref::new);
    pdf.catalog(root).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    pdf.page(page)
        .parent(pages)
        .media_box(Rect::new(0., 0., 200., 200.));
    let mut session = Session::open(pdf.finish()).unwrap();
    for mode in 1..=3 {
        session.set_reading_paper(mode);
        let page = maktab_kit::paper::theme(mode).unwrap().page;
        for thumbnail in [false, true] {
            let image = session.raster_sync(0, 1., thumbnail).unwrap();
            let image = image.to_rgba8().unwrap();
            assert!(image
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[..3] == page));
        }
    }
}
