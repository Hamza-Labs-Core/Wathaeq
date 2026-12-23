// SPDX-License-Identifier: MPL-2.0
//! What signing needs from this computer: a file dialog, and a place to keep a signature when
//! the person asks for that.

use slint::{ComponentHandle, Weak};
use std::path::PathBuf;
use wathaeq_slint::{Signing, ViewerWindow};

/// A file of this app's own on this computer.
pub(crate) fn own_file(name: &str) -> Option<PathBuf> {
    let folder = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = if cfg!(windows) {
        folder("LOCALAPPDATA")?
    } else if cfg!(target_os = "macos") {
        folder("HOME")?.join("Library").join("Application Support")
    } else {
        folder("XDG_DATA_HOME").or_else(|| Some(folder("HOME")?.join(".local").join("share")))?
    };
    Some(base.join("Wathaeq").join(name))
}

fn pick(weak: &Weak<ViewerWindow>) {
    let Some(win) = weak.upgrade() else { return };
    let title = if win.get_rtl() {
        "اختيار صورة التوقيع"
    } else {
        "Choose a picture of your signature"
    };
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
        if let (Some(file), Some(win)) = (dialog.await, weak.upgrade()) {
            if let Some(path) = file.path().to_str() {
                win.global::<Signing>().invoke_picture_chosen(path.into());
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
    ui.on_pick_picture(move || pick(&weak));
}
