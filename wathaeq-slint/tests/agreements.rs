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
            ("viewer", 1.15, 1.),
            ("retina", 1.15, 2.),
            ("detail", 0., 2.),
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
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
                let shot = ui.window().take_snapshot().unwrap();
                assert_eq!(
                    (shot.width(), shot.height()),
                    (physical.width, physical.height)
                );
                if !dark {
                    ui.global::<Tokens>().set_document_chrome(false);
                    assert!(shot.as_bytes() == ui.window().take_snapshot().unwrap().as_bytes());
                    ui.global::<Tokens>().set_document_chrome(true);
                }
                assert!(original == state.borrow().save_edited_bytes(SaveMode::Compact).unwrap());
                let png = encode_png(shot.width(), shot.height(), shot.as_bytes()).unwrap();
                std::fs::write(dir.join(format!("{view}-{lang}-{theme}.png")), png).unwrap();
            }
        }
        ui.hide().unwrap();
    }
}
