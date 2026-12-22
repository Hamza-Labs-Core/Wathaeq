// SPDX-License-Identifier: MPL-2.0
//! Render a generated report through the normal PDF raster and viewer.
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use pdf_writer::{Content, Name, Pdf, Rect, Ref, Str};
use slint::{ComponentHandle, PhysicalSize, VecModel};
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};
use wathaeq_core::{encode_png, Limits, SaveMode};
use wathaeq_slint::{new_window, Session, Tokens};

fn report() -> Vec<u8> {
    let mut pdf = Pdf::new();
    let [catalog, pages, page, stream, font] = [1, 2, 3, 4, 5].map(Ref::new);
    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    {
        let mut p = pdf.page(page);
        p.media_box(Rect::new(0., 0., 612., 792.))
            .parent(pages)
            .contents(stream);
        p.resources().fonts().pair(Name(b"F1"), font);
    }
    let mut c = Content::new();
    for (y, size, line) in [
        (730., 12., "OASIS LIBRARY     /     COMMUNITY PROGRAMMES"),
        (675., 30., "First quarter review"),
        (640., 14., "January to March   |   Branch services"),
        (575., 19., "Evening opening hours"),
        (
            545.,
            13.,
            "Longer opening hours helped families visit after school and work.",
        ),
        (
            523.,
            13.,
            "Monthly loans grew by 28 percent between January and March.",
        ),
        (467., 19., "Books borrowed"),
        (430., 14., "January                         3,200"),
        (398., 14., "February                       3,650"),
        (366., 14., "March                           4,100"),
        (301., 19., "Reading workshops"),
        (
            270.,
            13.,
            "Eight workshops welcomed 240 students from local schools.",
        ),
        (
            248.,
            13.,
            "Each group took home a reading list and a free library card.",
        ),
        (190., 19., "Next quarter"),
        (
            160.,
            13.,
            "The mobile library will visit three schools each week from April.",
        ),
        (
            60.,
            11.,
            "Oasis Library     /     Quarterly bulletin                                         01",
        ),
    ] {
        if size > 15. {
            c.set_fill_rgb(0.06, 0.30, 0.34);
        } else {
            c.set_fill_rgb(0.12, 0.17, 0.22);
        }
        c.begin_text()
            .set_font(Name(b"F1"), size)
            .next_line(60., y)
            .show(Str(line.as_bytes()))
            .end_text();
    }
    pdf.stream(stream, &c.finish());
    pdf.finish()
}

#[test]
#[ignore = "writes headless website PNGs to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        renderer_name: Some("software".into()),
        mock_time: true,
        threading: false,
    })))
    .unwrap();
    let session =
        Session::open_with_limits(report(), Limits::attachment(), "Oasis-Library.pdf".into())
            .unwrap();
    let original = session.save_edited_bytes(SaveMode::Compact).unwrap();
    let ui = new_window().unwrap();
    let view = ui.global::<wathaeq_slint::PageView>();
    view.on_remember(|_| {});
    view.set_choice(-1);
    ui.set_doc_title("Oasis-Library.pdf".into());
    ui.set_pages(1);
    ui.set_zoom(0.9375);
    ui.set_paper_width(612.);
    ui.set_max_paper_width(612.);
    ui.set_paper_height(792.);
    ui.set_sizes(Rc::new(VecModel::from(session.page_metrics())).into());
    ui.set_versions(Rc::new(VecModel::from(vec![0, 0])).into());
    ui.set_marks(Rc::new(VecModel::from(vec![0])).into());
    let state = Rc::new(RefCell::new(session));
    let pdf = state.clone();
    ui.on_raster(move |page, scale, thumb, _| {
        pdf.borrow_mut()
            .raster_sync(page as usize, scale, thumb)
            .unwrap()
    });
    {
        let mut doc = state.borrow_mut();
        doc.select_all(0);
        let selected = doc.selected_text();
        let export = |d: &mut Session| {
            d.export_images(wathaeq_core::ImageFormat::Png, 96, false, false)
                .unwrap()
                .remove(0)
                .bytes
        };
        let baseline = export(&mut doc);
        let pixels = |s: &mut Session| s.raster_sync(0, 1., false).unwrap().to_rgba8().unwrap();
        let white = pixels(&mut doc);
        for mode in 1..=3 {
            doc.set_reading_paper(mode);
            let dark = pixels(&mut doc);
            assert_ne!(&dark.as_bytes()[..3], &white.as_bytes()[..3]);
            assert_eq!(doc.selected_text(), selected);
            assert!(original == doc.save_edited_bytes(SaveMode::Compact).unwrap());
            assert!(baseline == export(&mut doc));
            doc.set_reading_paper(0);
            assert!(white.as_bytes() == pixels(&mut doc).as_bytes());
        }
    }
    ui.window().set_size(PhysicalSize::new(1440, 900));
    ui.show().unwrap();
    for (lang, rtl) in [("ar", true), ("en", false)] {
        ui.set_rtl(rtl);
        for (theme, dark) in [("dark", true), ("light", false)] {
            ui.set_dark(dark);
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
            let shot = ui.window().take_snapshot().unwrap();
            assert_eq!((shot.width(), shot.height()), (1440, 900));
            if !dark {
                ui.global::<Tokens>().set_document_chrome(false);
                assert!(shot.as_bytes() == ui.window().take_snapshot().unwrap().as_bytes());
                ui.global::<Tokens>().set_document_chrome(true);
            }
            assert!(original == state.borrow().save_edited_bytes(SaveMode::Compact).unwrap());
            let png = encode_png(shot.width(), shot.height(), shot.as_bytes()).unwrap();
            std::fs::write(dir.join(format!("viewer-{lang}-{theme}.png")), png).unwrap();
        }
    }
}
