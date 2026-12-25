// SPDX-License-Identifier: MPL-2.0
//! Page numbers, headers and footers from the panel beside the pages.

use super::{forms, parts::number, Numbering, RefreshReader, Session, ViewerWindow};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wathaeq_core::{Error, HeaderFooterConfig};

/// Largest first number.
const MOST: f64 = 999_999.0;

struct Wanted {
    /// 0 for no number, then left, center and right at the top, and the same at the bottom.
    place: i32,
    look: i32,
    first: usize,
    header: String,
    footer: String,
    rtl: bool,
}

/// Put every text in its corner. A header or footer is centered, and moves to the side where
/// reading begins when the page number is there.
fn lay_out(wanted: &Wanted, first_page: usize) -> HeaderFooterConfig {
    let mut cfg = HeaderFooterConfig {
        footer_center: String::new(),
        // The numbers count from the first page that has one.
        start_page_num: wanted.first.wrapping_sub(first_page),
        ..HeaderFooterConfig::default()
    };
    let number = match (wanted.look, wanted.rtl) {
        (1, _) => "<<Page>> / <<TotalPages>>",
        (2, false) => "Page <<Page>> of <<TotalPages>>",
        (2, true) => "صفحة <<Page>> من <<TotalPages>>",
        _ => "<<Page>>",
    };
    match wanted.place {
        1 => cfg.header_left = number.into(),
        2 => cfg.header_center = number.into(),
        3 => cfg.header_right = number.into(),
        4 => cfg.footer_left = number.into(),
        5 => cfg.footer_center = number.into(),
        6 => cfg.footer_right = number.into(),
        _ => {}
    }
    let side = |center: bool| match (center, wanted.rtl) {
        (false, _) => 1,
        (true, false) => 0,
        (true, true) => 2,
    };
    let header = wanted.header.trim();
    if !header.is_empty() {
        let slots = [
            &mut cfg.header_left,
            &mut cfg.header_center,
            &mut cfg.header_right,
        ];
        *slots[side(wanted.place == 2)] = header.into();
    }
    let footer = wanted.footer.trim();
    if !footer.is_empty() {
        let slots = [
            &mut cfg.footer_left,
            &mut cfg.footer_center,
            &mut cfg.footer_right,
        ];
        *slots[side(wanted.place == 5)] = footer.into();
    }
    // Plain Latin letters are in every reader; anything else brings its font along.
    let all = [header, footer, if wanted.place == 0 { "" } else { number }];
    if !all.iter().all(|t| t.is_ascii()) {
        cfg.font_bytes = Some(forms::font().to_vec());
    }
    cfg
}

fn apply(win: &ViewerWindow, s: &mut Session, refresh: &RefreshReader, remove: bool) {
    let ui = win.global::<Numbering>();
    let rtl = win.get_rtl();
    let say = |en: &str, ar: &str| {
        win.set_error_text("".into());
        win.set_status(if rtl { ar } else { en }.into());
    };
    let fail = |en: &str, ar: &str| win.set_error_text(if rtl { ar } else { en }.into());
    let count = s.edit.page_count();
    let pages: Vec<usize> = s
        .selected_pages
        .iter()
        .copied()
        .filter(|p| *p < count)
        .collect();

    let place = if remove { 0 } else { ui.get_place() };
    let text = |t: slint::SharedString| if remove { String::new() } else { t.into() };
    let first = match number(&ui.get_first()) {
        Some(n) if n.fract() == 0.0 && (0.0..=MOST).contains(&n) => n as usize,
        _ if place == 0 => 1,
        _ => return fail("Write the first number in digits.", "اكتب أول رقم بالأرقام."),
    };
    let wanted = Wanted {
        place,
        look: ui.get_look(),
        first,
        header: text(ui.get_header()),
        footer: text(ui.get_footer()),
        rtl,
    };
    if !remove && place == 0 && wanted.header.trim().is_empty() && wanted.footer.trim().is_empty() {
        return fail(
            "Choose a place for the page number, or write a header or footer.",
            "اختر موضعًا لرقم الصفحة، أو اكتب ترويسة أو تذييلًا.",
        );
    }
    let mut cfg = lay_out(&wanted, pages.first().copied().unwrap_or(0));
    cfg.pages = (!pages.is_empty()).then_some(pages);
    cfg.filename = s.title().to_string();
    match s.edit.set_header_footer(cfg) {
        Ok(true) => {
            if !remove {
                ui.set_applied(ui.get_typed());
            }
            win.set_error_text("".into());
            refresh(win, s);
            if !win.get_error_text().is_empty() {
                // The pages could not be drawn again, and the window says why.
                win.set_status("".into());
            } else if remove {
                say(
                    "Page numbers and headers removed. Changes haven't been saved yet.",
                    "أُزيلت أرقام الصفحات والترويسات. لم تُحفظ التغييرات بعد.",
                );
            } else {
                say(
                    "Page numbers and headers added. Changes haven't been saved yet.",
                    "أُضيفت أرقام الصفحات والترويسات. لم تُحفظ بعد.",
                );
            }
        }
        Ok(false) => say(
            "No page numbers or headers were added here since the file was opened.",
            "لم تُضف هنا أرقام صفحات أو ترويسات منذ فتح الملف.",
        ),
        Err(Error::InvalidPdf(_)) => fail(
            "This text has a letter that Wathaeq can't write on a page.",
            "في هذا النص حرف لا يستطيع وثائق كتابته على الصفحة.",
        ),
        Err(err) => win.set_error_text(err.to_string().into()),
    }
}

/// Wire the panel of `win` to its session.
pub(crate) fn bind(
    win: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    refresh: &RefreshReader,
    installing: &Arc<AtomicBool>,
) {
    let act = |remove: bool| {
        let weak = win.as_weak();
        let state = Rc::clone(state);
        let refresh = Rc::clone(refresh);
        let installing = Arc::clone(installing);
        move || {
            let Some(win) = weak.upgrade() else { return };
            if !installing.load(Ordering::SeqCst) && super::writing::make_way(&win) {
                apply(&win, &mut state.borrow_mut(), &refresh, remove);
            }
        }
    };
    let ui = win.global::<Numbering>();
    ui.on_apply(act(false));
    ui.on_remove(act(true));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(place: i32, rtl: bool) -> Wanted {
        Wanted {
            place,
            look: 1,
            first: 1,
            header: " Report ".into(),
            footer: "Draft".into(),
            rtl,
        }
    }

    #[test]
    fn a_number_and_a_text_never_share_a_place() {
        let cfg = lay_out(&wanted(5, false), 0);
        assert_eq!(cfg.header_center, "Report");
        assert_eq!(cfg.footer_left, "Draft");
        assert_eq!(cfg.footer_center, "<<Page>> / <<TotalPages>>");
        assert!(cfg.font_bytes.is_none());
        let cfg = lay_out(&wanted(2, true), 0);
        assert_eq!(cfg.header_right, "Report");
        assert_eq!(cfg.footer_center, "Draft");
        let cfg = lay_out(&wanted(0, false), 0);
        assert!(cfg.footer_left.is_empty() && cfg.footer_center == "Draft");
    }

    #[test]
    fn counting_starts_at_the_first_numbered_page() {
        let cfg = lay_out(&wanted(5, false), 3);
        assert_eq!(cfg.start_page_num.wrapping_add(3), 1);
        assert_eq!(cfg.start_page_num.wrapping_add(7), 5);
    }
}
