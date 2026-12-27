// SPDX-License-Identifier: MPL-2.0
//! The link panel shares the page selection, rotation and undo history with the reader.
use super::{
    page_rect_to_view, parts::number, view_to_page, Linking, ReadLink, RefreshReader, Session,
    ViewerWindow,
};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use wathaeq_core::{sanitize_external_url, Error, LinkTarget, Rect};

pub(crate) fn close(win: &ViewerWindow) {
    let ui = win.global::<Linking>();
    ui.set_open(false);
    ui.set_address("".into());
    ui.set_area("".into());
    ui.set_problem("".into());
}

fn destination(text: &str) -> Option<LinkTarget> {
    if let Some(n) = number(text) {
        return (n >= 1. && n.fract() == 0. && n <= i32::MAX as f64)
            .then(|| LinkTarget::InternalPage(n as usize - 1));
    }
    sanitize_external_url(text).map(LinkTarget::ExternalUri)
}

fn areas(s: &Session, page: usize, text: &str) -> Option<Vec<Rect>> {
    if text.trim().is_empty() {
        let span = s.selection?;
        let words = s.selection_text(page).ok()?;
        let boxes: Vec<_> = span
            .shown(&s.doc, page, &words)
            .into_iter()
            .flat_map(|r| words.selection_rects(r))
            .filter(|r| r.w > 0. && r.h > 0.)
            .collect();
        return (!boxes.is_empty()).then_some(boxes);
    }
    let ReadLink { x, y, w, h } = area_box(text)?;
    let info = s.doc.page_info(page).ok()?;
    let (a, b) = view_to_page(info, s.options.rotation, x, y);
    let (c, d) = view_to_page(info, s.options.rotation, x + w, y + h);
    Some(vec![Rect {
        x: a.min(c),
        y: b.min(d),
        w: (a - c).abs(),
        h: (b - d).abs(),
    }])
}

fn area_box(text: &str) -> Option<ReadLink> {
    let mut values = text.split_whitespace().map(|v| number(v).map(|n| n as f32));
    let [x, y, w, h] = [
        values.next()??,
        values.next()??,
        values.next()??,
        values.next()??,
    ];
    if values.next().is_some() || w <= 0. || h <= 0. {
        return None;
    }
    Some(ReadLink { x, y, w, h })
}

pub(crate) fn bind(
    win: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    refresh: &RefreshReader,
    installing: &Arc<AtomicBool>,
    can_save: bool,
) {
    close(win);
    let ui = win.global::<Linking>();
    let weak = win.as_weak();
    ui.on_preview(|area| area_box(&area).unwrap_or_default());
    ui.on_close(move || {
        if let Some(w) = weak.upgrade() {
            close(&w)
        }
    });
    let (weak, session) = (win.as_weak(), Rc::clone(state));
    ui.on_choose(move |page, index| {
        let Some(w) = weak.upgrade() else { return };
        if !can_save || page < 0 {
            return;
        }
        let s = session.borrow();
        let Ok(links) = s.doc.page_links(page as usize) else {
            return;
        };
        let ui = w.global::<Linking>();
        let address = match links.get(index as usize).map(|l| &l.target) {
            Some(LinkTarget::InternalPage(n)) => (n + 1).to_string(),
            Some(LinkTarget::ExternalUri(uri)) => uri.clone(),
            _ => String::new(),
        };
        let chosen = links.get(index as usize).and_then(|link| {
            let info = s.doc.page_info(page as usize).ok()?;
            let r = page_rect_to_view(info, s.options.rotation, link.rect);
            Some(ReadLink {
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
            })
        });
        ui.set_chosen(chosen.unwrap_or_default());
        ui.set_page(page);
        ui.set_index(index);
        ui.set_count(links.len() as i32);
        ui.set_problem("".into());
        ui.set_area("".into());
        ui.set_address(address.into());
        ui.set_open(true);
        ui.set_focus_request(ui.get_focus_request().wrapping_add(1));
    });
    let (weak, session) = (win.as_weak(), Rc::clone(state));
    ui.on_region(move |page, x, y, u, v, click| {
        let Some(w) = weak.upgrade() else { return };
        let ui = w.global::<Linking>();
        if !ui.get_open() {
            return;
        }
        if click {
            let s = session.borrow();
            let Ok(info) = s.doc.page_info(page as usize) else {
                return;
            };
            let (a, b) = view_to_page(info, s.options.rotation, x, y);
            let links = s.doc.page_links(page as usize).unwrap_or_default();
            if let Some(n) = links.iter().position(|l| l.rect.contains(a, b)) {
                ui.invoke_choose(page, n as i32);
            }
        } else {
            let address = ui.get_address();
            ui.invoke_choose(page, -1);
            ui.set_address(address);
            ui.set_area(
                format!(
                    "{} {} {} {}",
                    x.min(u),
                    y.min(v),
                    (x - u).abs(),
                    (y - v).abs()
                )
                .into(),
            );
        }
    });
    let (weak, session, refresh, installing) = (
        win.as_weak(),
        Rc::clone(state),
        Rc::clone(refresh),
        Arc::clone(installing),
    );
    ui.on_apply(move |remove| {
        let Some(w) = weak.upgrade() else {
            return false;
        };
        let ui = w.global::<Linking>();
        if !can_save || !ui.get_open() || installing.load(Ordering::SeqCst) {
            return false;
        }
        let mut s = session.borrow_mut();
        if s.doc_revision != s.edit.revision() {
            close(&w);
            return false;
        }
        let page = ui.get_page() as usize;
        let index = usize::try_from(ui.get_index()).ok();
        let fail = |en: &str, ar: &str| {
            ui.set_problem(if w.get_rtl() { ar } else { en }.into());
            false
        };
        let result = if remove {
            let Some(n) = index else { return false };
            s.edit.remove_link(page, n)
        } else {
            let Some(target) = destination(&ui.get_address())
                .filter(|t| !matches!(t, LinkTarget::InternalPage(n) if *n >= s.doc.page_count()))
            else {
                return fail(
                    "Enter a valid address or page number.",
                    "أدخل عنوانًا صحيحًا أو رقم صفحة موجودة.",
                );
            };
            if let Some(n) = index {
                s.edit.change_link(page, n, target)
            } else {
                let Some(boxes) = areas(&s, page, &ui.get_area()) else {
                    return fail(
                        "Select text or specify an area on this page.",
                        "حدد نصًا أو مساحة في هذه الصفحة.",
                    );
                };
                s.edit.add_links(page, &boxes, target)
            }
        };
        if let Err(err) = result {
            tracing::warn!(remove, "PDF link edit refused");
            return match err {
                Error::EncryptionUnsupported(_) => fail(
                    "This file restricts annotation changes.",
                    "لا يسمح هذا الملف بتغيير التعليقات التوضيحية.",
                ),
                _ => fail(
                    "Cannot edit this link. Check the area and destination.",
                    "تعذّر تحرير الرابط. تحقق من المساحة والوجهة.",
                ),
            };
        }
        tracing::debug!(remove, existing = index.is_some(), "edited PDF link");
        close(&w);
        refresh(&w, &mut s);
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn destinations_accept_both_digit_sets_and_use_the_launcher_policy() {
        for n in ["12", "١٢"] {
            assert_eq!(destination(n), Some(LinkTarget::InternalPage(11)));
        }
        for bad in [
            "0",
            "-1",
            "1.5",
            "javascript:test",
            "file:///x",
            "https://example.org/a;b",
        ] {
            assert_eq!(destination(bad), None);
        }
        assert_eq!(
            destination("mailto:a@example.org"),
            Some(LinkTarget::ExternalUri("mailto:a@example.org".into()))
        );
    }
}
