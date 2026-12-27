// SPDX-License-Identifier: MPL-2.0
//! Selection is bound to the revision that supplied the visible list.
use super::{ContentEditor, RefreshReader, Session, ViewerWindow};
use slint::ComponentHandle;
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use wathaeq_core::content::{Change, Item};

fn shift(s: &str) -> Option<f64> {
    let n = if let Some(v) = s.strip_prefix('-') {
        -super::parts::number(v)?
    } else {
        super::parts::number(s)?
    };
    Some(n / 100.)
}

pub(crate) fn bind(
    win: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    refresh: &RefreshReader,
    installing: &Arc<AtomicBool>,
    can_save: bool,
) {
    let ui = win.global::<ContentEditor>();
    ui.set_open(false);
    let revision = Rc::new(Cell::new(None));
    let selected = revision.clone();
    let weak = win.as_weak();
    let session = state.clone();
    ui.on_choose(move |page, index| {
        let Some(w) = weak.upgrade() else { return };
        let ui = w.global::<ContentEditor>();
        let s = session.borrow();
        if !can_save || page < 0 || s.doc_revision != s.edit.revision() {
            return;
        }
        let items = s.edit.page_items(page as usize).unwrap_or_default();
        let index = (index as usize) % items.len().max(1);
        selected.set(Some(s.edit.revision()));
        ui.set_page(page);
        ui.set_index(index as i32);
        ui.set_count(items.len() as i32);
        ui.set_picture(matches!(items.get(index), Some(Item::Picture)));
        ui.set_value(match items.get(index) {
            Some(Item::Text(t)) => t.as_str().into(),
            Some(Item::Picture) => "0 0".into(),
            None => "".into(),
        });
        ui.set_notice("".into());
        ui.set_open(true);
        ui.set_request(ui.get_request().wrapping_add(1));
    });
    let weak = win.as_weak();
    let session = state.clone();
    let refresh = refresh.clone();
    let installing = installing.clone();
    ui.on_apply(move |remove, path| {
        let Some(w) = weak.upgrade() else { return };
        let ui = w.global::<ContentEditor>();
        if !can_save || !ui.get_open() || installing.load(Ordering::SeqCst) {
            return;
        }
        let mut s = session.borrow_mut();
        if revision.get() != Some(s.edit.revision()) || s.doc_revision != s.edit.revision() {
            ui.set_open(false);
            return;
        }
        let value = ui.get_value();
        let bytes;
        let fail = || {
            ui.set_notice(
                if w.get_rtl() {
                    "تعذّر إجراء التغيير. تحقق من النص أو الإزاحة أو الصورة."
                } else {
                    "Cannot apply this change. Check the text, offsets or picture."
                }
                .into(),
            )
        };
        let change = if remove {
            Change::Remove
        } else if !ui.get_picture() {
            Change::Text(value.as_str())
        } else if !path.is_empty() {
            let Ok(data) = super::sign::read_bounded(Path::new(path.as_str())) else {
                return fail();
            };
            bytes = data;
            Change::Picture(&bytes)
        } else {
            let mut parts = value.split_whitespace();
            let (Some(x), Some(y), None) = (
                parts.next().and_then(shift),
                parts.next().and_then(shift),
                parts.next(),
            ) else {
                return fail();
            };
            Change::Move(x, y)
        };
        match s
            .edit
            .change_item(ui.get_page() as usize, ui.get_index() as usize, change)
        {
            Ok(fallback) => {
                revision.set(None);
                ui.set_count(0);
                ui.set_value("".into());
                ui.set_notice(
                    match (fallback, w.get_rtl()) {
                        (true, true) => "استُخدم خط بديل لعرض النص الجديد.",
                        (true, false) => "A substitute font was used for the new text.",
                        (false, true) => "تم التغيير.",
                        (false, false) => "Change applied.",
                    }
                    .into(),
                );
                refresh(&w, &mut s);
            }
            Err(_) => {
                tracing::warn!(remove, "page content edit refused");
                fail()
            }
        }
    });
}
