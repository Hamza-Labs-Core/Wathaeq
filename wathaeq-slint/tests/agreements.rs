// SPDX-License-Identifier: MPL-2.0
//! Render the sample agreements through the normal PDF raster and viewer.
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use slint::{ComponentHandle, LogicalSize, VecModel};
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};
use wathaeq_core::{encode_png, Limits, SaveMode};
use wathaeq_slint::{new_window, Session, Tokens};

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
    for (lang, rtl, title) in [
        ("ar", true, "توريد_المختبر.pdf"),
        ("en", false, "Studio-Equipment.pdf"),
    ] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../docs/samples/agreement-{lang}.pdf"));
        let session = Session::open_with_limits(
            std::fs::read(path).unwrap(),
            Limits::attachment(),
            title.into(),
        )
        .unwrap();
        let original = session.save_edited_bytes(SaveMode::Compact).unwrap();
        let ui = new_window().unwrap();
        let paper = ui.global::<wathaeq_slint::PageView>();
        paper.on_remember(|_| {});
        ui.set_doc_title(title.into());
        let outline = session.visible_outline();
        assert!(outline.len() >= 5);
        ui.set_outline(Rc::new(VecModel::from(outline)).into());
        ui.invoke_run_command("outline".into());
        let pages = session.page_metrics();
        assert_eq!(pages.len(), 1);
        ui.set_pages(1);
        ui.set_paper_width(pages[0].w);
        ui.set_max_paper_width(pages[0].w);
        ui.set_paper_height(pages[0].h);
        ui.set_sizes(Rc::new(VecModel::from(pages)).into());
        ui.set_versions(Rc::new(VecModel::from(vec![0, 0])).into());
        ui.set_marks(Rc::new(VecModel::from(vec![0])).into());
        let state = Rc::new(RefCell::new(session));
        let pdf = state.clone();
        ui.on_raster(move |page, scale, thumb, _| {
            pdf.borrow_mut()
                .raster_sync(page as usize, scale, thumb)
                .unwrap()
        });
        let size = LogicalSize::new(1440., 900.);
        ui.window().set_size(size);
        ui.show().unwrap();
        for (view, zoom, scale_factor) in [
            ("retina", 1.15, 2.),
            ("detail", 0., 2.),
            // Leave the window at 1x for the logical outline positions below.
            ("viewer", 1.15, 1.),
        ] {
            let physical = size.to_physical(scale_factor);
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor });
            ui.window().set_size(physical);
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::Resized { size });
            ui.set_zoom(zoom);
            ui.set_rtl(rtl);
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                let mode = i32::from(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                state.borrow_mut().set_reading_paper(mode);
                ui.set_versions(Rc::new(VecModel::from(vec![mode, mode])).into());
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
                let shot = ui.window().take_snapshot().unwrap();
                assert_eq!(
                    (shot.width(), shot.height()),
                    (physical.width, physical.height)
                );
                if dark {
                    let graphite = maktab_kit::paper::THEMES[0].page;
                    let count = shot
                        .as_bytes()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|px| px[..3] == graphite)
                        .count();
                    assert!(
                        count > 100_000,
                        "{view} {lang} missing Graphite page ({count})"
                    );
                } else {
                    ui.global::<Tokens>().set_document_chrome(false);
                    assert!(shot.as_bytes() == ui.window().take_snapshot().unwrap().as_bytes());
                    ui.global::<Tokens>().set_document_chrome(true);
                }
                assert!(original == state.borrow().save_edited_bytes(SaveMode::Compact).unwrap());
                let png = encode_png(shot.width(), shot.height(), shot.as_bytes()).unwrap();
                std::fs::write(dir.join(format!("{view}-{lang}-{theme}.png")), png).unwrap();
            }
        }
        // Two identical leaf titles isolate indentation from glyph widths.
        let mut entries = state.borrow().visible_outline();
        entries.truncate(2);
        let title = entries[0].title.clone();
        for (depth, entry) in entries.iter_mut().enumerate() {
            entry.title = title.clone();
            entry.depth = depth as i32;
            entry.has_children = false;
        }
        ui.set_outline(Rc::new(VecModel::from(entries)).into());
        let snapshot = ui.window().take_snapshot().unwrap();
        let pixels = snapshot.as_bytes().as_chunks::<4>().0;
        let edge = |top: usize| {
            let mut cols = (0..224).filter(|&x| {
                let x = if rtl { 1439 - x } else { x };
                (top..top + 22).any(|y| pixels[y * 1440 + x][0] < 110)
            });
            cols.next().expect("outline label")
        };
        let first = edge(129);
        assert!(
            first < 22,
            "{lang} outline starts {first}px from leading edge"
        );
        assert_eq!(edge(159), first + 12, "{lang} nested label");
        if rtl {
            check_table_border(&mut state.borrow_mut());
        }
        ui.hide().unwrap();
    }
}

// Agreement table in PDF coordinates, measured from the top of the page.
// Check both pixels that a centred vertical stroke can straddle.
fn check_table_border(doc: &mut Session) {
    for zoom in [0.9375_f32, 1., 1.15, 1.25, 1.5, 1.53] {
        let scale = (zoom * 64.).floor() / 64.;
        let x = (722. * scale).floor() as usize;
        for mode in 0..=3 {
            doc.set_reading_paper(mode);
            let raster = doc.raster_sync(0, zoom, false).unwrap().to_rgba8().unwrap();
            let pixels = raster.as_bytes().as_chunks::<4>().0;
            for y in (240. * scale).ceil() as usize..(418. * scale).floor() as usize {
                let at = y * raster.width() as usize + x;
                assert!(
                    pixels[at - 1..=at + 1].iter().any(|px| if mode == 0 {
                        px[0] < 245
                    } else {
                        px[0] > 103
                    }),
                    "missing border at {x},{y}, zoom {zoom}, mode {mode}: {:?}",
                    &pixels[at - 1..=at + 1]
                );
            }
        }
    }
}
