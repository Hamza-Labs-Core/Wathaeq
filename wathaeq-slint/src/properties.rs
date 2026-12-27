// SPDX-License-Identifier: MPL-2.0
//! The document properties sheet for the current tab.
use super::{sync_organizer_ui, DocumentProperties, Protecting, Session, ViewerWindow};
use slint::{ComponentHandle, SharedString, VecModel};
use std::{cell::RefCell, rc::Rc};
use wathaeq_core::properties::Fields;

pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>, can_save: bool) {
    let ui = win.global::<DocumentProperties>();
    ui.set_open(false);
    let weak = win.as_weak();
    let session = Rc::clone(state);
    ui.on_show(move || {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<DocumentProperties>();
        if ui.get_open()
            || win.get_pages() == 0
            || win.get_password_required()
            || win.get_update_installing()
        {
            return;
        }
        let protect = win.global::<Protecting>();
        if protect.get_open() {
            protect.invoke_close();
        }
        let session = session.borrow();
        let edit = session.edit_session();
        let p = edit.properties();
        let base = edit.base_document();
        let security = &base.security_report().encryption;
        let rtl = win.get_rtl();
        let yes = if rtl { "نعم" } else { "Yes" };
        let no = if rtl { "لا" } else { "No" };
        let yn = |v| if v { yes } else { no };
        let allowed = |bit: i32| yn(security.binding().is_none_or(|b| b & bit != 0));
        let mut lines = Vec::new();
        let mut row = |en: &str, ar: &str, v: &str| {
            let label = if rtl { ar } else { en };
            let v = if v.is_empty() { "—" } else { v };
            lines.push(format!("{label}  \u{2068}{v}\u{2069}"));
        };
        row("Creator", "تطبيق الإنشاء", &p.creator);
        row("Producer", "منتج الملف", &p.producer);
        row("Created", "تاريخ الإنشاء", &p.created);
        row("Modified", "تاريخ التعديل", &p.modified);
        row("PDF version", "إصدار PDF", &base.metadata().pdf_version);
        row(
            "File size (bytes)",
            "حجم الملف (بايت)",
            &p.bytes.to_string(),
        );
        row("Pages", "عدد الصفحات", &edit.page_count().to_string());
        let page = win.get_current_page().max(1) as usize;
        if let Some(s) = edit.page_summaries().get(page - 1) {
            row(
                "Current page (pt)",
                "الصفحة الحالية (نقطة)",
                &format!("{:.2} × {:.2}", s.width, s.height),
            );
        }
        row("Encrypted", "مشفّر", yn(security.encrypted));
        row("Printing", "الطباعة", allowed(4));
        row("Copying", "النسخ", allowed(16));
        row("Editing", "التعديل", allowed(8));
        row(
            "Signing existing fields",
            "توقيع الحقول الموجودة",
            allowed(32 | 256),
        );
        row(
            "Digital signature present (unverified)",
            "يوجد توقيع رقمي (لم يُتحقق منه)",
            yn(p.signed),
        );
        ui.set_summary(lines.join("\n").into());
        let mut fonts: Vec<SharedString> = p
            .fonts
            .into_iter()
            .map(|f| {
                let embedded = yn(f.embedded);
                let subset = yn(f.subset);
                let status = if rtl {
                    format!("مضمّن {embedded} · مجموعة جزئية {subset}")
                } else {
                    format!("Embedded {embedded} · Subset {subset}")
                };
                format!(
                    "\u{2066}{} · {} · {}\u{2069}\n{status}",
                    f.name, f.kind, f.encoding
                )
                .into()
            })
            .collect();
        if fonts.is_empty() {
            fonts.push(
                if rtl {
                    "لا توجد خطوط"
                } else {
                    "No fonts"
                }
                .into(),
            );
        }
        ui.set_fonts(Rc::new(VecModel::from(fonts)).into());
        ui.set_title(p.fields.title.into());
        ui.set_author(p.fields.author.into());
        ui.set_subject(p.fields.subject.into());
        ui.set_keywords(p.fields.keywords.into());
        ui.set_signed(p.signed);
        ui.set_confirmed(false);
        ui.set_editable(can_save && p.editable);
        ui.set_problem("".into());
        ui.set_open(true);
    });
    let weak = win.as_weak();
    let session = Rc::clone(state);
    ui.on_apply(move || {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<DocumentProperties>();
        if !can_save || !ui.get_open() || !ui.get_editable() || win.get_update_installing() {
            return;
        }
        let fields = Fields {
            title: ui.get_title().to_string(),
            author: ui.get_author().to_string(),
            subject: ui.get_subject().to_string(),
            keywords: ui.get_keywords().to_string(),
        };
        let mut s = session.borrow_mut();
        if s.edit_session_mut()
            .set_properties(fields, ui.get_confirmed())
            .is_err()
        {
            ui.set_problem(
                if win.get_rtl() {
                    "تعذّر تحديث الخصائص. لم يتغير المستند."
                } else {
                    "Could not update properties. The document is unchanged."
                }
                .into(),
            );
            return;
        }
        ui.set_open(false);
        sync_organizer_ui(&win, &s);
    });
}
