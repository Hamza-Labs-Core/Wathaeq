// SPDX-License-Identifier: MPL-2.0
//! Native file selection for the comments panel.
use slint::ComponentHandle;
use wathaeq_slint::{Markup, ViewerWindow};

pub(crate) fn wire(win: &ViewerWindow) {
    let ui = win.global::<Markup>();
    ui.set_can_share(true);
    let weak = win.as_weak();
    ui.on_choose_comments(move |mode| {
        let Some(win) = weak.upgrade() else { return };
        let rtl = win.get_rtl();
        let asking = crate::asking::for_file(&win);
        let dialog = rfd::AsyncFileDialog::new().set_parent(&win.window().window_handle());
        let dialog = match mode {
            0 => dialog
                .set_title(if rtl {
                    "استيراد التعليقات"
                } else {
                    "Import comments"
                })
                .add_filter("XFDF, FDF", &["xfdf", "fdf"]),
            1 => dialog
                .set_title(if rtl {
                    "تصدير التعليقات"
                } else {
                    "Export comments"
                })
                .add_filter("XFDF, FDF", &["xfdf", "fdf"])
                .set_file_name("comments.xfdf"),
            _ => dialog
                .set_title(if rtl {
                    "حفظ الملخص"
                } else {
                    "Save summary"
                })
                .add_filter("HTML", &["html"])
                .set_file_name("comments.html"),
        };
        let weak = weak.clone();
        let _ = slint::spawn_local(async move {
            let file = if mode == 0 {
                dialog.pick_file().await
            } else {
                dialog.save_file().await
            };
            drop(asking);
            if let (Some(file), Some(win)) = (file, weak.upgrade()) {
                if let Some(path) = file.path().to_str() {
                    win.global::<Markup>().invoke_exchange(mode, path.into());
                }
            }
        });
    });
}
