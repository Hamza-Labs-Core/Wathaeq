// SPDX-License-Identifier: MPL-2.0
//! Paper controls and the organizer's live document use the same history.
mod common;
use common::{on_ui_thread, pages, settle, window};
use slint::{ComponentHandle, Model};
use wathaeq_slint::{PaperRequest, PaperResize};

#[test]
fn selection_and_all_pages_round_trip_in_both_languages() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = window(pages(&["first", "second"]), "Sheets.pdf", rtl);
            ui.set_dark(rtl);
            ui.invoke_select_range("٢".into());
            ui.invoke_run_command("paper-size".into());
            settle(ui.window());
            let sheet = ui.global::<PaperResize>();
            assert!(sheet.get_open());
            let mut request = PaperRequest {
                preset: 5,
                wide: 500,
                tall: 700,
                scale: true,
                center: true,
                left: 600,
                ..Default::default()
            };
            sheet.invoke_apply(request.clone());
            assert!(!sheet.get_problem().is_empty() && !ui.get_dirty());
            request.left = 20;
            sheet.invoke_apply(request.clone());
            settle(ui.window());
            assert!(!sheet.get_open() && ui.get_dirty());
            let sizes = || {
                ui.get_sizes()
                    .iter()
                    .map(|s| (s.w, s.h))
                    .collect::<Vec<_>>()
            };
            assert_eq!(sizes(), [(400., 300.), (500., 700.)]);
            ui.invoke_organize_undo();
            assert_eq!(sizes(), [(400., 300.); 2]);
            ui.invoke_organize_redo();
            assert_eq!(sizes(), [(400., 300.), (500., 700.)]);
            request.all = true;
            request.preset = 4;
            ui.invoke_run_command("paper-size".into());
            sheet.invoke_apply(request);
            assert_eq!(sizes(), [(612., 1008.); 2]);
            let _ = ui.hide();
        }
    });
}
