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

#[test]
fn saved_folder_search_names_problems_stops_restarts_and_selects_the_exact_hit() {
    use std::fs;
    use wathaeq_slint::FolderSearch;
    on_ui_thread(|| {
        let root = std::env::temp_dir().join(format!("wathaeq-search-{}", std::process::id()));
        fs::create_dir_all(root.join("عقود")).unwrap();
        fs::write(root.join("one.PDF"), pages(&["cat cats"])).unwrap();
        let target = root.join("عقود/two.pdf");
        fs::write(&target, pages(&["cat", "Cat cat", "end"])).unwrap();
        fs::write(root.join("wrong.pdf"), b"corrupt").unwrap();
        fs::write(root.join("locked.pdf"), include_bytes!("data/locked.pdf")).unwrap();
        fs::write(root.join("ignore.txt"), pages(&["cat"])).unwrap();
        for rtl in [false, true] {
            let (ui, tabs, _, _) = common::tabbed(rtl);
            ui.set_dark(rtl);
            ui.invoke_run_command("folder-search".into());
            let search = ui.global::<FolderSearch>();
            assert!(search.get_open());
            tabs.choose_search_folder(root.clone());
            search.set_query("cat".into());
            search.set_whole(true);
            let finish = || {
                wait_until("folder search", || {
                    search.invoke_drain();
                    !search.get_busy()
                })
            };
            search.invoke_start();
            search.invoke_stop();
            assert!(search.get_stopped() && !search.get_busy());
            search.invoke_start();
            finish();
            assert_eq!(search.get_hits(), 1);
            let rows = search.get_items();
            assert!(rows.iter().any(|r| r.name == "wrong.pdf" && r.problem == 1));
            assert!(rows
                .iter()
                .any(|r| r.name == "locked.pdf" && r.problem == 2));
            assert_eq!(search.get_problems(), 2);
            search.set_recursive(true);
            search.invoke_start();
            finish();
            assert_eq!(search.get_hits(), 4);
            let names: Vec<_> = rows.iter().map(|r| r.name.to_string()).collect();
            assert_eq!(
                names,
                [
                    "locked.pdf",
                    "one.PDF",
                    "wrong.pdf",
                    "two.pdf",
                    "two.pdf",
                    "two.pdf"
                ]
            );
            let index = rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.name == "two.pdf" && r.page == 2)
                .map(|(i, _)| i)
                .max()
                .unwrap();
            search.invoke_activate(index as i32);
            wait_until("selected folder match", || {
                ui.get_selected_result() == 2 && !ui.get_search_busy()
            });
            assert_eq!(tabs.path(), Some(target.clone()));
            assert_eq!(ui.get_current_page(), 2);
            // A stale viewport from the empty tab must not move the reader back
            // to page one as the list measures its new rows.
            settle(ui.window());
            wait_until("folder match layout", || !ui.get_restoring_place());
            settle(ui.window());
            assert_eq!(ui.get_current_page(), 2);
            assert_eq!(ui.get_selected_result(), 2);
            assert!(ui.invoke_highlights(1, 0).iter().any(|r| r.active));
            search.set_exact(true);
            search.invoke_start();
            finish();
            assert_eq!(search.get_hits(), 3);
            let _ = ui.hide();
        }
        fs::remove_dir_all(root).unwrap();
    });
}

#[test]
fn folder_search_folds_arabic_marks_letters_and_digits_like_document_search() {
    use std::fs;
    use wathaeq_slint::FolderSearch;
    on_ui_thread(|| {
        let root = std::env::temp_dir().join(format!("wathaeq-ar-search-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let text = "إِدارة ٢٠٢٦";
        use std::fmt::Write;
        let mut encoded = String::new();
        for unit in text.encode_utf16() {
            write!(encoded, "{unit:04X}").unwrap();
        }
        let content = format!(
            "/Span << /ActualText <FEFF{encoded}> >> BDC BT /F1 18 Tf 40 250 Td (test) Tj ET EMC"
        );
        let bytes = common::cropped(&[""], "", &content);
        let doc = Document::open(bytes.clone(), Limits::standalone()).unwrap();
        let query = "اداره 2026";
        assert_eq!(doc.search(query).len(), 1);
        fs::write(root.join("بحث.pdf"), bytes).unwrap();
        let (ui, tabs, _, _) = common::tabbed(true);
        tabs.choose_search_folder(root.clone());
        let search = ui.global::<FolderSearch>();
        search.set_query(query.into());
        search.invoke_start();
        wait_until("Arabic results", || {
            search.invoke_drain();
            !search.get_busy()
        });
        assert_eq!(search.get_hits(), 1);
        assert_eq!(search.get_items().row_data(0).unwrap().context, text);
        let _ = ui.hide();
        fs::remove_dir_all(root).unwrap();
    });
}

#[test]
fn a_folder_can_stop_with_matches_visible_and_more_still_queued() {
    use std::fs;
    use wathaeq_slint::FolderSearch;
    on_ui_thread(|| {
        let root = std::env::temp_dir().join(format!("wathaeq-batches-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let bytes = pages(&["invoice"]);
        for i in 0..24 {
            fs::write(root.join(format!("{i}.pdf")), &bytes).unwrap();
        }
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.choose_search_folder(root.clone());
        let search = ui.global::<FolderSearch>();
        search.set_query("invoice".into());
        // Leave the panel closed so the test controls each frame's drain.
        search.invoke_start();
        wait_until("first batch", || {
            search.invoke_drain();
            search.get_hits() > 0
        });
        let kept = search.get_hits();
        assert!(search.get_busy() && kept < 24);
        search.invoke_stop();
        search.invoke_drain();
        assert!(search.get_stopped() && !search.get_busy());
        assert_eq!(search.get_hits(), kept);
        assert_eq!(search.get_items().row_count(), kept as usize);

        // A new job cannot see any of the abandoned worker's messages.
        let missing = root.join("unavailable");
        tabs.choose_search_folder(missing);
        search.invoke_start();
        wait_until("unreadable folder", || {
            search.invoke_drain();
            !search.get_busy()
        });
        assert_eq!(search.get_hits(), 0);
        assert_eq!(search.get_problems(), 1);
        assert_eq!(search.get_items().row_data(0).unwrap().name, "unavailable");
        let _ = ui.hide();
        fs::remove_dir_all(root).unwrap();
    });
}
