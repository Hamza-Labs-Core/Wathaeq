// SPDX-License-Identifier: MPL-2.0
//! The viewer's actions and states are icons with tooltips (Maktab-Kit `IconButton`,
//! `StateIcon`), in English and Arabic: every icon control has its tooltip as its accessible
//! name, the tooltip shows on hover after the delay and at once on keyboard focus, and the
//! controls still run the viewer's commands. Driven through the window event API and the
//! testing backend's mock clock, never the system cursor or keyboard.

use i_slint_backend_testing::ElementHandle;
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, SharedString};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use wathaeq_slint::{new_window, PageView, TooltipState, ViewerWindow};

struct Bed {
    ui: ViewerWindow,
    log: Rc<RefCell<Vec<String>>>,
}

fn bed() -> Bed {
    i_slint_backend_testing::init_no_event_loop();
    let ui = new_window().unwrap();
    ui.set_doc_title("Supply_Agreement.pdf".into());
    ui.set_pages(4);
    ui.set_can_save(true);
    ui.set_security_label("Protected · No scripts".into());
    let log = Rc::new(RefCell::new(Vec::<String>::new()));
    let l = Rc::clone(&log);
    ui.on_copy(move || l.borrow_mut().push("copy".into()));
    let l = Rc::clone(&log);
    ui.on_organize_save(move |_, _| l.borrow_mut().push("save".into()));
    let l = Rc::clone(&log);
    ui.on_organize_undo(move || l.borrow_mut().push("undo".into()));
    let l = Rc::clone(&log);
    ui.on_organize_delete(move || l.borrow_mut().push("delete".into()));
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1440., 900.));
    Bed { ui, log }
}

impl Bed {
    fn wait(&self, ms: u64) {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
    }

    fn set_rtl(&self, rtl: bool) {
        self.ui.set_rtl(rtl);
        self.wait(1);
    }

    fn all(&self, label: &str) -> Vec<ElementHandle> {
        ElementHandle::find_by_accessible_label(&self.ui, label).collect()
    }

    /// The one control with this accessible name.
    fn element(&self, label: &str) -> ElementHandle {
        let found = self.all(label);
        assert_eq!(found.len(), 1, "one control named {label:?}");
        found.into_iter().next().unwrap()
    }

    /// The viewer's control with this name, not the title bar's (both have Save).
    fn below_title_bar(&self, label: &str) -> ElementHandle {
        let found: Vec<_> = self
            .all(label)
            .into_iter()
            .filter(|e| e.absolute_position().y >= 40.)
            .collect();
        assert_eq!(found.len(), 1, "one viewer control named {label:?}");
        found.into_iter().next().unwrap()
    }

    fn hover(&self, label: &str) {
        let e = self.element(label);
        let (p, s) = (e.absolute_position(), e.size());
        self.ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(p.x + s.width / 2., p.y + s.height / 2.),
        });
        self.wait(1);
    }

    fn key(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }

    fn tip(&self) -> Option<String> {
        let t = self.ui.global::<TooltipState>();
        t.get_visible().then(|| t.get_text().to_string())
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.borrow_mut())
    }
}

/// Reading-mode toolbar and side-pane controls, English then Arabic.
const READER: &[(&str, &str)] = &[
    ("Sidebar", "الشريط الجانبي"),
    ("Reader mode", "وضع القراءة"),
    ("Organize mode", "وضع التنظيم"),
    ("Previous page", "الصفحة السابقة"),
    ("Next page", "الصفحة التالية"),
    ("Zoom out", "تصغير العرض"),
    ("Fit width", "ملاءمة العرض"),
    ("Zoom in", "تكبير العرض"),
    ("Page layout", "تخطيط الصفحات"),
    ("Rotate view", "تدوير العرض"),
    ("Previous match", "النتيجة السابقة"),
    ("Next match", "النتيجة التالية"),
    ("Protected · No scripts", "Protected · No scripts"),
    ("Print", "طباعة"),
    ("Copy", "نسخ"),
    ("Night paper contrast", "ورق ليلي"),
    ("About Wathaeq", "حول وثائق"),
    ("Page thumbnails", "مصغرات الصفحات"),
    ("Outline", "الفهرس"),
    ("Attached files", "الملفات المرفقة"),
    ("Signatures", "التوقيعات"),
];

/// The organize bar, English then Arabic.
const ORGANIZE: &[(&str, &str)] = &[
    ("Undo", "تراجع"),
    ("Redo", "إعادة"),
    ("Rotate 90° CCW", "تدوير يسار 90°"),
    ("Rotate 90° CW", "تدوير يمين 90°"),
    ("Move earlier", "نقل الصفحة إلى موضع أسبق"),
    ("Move later", "نقل الصفحة إلى موضع لاحق"),
    ("Insert blank page", "إدراج صفحة فارغة"),
    ("Delete selected pages", "حذف الصفحات المحددة"),
    ("Inspector", "لوحة الخصائص"),
    ("Compact save", "حفظ مضغوط"),
    ("Select all pages", "تحديد كل الصفحات"),
    ("Behind content", "خلف المحتوى"),
    ("Tile across the page", "تكرار على الصفحة"),
    ("Clear all added overlays", "إزالة كل العلامات المضافة"),
    ("Reset crop", "إعادة ضبط القص"),
    ("Add to the merge queue", "إضافة إلى قائمة الدمج"),
    ("Transparent background", "خلفية شفافة"),
    ("Grayscale", "رمادي"),
];

#[test]
fn icon_controls_are_named_by_their_tooltips() {
    let bed = bed();
    for rtl in [false, true] {
        bed.set_rtl(rtl);
        bed.ui.set_organize_mode(false);
        bed.wait(1);
        for (en, ar) in READER {
            let name = if rtl { ar } else { en };
            let e = bed.element(name);
            assert!(e.size().width > 0., "{name:?} is laid out");
        }
        // The old text labels are gone from the toolbar.
        for old in ["Reader", "قراءة", "Organize", "تنظيم", "Pages", "Signs"] {
            assert!(bed.all(old).is_empty(), "no text button {old:?} left");
        }

        bed.ui.set_organize_mode(true);
        // Tall enough that the whole inspector pane is in view.
        bed.ui.window().set_size(LogicalSize::new(1440., 2400.));
        bed.wait(1);
        for (en, ar) in ORGANIZE {
            let name = if rtl { ar } else { en };
            bed.element(name);
        }
        let save = bed.below_title_bar(if rtl { "حفظ" } else { "Save" });
        assert_eq!(save.size().width, 28., "Save is an icon");
        bed.ui.window().set_size(LogicalSize::new(1440., 900.));
        bed.ui.set_organize_mode(false);
        bed.wait(1);
    }
}

/// Every title bar button is an icon, and its tooltip is its name alone.
#[test]
fn title_bar_buttons_are_icons_named_only() {
    let bed = bed();
    bed.ui.set_dark(true);
    for width in [1000., 1440., 2200.] {
        bed.ui.window().set_size(LogicalSize::new(width, 900.));
        for (rtl, names) in [
            (
                false,
                ["Save", "White page", "Page view", "Appearance", "Language"],
            ),
            (true, ["حفظ", "صفحة بيضاء", "عرض الصفحة", "المظهر", "اللغة"]),
        ] {
            bed.set_rtl(rtl);
            bed.ui.global::<PageView>().set_choice(1);
            bed.wait(1);
            for name in names {
                let e = bed.element(name);
                assert!(
                    e.absolute_position().y < 40.,
                    "{name:?} is in the title bar"
                );
                assert_eq!(e.size().width, 28., "{name:?} is an icon at {width}");
                bed.hover(name);
                bed.wait(700);
                assert_eq!(bed.tip().as_deref(), Some(name));
            }
        }
    }
}

#[test]
fn tooltip_shows_after_the_hover_delay_and_hides_on_leave() {
    let bed = bed();
    for (rtl, copy, about) in [(false, "Copy", "About Wathaeq"), (true, "نسخ", "حول وثائق")]
    {
        bed.set_rtl(rtl);
        bed.hover(copy);
        assert_eq!(bed.tip(), None, "no tooltip before the delay");
        bed.wait(700);
        assert_eq!(
            bed.tip().as_deref(),
            Some(copy),
            "the tooltip after the delay"
        );

        // Moving to the next control shows its own tooltip (one bubble at a time).
        bed.hover(about);
        bed.wait(700);
        assert_eq!(bed.tip().as_deref(), Some(about));

        bed.ui.window().dispatch_event(WindowEvent::PointerExited);
        bed.wait(1);
        assert_eq!(bed.tip(), None, "leaving hides it");
    }

    // A state icon explains itself on hover too: the protection shield.
    bed.set_rtl(false);
    bed.hover("Protected · No scripts");
    bed.wait(700);
    assert_eq!(bed.tip().as_deref(), Some("Protected · No scripts"));
}

#[test]
fn tooltip_shows_at_once_on_keyboard_focus() {
    let bed = bed();
    for (rtl, copy) in [(false, "Copy"), (true, "نسخ")] {
        bed.set_rtl(rtl);
        bed.ui.window().dispatch_event(WindowEvent::PointerExited);
        let mut seen = Vec::new();
        for _ in 0..60 {
            bed.key(Key::Tab);
            bed.wait(1);
            if let Some(tip) = bed.tip() {
                seen.push(tip.clone());
                if tip == copy {
                    break;
                }
            }
        }
        assert!(
            seen.iter().any(|t| t == copy),
            "Tab reaches {copy:?} and its tooltip shows without the hover delay; saw {seen:?}"
        );
        // Esc hides the focused control's tooltip.
        bed.key(Key::Escape);
        bed.wait(1);
        assert_eq!(bed.tip(), None, "Esc hides the tooltip");
        // Return presses the focused icon button.
        bed.take();
        bed.key(Key::Return);
        assert_eq!(bed.take(), ["copy"], "Return presses Copy");
    }
}

#[test]
fn icon_controls_run_the_viewer_commands() {
    let bed = bed();
    for rtl in [false, true] {
        bed.set_rtl(rtl);
        bed.take();
        let pick = |en: &'static str, ar: &'static str| if rtl { ar } else { en };

        bed.element(pick("Copy", "نسخ"))
            .invoke_accessible_default_action();
        assert_eq!(bed.take(), ["copy"]);

        // Toggles report and flip their state.
        let sidebar = bed.element(pick("Sidebar", "الشريط الجانبي"));
        assert_eq!(sidebar.accessible_checkable(), Some(true));
        assert_eq!(sidebar.accessible_checked(), Some(true));
        sidebar.invoke_accessible_default_action();
        assert!(!bed.ui.get_sidebar_open(), "the sidebar closes");
        sidebar.invoke_accessible_default_action();
        assert!(bed.ui.get_sidebar_open(), "and opens again");

        let night = bed.element(pick("Night paper contrast", "ورق ليلي"));
        night.invoke_accessible_default_action();
        assert!(bed.ui.get_invert_paper());
        night.invoke_accessible_default_action();
        assert!(!bed.ui.get_invert_paper());

        // The mode switch.
        bed.element(pick("Organize mode", "وضع التنظيم"))
            .invoke_accessible_default_action();
        bed.wait(1);
        assert!(bed.ui.get_organize_mode());

        // Undo is disabled with nothing to undo, enabled once there is.
        let undo = pick("Undo", "تراجع");
        assert_eq!(bed.element(undo).accessible_enabled(), Some(false));
        bed.element(undo).invoke_accessible_default_action();
        assert!(bed.take().is_empty(), "a disabled Undo does nothing");
        bed.ui.set_can_undo(true);
        bed.wait(1);
        assert_eq!(bed.element(undo).accessible_enabled(), Some(true));
        bed.element(undo).invoke_accessible_default_action();
        bed.element(pick("Delete selected pages", "حذف الصفحات المحددة"))
            .invoke_accessible_default_action();
        bed.below_title_bar(pick("Save", "حفظ"))
            .invoke_accessible_default_action();
        assert_eq!(bed.take(), ["undo", "delete", "save"]);
        bed.ui.set_can_undo(false);

        // The save mode is a toggle.
        let compact = bed.element(pick("Compact save", "حفظ مضغوط"));
        assert_eq!(compact.accessible_checked(), Some(false));
        compact.invoke_accessible_default_action();
        bed.wait(1);
        assert!(bed.ui.get_save_compact());
        assert_eq!(compact.accessible_checked(), Some(true));
        compact.invoke_accessible_default_action();
        assert!(!bed.ui.get_save_compact());

        bed.element(pick("Reader mode", "وضع القراءة"))
            .invoke_accessible_default_action();
        bed.wait(1);
        assert!(!bed.ui.get_organize_mode());
    }
}

#[test]
fn protection_state_is_an_icon_that_opens_the_details() {
    let bed = bed();
    for (rtl, label) in [
        (false, "Protected · No scripts"),
        (true, "محمي · بدون نصوص برمجية"),
    ] {
        bed.set_rtl(rtl);
        bed.ui.set_security_label(label.into());
        bed.ui.set_security_summary("PDF 1.7".into());
        bed.wait(1);
        let shield = bed.element(label);
        assert!(
            shield.size().width <= 32.,
            "the shield is an icon, not a text pill: {:?}",
            shield.size()
        );
        shield.invoke_accessible_default_action();
        bed.wait(1);
        let title = if rtl {
            "حماية المستند"
        } else {
            "Document Protection"
        };
        assert!(!bed.all(title).is_empty(), "the details open");
        bed.below_title_bar(if rtl { "إغلاق" } else { "Close" })
            .invoke_accessible_default_action();
        bed.wait(1);
        assert!(bed.all(title).is_empty(), "and close");
    }
}
