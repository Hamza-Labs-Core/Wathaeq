// SPDX-License-Identifier: MPL-2.0
//! What signing needs from this computer: a file dialog, and a place to keep a signature when
//! the person asks for that.

use crate::asking;
use slint::{ComponentHandle, Weak};
use std::path::PathBuf;
use wathaeq_slint::{ContentEditor, Signing, ViewerWindow};

/// A file of this app's own on this computer.
pub(crate) fn own_file(name: &str) -> Option<PathBuf> {
    Some(wathaeq_slint::data_folder()?.join(name))
}

fn pick(weak: &Weak<ViewerWindow>, content: bool) {
    let Some(win) = weak.upgrade() else { return };
    let title = if content {
        if win.get_rtl() {
            "استبدال الصورة"
        } else {
            "Replace picture"
        }
    } else if win.get_rtl() {
        "اختيار صورة التوقيع"
    } else {
        "Choose a picture of your signature"
    };
    let asking = asking::for_file(&win);
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&win.window().window_handle())
        .set_title(title)
        .add_filter(
            "PNG, JPEG, WebP, TIFF",
            &["png", "jpg", "jpeg", "webp", "tif", "tiff"],
        )
        .pick_file();
    let weak = weak.clone();
    let _ = slint::spawn_local(async move {
        let file = dialog.await;
        drop(asking);
        if let (Some(file), Some(win)) = (file, weak.upgrade()) {
            if let Some(path) = file.path().to_str() {
                if content {
                    win.global::<ContentEditor>()
                        .invoke_apply(false, path.into());
                } else {
                    win.global::<Signing>().invoke_picture_chosen(path.into());
                }
            }
        }
    });
}

/// Let `win` ask for a picture and keep a signature.
pub(crate) fn wire(win: &ViewerWindow) {
    let ui = win.global::<Signing>();
    ui.set_can_pick(true);
    // It never leaves this computer.
    if let Some(path) = own_file("signature").as_deref().and_then(|p| p.to_str()) {
        ui.set_keep_file(path.into());
    }
    let weak = win.as_weak();
    ui.on_pick_picture(move || pick(&weak, false));
    let weak = win.as_weak();
    win.global::<ContentEditor>()
        .on_pick(move || pick(&weak, true));
}
