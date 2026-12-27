// SPDX-License-Identifier: MPL-2.0
mod common;
use common::{find, key, on_ui_thread, settle, wait_until};
use slint::{platform::Key, ComponentHandle};
use wathaeq_core::{create, Limits, PageSize};
use wathaeq_slint::WorkflowTools;

#[test]
fn palette_commands_open_named_controls_and_escape_preserves_the_document() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let bytes = create::blank(1, PageSize::A4, Limits::attachment()).unwrap();
            let (win, saved) = common::window(bytes, "sample.pdf", rtl);
            win.set_dark(rtl);
            let ui = win.global::<WorkflowTools>();
            for (mode, cmd, en, ar) in [
                (
                    1,
                    "contents-copy",
                    "Append bookmarks from text headings",
                    "إضافة إشارات مرجعية من عناوين النص",
                ),
                (2, "batch-actions", "Choose PDFs", "اختيار ملفات PDF"),
                (3, "accessibility", "Document title", "عنوان المستند"),
            ] {
                win.invoke_run_command(cmd.into());
                wait_until("workflow ready", || !ui.get_busy());
                settle(win.window());
                assert_eq!(ui.get_mode(), mode);
                assert!(
                    find(win.window(), if rtl { ar } else { en }).is_some(),
                    "{cmd}"
                );
                if mode == 3 {
                    assert!(!ui.get_report().is_empty())
                }
                key(win.window(), Key::Escape);
                settle(win.window());
                assert_eq!(ui.get_mode(), 0);
            }
            assert!(saved.borrow().is_empty() && !win.get_dirty());
            win.hide().unwrap();
        }
    })
}
