// SPDX-License-Identifier: MPL-2.0
//! Three copy operations on the current tab. Worker completions belong to one
//! binding only, even when another tab opens the same sheet before they arrive.
use crate::{
    exports::{ExportFlightGuard, Exports},
    update::{default_managed_install_dir, validate_output_path_outside_install_dir},
    Session, ViewerWindow, WorkflowTools,
};
use rfd::FileDialog;
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use wathaeq_core::{
    accessibility::Review, batch::Workflow, write_atomic_create_new, SaveMode, SaveOptions,
};

type Shared = Arc<Mutex<Option<Review>>>;

fn output(path: &Path, rtl: bool) -> Result<(), String> {
    if let Some(dir) = default_managed_install_dir() {
        validate_output_path_outside_install_dir(path, &dir, rtl)?
    }
    Ok(())
}
fn publish(path: &Path, bytes: &[u8]) -> Result<String, String> {
    write_atomic_create_new(path, bytes)
        .map_err(|e| format!("Choose a new name / اختر اسماً جديداً — {e}"))?;
    Ok(format!("✓ {}", path.display()))
}

fn present(win: &ViewerWindow, review: &Review, index: usize) {
    let ui = win.global::<WorkflowTools>();
    ui.set_count(review.items().len() as i32);
    let Some(item) = review.items().get(index) else {
        return;
    };
    let page = item.page.map_or_else(String::new, |p| {
        format!(
            " · {} {}",
            if win.get_rtl() { "صفحة" } else { "Page" },
            p + 1
        )
    });
    let text: String = item.text.chars().take(110).collect();
    ui.set_sample(
        format!(
            "{} / {}{page} · {} · {text}",
            index + 1,
            review.items().len(),
            item.role
        )
        .into(),
    );
    ui.set_index(index as i32);
    ui.set_fixed_role(matches!(item.role.as_str(), "Figure" | "Field"));
    ui.set_role(item.role.clone().into());
    ui.set_description(item.description.clone().into());
}

fn commit_item(win: &ViewerWindow, review: &mut Review) -> bool {
    let ui = win.global::<WorkflowTools>();
    if !review.items().is_empty()
        && review
            .edit(
                ui.get_index() as usize,
                ui.get_role().trim(),
                &ui.get_description(),
            )
            .is_err()
    {
        ui.set_result(
            if win.get_rtl() {
                "راجع الوسم وطول النص."
            } else {
                "Check the tag and text length."
            }
            .into(),
        );
        return false;
    }
    true
}

fn work(
    win: &ViewerWindow,
    exports: &Arc<Exports>,
    review: Option<Shared>,
    job: impl FnOnce(&AtomicBool) -> Result<String, String> + Send + 'static,
) {
    let ui = win.global::<WorkflowTools>();
    let weak = win.as_weak();
    let generation = ui.get_generation();
    let stop = Arc::new(AtomicBool::new(false));
    let flight = ExportFlightGuard::enter(Arc::clone(exports), &stop);
    ui.set_busy(true);
    ui.set_result(Default::default());
    let launched = std::thread::Builder::new()
        .name("wathaeq-workflows".into())
        .spawn(move || {
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&stop)))
                .unwrap_or_else(|_| Err("Unexpected file error / خطأ غير متوقع في الملف".into()));
            if done.is_err() {
                flight.failed()
            }
            drop(flight);
            let _ = weak.upgrade_in_event_loop(move |win| {
                let ui = win.global::<WorkflowTools>();
                if ui.get_generation() != generation {
                    return;
                }
                ui.set_busy(false);
                match done {
                    Err(e) => ui.set_result(e.into()),
                    Ok(message) => {
                        if let Some(shared) = review {
                            ui.set_report(message.into());
                            let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(r) = guard.as_ref() {
                                ui.set_title(r.title().into());
                                ui.set_language(r.language.clone().into());
                                ui.set_editable(r.editable() && win.get_can_save());
                                present(&win, r, 0);
                            }
                        } else {
                            ui.set_result(message.into())
                        }
                    }
                }
            });
        });
    if launched.is_err() {
        ui.set_busy(false);
        ui.set_result("Could not start / تعذّر بدء العمل".into());
    }
}

pub(crate) fn bind(
    win: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    can_save: bool,
    exports: &Arc<Exports>,
) {
    let ui = win.global::<WorkflowTools>();
    ui.set_generation(ui.get_generation().wrapping_add(1));
    ui.set_mode(0);
    ui.set_files(Default::default());
    ui.set_busy(false);
    ui.set_secret(Default::default());
    let inputs = Rc::new(RefCell::new(Vec::<PathBuf>::new()));
    let review: Shared = Arc::default();
    let shared = Arc::clone(&review);
    let session = Rc::clone(state);
    let weak = win.as_weak();
    let jobs = Arc::clone(exports);
    ui.on_show(move |mode| {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<WorkflowTools>();
        if ui.get_busy()
            || (mode != 0
                && (win.get_pages() == 0
                    || win.get_password_required()
                    || win.get_update_installing()
                    || (!can_save && mode != 3)
                    || win.invoke_finish_typing()))
        {
            return;
        }
        *shared.lock().unwrap_or_else(|e| e.into_inner()) = None;
        ui.set_secret(Default::default());
        ui.set_result(Default::default());
        ui.set_report(Default::default());
        ui.set_editable(false);
        ui.set_reviewed(false);
        ui.set_count(0);
        ui.set_mode(mode);
        let rtl = win.get_rtl();
        if mode == 1 {
            ui.set_contents(true);
            ui.set_headings(session.borrow().document().outline().is_empty());
        } else if mode == 2 && ui.get_steps().is_empty() {
            ui.set_steps(
                if rtl {
                    "علامة مسودة\nترقيم"
                } else {
                    "watermark Draft\nnumber"
                }
                .into(),
            );
        } else if mode == 3 {
            let edit = session.borrow().edit_session().snapshot();
            let target = Arc::clone(&shared);
            work(&win, &jobs, Some(Arc::clone(&shared)), move |_| {
                let review = edit.accessibility().map_err(|e| e.to_string())?;
                let mut report = review
                    .findings
                    .iter()
                    .map(|f| f.message(rtl))
                    .collect::<Vec<_>>()
                    .join("\n");
                if report.is_empty() {
                    report = if rtl {
                        "لم يظهر خلل آلي. راجع ترتيب القراءة والأوصاف يدوياً."
                    } else {
                        "No automated findings. Review reading order and descriptions manually."
                    }
                    .into()
                }
                if !review.editable() {
                    report.push_str(if rtl {
                        "\nللقراءة فقط. تحقق من الحماية وسلامة الملف."
                    } else {
                        "\nRead only. Check file protection and integrity."
                    })
                }
                *target.lock().unwrap_or_else(|e| e.into_inner()) = Some(review);
                Ok(report)
            });
        }
    });
    let weak = win.as_weak();
    let selected = Rc::clone(&inputs);
    ui.on_pick(move |choice| {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<WorkflowTools>();
        if !can_save || ui.get_mode() != 2 || ui.get_busy() || win.get_update_installing() {
            return;
        }
        ui.set_result(Default::default());
        let dialog = FileDialog::new();
        let result = match choice {
            0 => {
                let Some(path) = dialog.add_filter("Workflow", &["txt"]).pick_file() else {
                    return;
                };
                Workflow::load(&path)
                    .map(|s| {
                        ui.set_steps(s.into());
                        String::new()
                    })
                    .map_err(|e| e.to_string())
            }
            1 => {
                let Some(path) = dialog.set_file_name("steps.txt").save_file() else {
                    return;
                };
                output(&path, win.get_rtl())
                    .and_then(|_| Workflow::parse(&ui.get_steps()).map_err(|e| e.to_string()))
                    .and_then(|w| {
                        w.save_new(&path)
                            .map(|()| format!("✓ {}", path.display()))
                            .map_err(|e| e.to_string())
                    })
            }
            _ => {
                let paths = if choice == 2 {
                    dialog.add_filter("PDF", &["pdf"]).pick_files()
                } else {
                    dialog.pick_folder().map(|dir| vec![dir])
                };
                let Some(paths) = paths else { return };
                ui.set_files(
                    paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join("\n")
                        .into(),
                );
                selected.replace(paths);
                Ok(String::new())
            }
        };
        ui.set_result(result.unwrap_or_else(|e| e).into());
    });
    let weak = win.as_weak();
    let shared = Arc::clone(&review);
    ui.on_move_item(move |delta| {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<WorkflowTools>();
        if ui.get_busy() || ui.get_mode() != 3 {
            return;
        }
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        let Some(r) = guard.as_mut() else { return };
        if commit_item(&win, r) {
            ui.set_result(Default::default());
            present(
                &win,
                r,
                ui.get_index().saturating_add(delta).max(0) as usize,
            )
        }
    });
    let jobs = Arc::clone(exports);
    let session = Rc::clone(state);
    let weak = win.as_weak();
    ui.on_run(move || {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<WorkflowTools>();
        let mode = ui.get_mode();
        if !can_save || ui.get_busy() || win.get_update_installing() || mode == 0 {
            return;
        }
        let rtl = win.get_rtl();
        if mode == 2 {
            let flow = match Workflow::parse(&ui.get_steps()) {
                Ok(flow) => flow,
                Err(e) => {
                    ui.set_result(e.to_string().into());
                    return;
                }
            };
            let Some(folder) = FileDialog::new().pick_folder() else {
                return;
            };
            if let Err(e) = output(&folder, rtl) {
                ui.set_result(e.into());
                return;
            }
            let paths = inputs.borrow().clone();
            let secret = ui.get_secret().to_string();
            ui.set_secret(Default::default());
            work(&win, &jobs, None, move |stop| {
                let results = flow.run_until(&paths, &folder, &secret, rtl, stop);
                if results.is_empty() {
                    return Err(if rtl {
                        "لا توجد ملفات PDF"
                    } else {
                        "No PDFs found"
                    }
                    .into());
                }
                let mut lines = Vec::new();
                let mut failed = false;
                for file in results {
                    let path = file.input.display();
                    match file.result {
                        Ok(out) => lines.push(format!("✓ {path} → {}", out.display())),
                        Err(reason) => {
                            failed = true;
                            lines.push(format!(
                                "{} {path} — {reason}",
                                if rtl {
                                    "تعذّر تحويل"
                                } else {
                                    "Failed"
                                }
                            ))
                        }
                    }
                }
                let message = lines.join("\n");
                if failed {
                    Err(message)
                } else {
                    Ok(message)
                }
            });
            return;
        }
        if mode == 3 {
            if !ui.get_reviewed() || !ui.get_editable() {
                return;
            }
            let mut guard = review.lock().unwrap_or_else(|e| e.into_inner());
            let Some(r) = guard.as_mut() else { return };
            if !commit_item(&win, r) {
                return;
            }
        }
        let Some(path) = FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .set_file_name(if mode == 1 {
                "contents.pdf"
            } else {
                "accessible.pdf"
            })
            .save_file()
        else {
            return;
        };
        if let Err(e) = output(&path, rtl) {
            ui.set_result(e.into());
            return;
        }
        let mut edit = session.borrow().edit_session().snapshot();
        let (headings, contents) = (ui.get_headings(), ui.get_contents());
        let (title, lang) = (ui.get_title().to_string(), ui.get_language().to_string());
        let shared = Arc::clone(&review);
        work(&win, &jobs, None, move |stop| {
            let mut partial = false;
            let bytes = if mode == 3 {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                let r = guard.as_mut().ok_or("Review expired")?;
                partial = !r.can_identify();
                r.repair(&title, &lang, true).map_err(|e| e.to_string())?
            } else {
                if headings && edit.bookmarks_from_headings().map_err(|e| e.to_string())? == 0 {
                    return Err(if rtl {
                        "لم يُعثر على عناوين. أضف إشارات مرجعية يدوياً."
                    } else {
                        "No headings found. Add bookmarks manually."
                    }
                    .into());
                }
                if contents {
                    edit.contents_copy(rtl).map_err(|e| e.to_string())?
                } else {
                    let copy = edit
                        .save_checked(SaveOptions {
                            mode: SaveMode::Compact,
                            allow_decrypt: false,
                        })
                        .map_err(|e| e.to_string())?;
                    if copy.unclear {
                        return Err("Incomplete copy / نسخة غير مكتملة".into());
                    }
                    copy.bytes
                }
            };
            if stop.load(Ordering::Relaxed) {
                return Err("Cancelled / أُلغي".into());
            }
            let mut result = publish(&path, &bytes)?;
            if partial {
                result.push_str(if rtl {
                    "\nبقيت مشكلات تحتاج إلى إصلاح. حُفظت النسخة من دون تعريف PDF/UA."
                } else {
                    "\nSome issues remain. The copy was saved without PDF/UA identification."
                });
            }
            Ok(result)
        });
    });
}
