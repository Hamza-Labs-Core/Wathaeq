// SPDX-License-Identifier: MPL-2.0
//! Progressive document search and keyboard navigation through the real Slint window.
mod common;

use common::{key, on_ui_thread, pages, settle, wait_until, window};
use slint::{platform::Key, ComponentHandle, Model};
use std::sync::atomic::{AtomicBool, Ordering};
use wathaeq_core::{search::SearchOptions, Document, Error, Limits};

#[test]
fn page_batches_are_available_before_completion_and_can_cancel() {
    let doc = Document::open(pages(&["cat cat", "cats", "cat"]), Limits::standalone()).unwrap();
    let cancel = AtomicBool::new(false);
    let mut batches = Vec::new();
    let options = SearchOptions {
        whole_words: true,
        exact: true,
    };
    let capped = doc
        .search_progressive("cat", &[0, 1, 2], &cancel, options, |text, hits| {
            assert!(text.contains("cat"));
            batches.push((hits[0].page, hits.len()));
        })
        .unwrap();
    assert!(!capped);
    assert_eq!(batches, [(0, 2), (2, 1)]);
    let mut seen = Vec::new();
    let result = doc.search_progressive("cat", &[2, 0], &cancel, options, |_, hits| {
        seen.push(hits[0].page);
        cancel.store(true, Ordering::Relaxed);
    });
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(seen, [2]);
}

#[test]
fn options_restart_the_same_query_and_rows_follow_the_keyboard() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _saved) = window(
                pages(&["Cat cats", "cat here", "other cat"]),
                "find.pdf",
                rtl,
            );
            ui.invoke_find_text("cat".into());
            wait_until("folded search", || !ui.get_search_busy());
            assert_eq!(ui.get_search_rows().row_count(), 4);
            ui.set_whole_words(true);
            ui.invoke_find_text("cat".into());
            wait_until("whole words", || !ui.get_search_busy());
            assert_eq!(ui.get_search_rows().row_count(), 3);
            ui.set_exact_letters(true);
            ui.invoke_find_text("cat".into());
            wait_until("exact letters", || !ui.get_search_busy());
            settle(ui.window());
            let rows = ui.get_search_rows();
            assert_eq!(rows.row_count(), 2);
            assert_eq!(rows.row_data(0).unwrap().page, 2);
            assert!(rows.row_data(1).unwrap().context.contains("other cat"));
            assert_eq!(ui.get_selected_result(), 0);
            ui.invoke_focus_results();
            key(ui.window(), Key::DownArrow);
            assert_eq!(ui.get_selected_result(), 1);
            key(ui.window(), Key::Return);
            assert_eq!(ui.get_selected_result(), 1);
            key(ui.window(), Key::UpArrow);
            assert_eq!(ui.get_selected_result(), 0);
            ui.invoke_choose_result(1);
            assert_eq!(ui.get_selected_result(), 1);
            ui.invoke_find_text("other".into());
            ui.invoke_find_text("".into());
            settle(ui.window());
            assert_eq!(ui.get_search_rows().row_count(), 0);
            assert_eq!(ui.get_selected_result(), -1);
        }
    });
}
