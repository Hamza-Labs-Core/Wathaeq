// SPDX-License-Identifier: MPL-2.0
//! Copy or save the frame shown in the organizer, in original page colours.
use super::{
    exports::Exports, ExportFlightGuard, ExportPageSink, ExportTarget, Session, ViewerWindow,
};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use wathaeq_core::{Document, ImageFormat};
use wathaeq_render::{
    region_page_dimensions, render_region_checked, ExportedPageImage, RegionPx, RenderOptions,
    Rendered,
};

fn render(
    doc: &Document,
    page: usize,
    rotation: u16,
    frame: [f32; 4],
    stop: &AtomicBool,
) -> Option<Rendered> {
    const SCALE: f32 = 300.0 / 72.0;
    let export = doc
        .layer_snapshot(wathaeq_core::LayerIntent::Export, &[])
        .ok()?;
    let doc = export.as_ref().unwrap_or(doc);
    let [l, t, r, b] = frame;
    if !frame.iter().all(|v| (0.0..=1.0).contains(v)) || l >= r || t >= b {
        return None;
    }
    let (w, h, clamped) = region_page_dimensions(doc, page, SCALE, rotation).ok()?;
    if clamped {
        return None;
    }
    // Physical page coordinates, even when the inspector reads right to left.
    let left = (l * w as f32).floor() as u32;
    let top = (t * h as f32).floor() as u32;
    let region = RegionPx {
        left,
        top,
        width: (r * w as f32).ceil() as u32 - left,
        height: (b * h as f32).ceil() as u32 - top,
        bleed: 0,
    };
    let image = render_region_checked(
        doc,
        page,
        SCALE,
        RenderOptions {
            rotation,
            ..Default::default()
        },
        region,
        stop,
    )
    .ok()?;
    (!image.partial && !image.resolution_clamped).then_some(image)
}

#[cfg(feature = "desktop-clipboard")]
fn clipboard_image(image: Rendered) -> arboard::ImageData<'static> {
    arboard::ImageData {
        width: image.width as usize,
        height: image.height as usize,
        bytes: image.rgba.into(),
    }
}

#[cfg(feature = "desktop-clipboard")]
fn copy(image: Rendered) -> bool {
    // Keep the owner alive for delayed clipboard reads on Linux.
    thread_local! { static BOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) }; }
    BOARD.with_borrow_mut(|board| {
        if board.is_none() {
            *board = arboard::Clipboard::new().ok();
        }
        board
            .as_mut()
            .is_some_and(|cb| cb.set_image(clipboard_image(image)).is_ok())
    })
}

#[cfg(not(feature = "desktop-clipboard"))]
fn copy(_: Rendered) -> bool {
    false
}

enum Output {
    Clipboard(Rendered),
    Saved(Result<String, String>),
}

fn report(ui: &ViewerWindow, result: Option<Output>) {
    ui.set_picture_busy(false);
    let rtl = ui.get_rtl();
    let message = match result {
        Some(Output::Saved(Err(reason))) => reason,
        Some(Output::Saved(Ok(path))) => {
            if rtl {
                format!("حُفظت الصورة في {path}")
            } else {
                format!("Saved picture to {path}")
            }
        }
        Some(Output::Clipboard(image)) => match (copy(image), rtl) {
            (true, true) => "نُسخت الصورة",
            (true, false) => "Picture copied",
            (false, true) => "تعذّر نسخ الصورة. جرّب حفظها بصيغة PNG.",
            (false, false) => "Could not copy the picture. Try Save PNG.",
        }
        .to_owned(),
        _ => if rtl {
            "تعذّر إنشاء الصورة. جرّب مساحة أصغر."
        } else {
            "Could not create the picture. Try a smaller area."
        }
        .to_owned(),
    };
    ui.set_status(message.into());
}

pub(super) fn bind(
    ui: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    sink: Option<ExportPageSink>,
    exports: &Arc<Exports>,
) {
    ui.set_can_copy_picture(cfg!(feature = "desktop-clipboard"));
    ui.set_can_save_picture(sink.is_some());
    let state = Rc::clone(state);
    let exports = Arc::clone(exports);
    let weak = ui.as_weak();
    ui.on_picture(move |save| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_picture_busy() || ui.get_update_installing() || super::writing::is_stuck(&ui) {
            return;
        }
        ui.invoke_finish_typing();
        let mut session = state.borrow_mut();
        if session.sync_live_document().is_err() {
            report(&ui, None);
            return;
        }
        let doc = Arc::clone(session.document());
        let rotation = session.render_options().rotation;
        let page = ui.get_preview_page_index() as usize;
        let frame = [
            ui.get_crop_left(),
            ui.get_crop_top(),
            ui.get_crop_right(),
            ui.get_crop_bottom(),
        ];
        let target = ExportTarget {
            inputs: session.contributing_paths().to_vec(),
            replace: false,
            rtl: ui.get_rtl(),
        };
        let sink = sink.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let flight = ExportFlightGuard::enter(Arc::clone(&exports), &stop);
        ui.set_picture_busy(true);
        ui.set_status(
            if target.rtl {
                "جارٍ إنشاء الصورة…"
            } else {
                "Creating picture…"
            }
            .into(),
        );
        let weak = ui.as_weak();
        if std::thread::Builder::new()
            .name("picture".into())
            .spawn(move || {
                let _flight = flight;
                let result = render(&doc, page, rotation, frame, &stop).and_then(|image| {
                    if !save {
                        return Some(Output::Clipboard(image));
                    }
                    let bytes = image.to_png().ok()?;
                    if stop.load(Ordering::Relaxed) {
                        return None;
                    }
                    let png = ExportedPageImage {
                        page,
                        width: image.width,
                        height: image.height,
                        format: ImageFormat::Png,
                        bytes,
                        partial: false,
                        resolution_clamped: false,
                    };
                    Some(Output::Saved((sink?)(png, &target)))
                });
                let _ = weak.upgrade_in_event_loop(move |ui| report(&ui, result));
            })
            .is_err()
        {
            report(&ui, None);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_writer::{Content, Finish, Pdf, Rect, Ref};

    #[test]
    fn original_colours_and_physical_edges_at_print_resolution() {
        let mut pdf = Pdf::new();
        let [catalog, pages, page, stream] = [1, 2, 3, 4].map(Ref::new);
        pdf.catalog(catalog).pages(pages);
        pdf.pages(pages).kids([page]).count(1);
        let mut p = pdf.page(page);
        p.parent(pages)
            .media_box(Rect::new(0., 0., 144., 72.))
            .contents(stream);
        p.resources().finish();
        p.finish();
        let mut art = Content::new();
        art.set_fill_rgb(1., 0., 0.)
            .rect(0., 36., 72., 36.)
            .fill_nonzero();
        pdf.stream(stream, &art.finish());
        let mut session = Session::open(pdf.finish()).unwrap();
        session.set_invert_paper(true);
        let stop = AtomicBool::new(false);
        let doc = session.document();
        let image = render(doc, 0, 0, [0., 0., 0.5, 0.5], &stop).unwrap();
        assert_eq!((image.width, image.height), (300, 150));
        assert_eq!(&image.rgba[400..404], &[255, 0, 0, 255]);
        assert!(image.to_png().unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));
        #[cfg(feature = "desktop-clipboard")]
        {
            let clipboard = clipboard_image(image);
            assert_eq!((clipboard.width, clipboard.height), (300, 150));
            assert_eq!(&clipboard.bytes[400..404], &[255, 0, 0, 255]);
        }
        let rotated = render(doc, 0, 90, [0.5, 0., 1., 0.5], &stop).unwrap();
        assert_eq!((rotated.width, rotated.height), (150, 300));
        assert_eq!(&rotated.rgba[400..404], &[255, 0, 0, 255]);
        for frame in [[0., 0., 0., 1.], [0., 0., 1.1, 1.], [f32::NAN, 0., 1., 1.]] {
            assert!(render(doc, 0, 0, frame, &stop).is_none());
        }
    }
}
