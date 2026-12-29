// SPDX-License-Identifier: MPL-2.0
//! Native file selection for comments, form data and attachments.
use slint::ComponentHandle;
use std::rc::Rc;
use wathaeq_slint::{Attached, Forms, Markup, TabSet, ViewerWindow};

pub(crate) fn wire(win: &ViewerWindow, tabs: &Rc<TabSet>) {
    win.global::<Forms>().set_can_share(true);
    let weak = win.as_weak();
    let source = Rc::downgrade(tabs);
    win.global::<Forms>().on_choose_data(move |export| {
        if let (Some(win), Some(tabs)) = (weak.upgrade(), source.upgrade()) {
            choose(&win, &tabs, Choice::Form(export));
        }
    });
    let weak = win.as_weak();
    let source = Rc::downgrade(tabs);
    win.global::<Attached>().on_choose_file(move |comment| {
        if let (Some(win), Some(tabs)) = (weak.upgrade(), source.upgrade()) {
            choose(&win, &tabs, Choice::Attach(comment));
        }
    });
    let ui = win.global::<Markup>();
    ui.set_can_share(true);
    let weak = win.as_weak();
    let source = Rc::downgrade(tabs);
    ui.on_choose_comments(move |mode| {
        let Some(win) = weak.upgrade() else { return };
        let Some(input) = source.upgrade().and_then(|tabs| tabs.path()) else {
            return;
        };
        let rtl = win.get_rtl();
        let asking = if mode == 0 {
            crate::asking::for_file(&win)
        } else {
            crate::asking::for_place(&win)
        };
        let dialog = rfd::AsyncFileDialog::new().set_parent(&win.window().window_handle());
        let dialog = match mode {
            0 => dialog
                .set_title(if rtl {
                    "استيراد التعليقات"
                } else {
                    "Import comments"
                })
                .add_filter("XFDF, FDF, W3C Web Annotation", &["xfdf", "fdf", "json"]),
            1 => dialog
                .set_title(if rtl {
                    "تصدير التعليقات"
                } else {
                    "Export comments"
                })
                .add_filter("XFDF, FDF", &["xfdf", "fdf"])
                .set_file_name("comments.xfdf"),
            3 => dialog
                .set_title(if rtl {
                    "تصدير تعليقات الويب (W3C)"
                } else {
                    "Export W3C Web Annotations"
                })
                .add_filter("W3C Web Annotation", &["json"])
                .set_file_name("comments.annot.json"),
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
        let source = source.clone();
        let _ = slint::spawn_local(async move {
            let file = if mode == 0 {
                dialog.pick_file().await
            } else {
                dialog.save_file().await
            };
            drop(asking);
            if let (Some(file), Some(win)) = (file, weak.upgrade()) {
                if source.upgrade().and_then(|tabs| tabs.path()).as_ref() != Some(&input) {
                    return;
                }
                if mode != 0 && crate::check_output_not_input(&[input], file.path()).is_err() {
                    win.set_error_text(
                        if rtl {
                            "اختر ملفًا آخر لحفظ التعليقات."
                        } else {
                            "Choose another file for the comments."
                        }
                        .into(),
                    );
                    return;
                }
                if let Some(path) = file.path().to_str() {
                    win.global::<Markup>().invoke_exchange(mode, path.into());
                }
            }
        });
    });
}

#[derive(Clone, Copy)]
enum Choice {
    Form(bool),
    Attach(bool),
}

fn choose(win: &ViewerWindow, tabs: &Rc<TabSet>, choice: Choice) {
    let Some(source) = tabs.path() else { return };
    let (en, ar) = match choice {
        Choice::Form(true) => ("Export form data", "تصدير بيانات النموذج"),
        Choice::Form(false) => ("Import form data", "استيراد بيانات النموذج"),
        Choice::Attach(true) => ("Attach as a comment", "إرفاق بتعليق"),
        Choice::Attach(false) => ("Attach to document", "إرفاق بالملف"),
    };
    let mut dialog = crate::attached::dialog(win, &source, en, ar);
    if matches!(choice, Choice::Form(_)) {
        dialog = dialog
            .add_filter("XFDF", &["xfdf"])
            .add_filter("FDF", &["fdf"]);
    }
    let save = matches!(choice, Choice::Form(true));
    if save {
        dialog = dialog.add_filter("CSV", &["csv"]);
    }
    let asking = if save {
        crate::asking::for_place(win)
    } else {
        crate::asking::for_file(win)
    };
    let weak = win.as_weak();
    let tabs = Rc::downgrade(tabs);
    let _ = slint::spawn_local(async move {
        let file = if save {
            dialog.set_file_name("form.xfdf").save_file().await
        } else {
            dialog.pick_file().await
        };
        let (Some(win), Some(file)) = (weak.upgrade(), file) else {
            return;
        };
        let rtl = win.get_rtl();
        let path = file.path();
        if save && crate::check_output_not_input(std::slice::from_ref(&source), path).is_err() {
            win.set_error_text(
                if rtl {
                    "اختر ملفًا آخر لحفظ البيانات."
                } else {
                    "Choose another file for the form data."
                }
                .into(),
            );
            return;
        }
        if matches!(choice, Choice::Attach(_))
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(wathaeq_core::attachment_warning)
        {
            let answer = rfd::AsyncMessageDialog::new()
                .set_parent(&win.window().window_handle())
                .set_level(rfd::MessageLevel::Warning)
                .set_title(if rtl { "تحذير أمني" } else { "Security warning" })
                .set_description(if rtl {
                    "قد يشغّل هذا المرفق برامج أو أوامر عند فتحه. لا ترفقه إلا إذا كنت تثق بمصدره. هل تريد المتابعة؟"
                } else {
                    "This attachment could run programs or commands when opened. Only attach it if you trust its source. Continue?"
                }).set_buttons(rfd::MessageButtons::YesNo).show().await;
            if answer != rfd::MessageDialogResult::Yes {
                return;
            }
        }
        drop(asking);
        if tabs.upgrade().and_then(|t| t.path()).as_ref() != Some(&source) {
            return;
        }
        let Some(path) = path.to_str() else {
            win.set_error_text(
                if rtl {
                    "تعذّرت قراءة اسم الملف."
                } else {
                    "The file name could not be read."
                }
                .into(),
            );
            return;
        };
        match choice {
            Choice::Form(export) => win.global::<Forms>().invoke_exchange(export, path.into()),
            Choice::Attach(comment) => win
                .global::<Attached>()
                .invoke_add_file(comment, path.into()),
        }
    });
}
