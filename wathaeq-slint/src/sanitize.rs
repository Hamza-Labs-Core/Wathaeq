// SPDX-License-Identifier: MPL-2.0
//! Inspect an edit snapshot and publish only to an unused path chosen by the user.

use super::parts::{done, failed, name_of, say, PartsWriter, Said};
use super::{tabs::TabSet, Cleaning, ExportFlightGuard, Markup, Session, ViewerWindow};
use slint::ComponentHandle;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wathaeq_core::security::HiddenInformation;

pub(crate) fn sync(win: &ViewerWindow, session: &Session) {
    let ui = win.global::<Cleaning>();
    let key = format!(
        "{:p}-{}",
        Arc::as_ptr(session.edit.base_document()),
        session.edit.revision()
    );
    if ui.get_document_key().as_str() != key {
        ui.set_document_key(key.into());
        ui.set_ready(false);
        ui.set_message("".into());
    }
}

fn report(win: &ViewerWindow, said: Said) {
    say(win, said);
    let error = win.get_error_text();
    win.global::<Cleaning>().set_message(if error.is_empty() {
        win.get_status()
    } else {
        error
    });
}

fn problem() -> Said {
    failed(
        "Couldn’t safely process this PDF. No copy was saved.",
        "تعذّرت معالجة الملف بأمان. لم تُحفظ نسخة.",
    )
}

fn show(win: &ViewerWindow, found: HiddenInformation) {
    let ui = win.global::<Cleaning>();
    ui.set_has_metadata(found.metadata);
    ui.set_remove_metadata(found.metadata);
    ui.set_has_comments(found.comments);
    ui.set_remove_comments(found.comments);
    ui.set_has_files(found.files);
    ui.set_remove_files(found.files);
    ui.set_has_forms(found.forms);
    ui.set_remove_forms(found.forms);
    ui.set_has_layers(found.layers);
    ui.set_remove_layers(found.layers);
    ui.set_has_bookmarks(found.bookmarks);
    ui.set_remove_bookmarks(found.bookmarks);
    ui.set_has_structure(found.structure);
    ui.set_remove_structure(found.structure);
    ui.set_ready(true);
    let count = [
        found.metadata,
        found.comments,
        found.files,
        found.forms,
        found.layers,
        found.bookmarks,
        found.structure,
    ]
    .into_iter()
    .filter(|v| *v)
    .count();
    report(
        win,
        done(
            format!("Inspection complete. Categories found: {count}."),
            format!("اكتمل الفحص. عدد الفئات الموجودة: {count}."),
        ),
    );
}

pub(crate) fn bind(tabs: &Rc<TabSet>, win: &ViewerWindow, writer: Arc<dyn PartsWriter>) {
    let ui = win.global::<Cleaning>();
    let weak = win.as_weak();
    let owner = Rc::downgrade(tabs);
    ui.on_inspect(move || {
        let (Some(win), Some(tabs)) = (weak.upgrade(), owner.upgrade()) else {
            return;
        };
        let ui = win.global::<Cleaning>();
        if ui.get_busy()
            || win.invoke_finish_typing()
            || !win.global::<Markup>().get_question().is_empty()
        {
            return;
        }
        let Some((_, state)) = tabs.showing() else {
            return;
        };
        sync(&win, &state.borrow());
        let edit = state.borrow().edit.snapshot();
        let key = ui.get_document_key().to_string();
        ui.set_ready(false);
        ui.set_busy(true);
        ui.set_message("".into());
        let weak = win.as_weak();
        if std::thread::Builder::new()
            .name("wathaeq-inspect".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    edit.hidden_information()
                }));
                let _ = weak.upgrade_in_event_loop(move |win| {
                    let ui = win.global::<Cleaning>();
                    ui.set_busy(false);
                    if ui.get_document_key().as_str() == key {
                        match result {
                            Ok(Ok(found)) => show(&win, found),
                            _ => report(&win, problem()),
                        }
                    }
                });
            })
            .is_err()
        {
            ui.set_busy(false);
            report(&win, problem());
        }
    });
    let weak = win.as_weak();
    let owner = Rc::downgrade(tabs);
    ui.on_save(move || {
        let (Some(win), Some(tabs)) = (weak.upgrade(), owner.upgrade()) else {
            return;
        };
        let ui = win.global::<Cleaning>();
        if ui.get_busy()
            || win.invoke_finish_typing()
            || !win.global::<Markup>().get_question().is_empty()
        {
            return;
        }
        let Some((source, state)) = tabs.showing() else {
            return;
        };
        sync(&win, &state.borrow());
        if !ui.get_ready() {
            return;
        }
        let edit = state.borrow().edit.snapshot();
        let consent = win.get_allow_decrypt_save();
        if edit.requires_decrypt_consent() && !consent && edit.protection().is_none() {
            report(
                &win,
                failed(
                    "Set a file password or confirm saving an unencrypted compact copy.",
                    "عيّن كلمة مرور للملف أو أكّد حفظ نسخة مضغوطة غير مشفّرة.",
                ),
            );
            return;
        }
        let choices = HiddenInformation {
            metadata: ui.get_remove_metadata(),
            comments: ui.get_remove_comments(),
            files: ui.get_remove_files(),
            forms: ui.get_remove_forms(),
            layers: ui.get_remove_layers(),
            bookmarks: ui.get_remove_bookmarks(),
            structure: ui.get_remove_structure(),
        };
        let weak = win.as_weak();
        let output = Arc::clone(&writer);
        ui.set_busy(true);
        ui.set_message("".into());
        let original = source.clone();
        writer.choose_clean_copy(
            &win,
            &source,
            Box::new(move |path| {
                let Some(win) = weak.upgrade() else { return };
                let ui = win.global::<Cleaning>();
                let Some(path) = path else {
                    ui.set_busy(false);
                    return;
                };
                if path == original {
                    ui.set_busy(false);
                    report(
                        &win,
                        failed(
                            "Choose a new filename for the copy.",
                            "اختر اسمًا جديدًا للنسخة.",
                        ),
                    );
                    return;
                }
                let stop = Arc::new(AtomicBool::new(false));
                let flight = ExportFlightGuard::enter(tabs.exports(), &stop);
                if std::thread::Builder::new()
                    .name("wathaeq-clean".into())
                    .spawn(move || {
                        let said = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let Ok(bytes) = edit.sanitized(choices, consent) else {
                                return problem();
                            };
                            if stop.load(Ordering::Relaxed) {
                                return problem();
                            }
                            if output.write_clean_copy(&path, &bytes).is_err() {
                                return failed(
                                    "Couldn’t save. Choose a new name in a writable folder.",
                                    "تعذّر الحفظ. اختر اسمًا جديدًا في مجلد قابل للكتابة.",
                                );
                            }
                            let name = name_of(&path);
                            done(
                                format!("Saved new copy {name}."),
                                format!("حُفظت النسخة الجديدة {name}."),
                            )
                        }))
                        .unwrap_or_else(|_| problem());
                        drop(flight);
                        let _ = weak.upgrade_in_event_loop(move |win| {
                            win.global::<Cleaning>().set_busy(false);
                            report(&win, said);
                        });
                    })
                    .is_err()
                {
                    ui.set_busy(false);
                    report(&win, problem());
                }
            }),
        );
    });
}
