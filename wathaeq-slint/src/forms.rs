// SPDX-License-Identifier: MPL-2.0
//! Filling in forms in the window: the boxes over the page, what is typed into them, and the
//! bar that says what is left.

use super::markup::{Action, Desk};
use super::{page_rect_to_view, FormBox, FormMonth, FormOption, Forms, Session, ViewerWindow};
use maktab_kit::plural::ArabicForms;
use slint::{ComponentHandle, Model, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use wathaeq_core::{
    read_date, write_date, DesignProblem, EditNotice, FieldDesign, FieldFormat, FieldId, FieldKind,
    FieldProblem, FieldShape, FieldTool, FieldValue, Form, FormField, Quad, Rect,
};

/// Letters the file's own fonts do not have, such as Arabic, are drawn with this one.
pub(crate) fn font() -> &'static Arc<[u8]> {
    static FONT: OnceLock<Arc<[u8]>> = OnceLock::new();
    FONT.get_or_init(|| Arc::from(wathaeq_core::ARABIC_FONT))
}

type Boxes = Rc<RefCell<HashMap<usize, Rc<VecModel<FormBox>>>>>;

/// The part of a [`Session`] that belongs to the form.
#[derive(Default)]
pub(crate) struct FormState {
    form: Form,
    read_revision: Option<u64>,
    /// Tab position of the field being filled in.
    focused: Option<usize>,
    /// The field whose text is being typed, and the text it was last given.
    edited: Option<(FieldId, String)>,
    /// Words that do not fit their field, and its place, while another file shows.
    aside: Option<(usize, String)>,
    /// One lasting model per page, so a box keeps the keyboard when its value changes.
    boxes: Boxes,
}

fn kind_number(kind: FieldKind) -> i32 {
    match kind {
        FieldKind::Text => 1,
        FieldKind::CheckBox => 2,
        FieldKind::Radio => 3,
        FieldKind::List => 4,
        FieldKind::Combo => 5,
    }
}

fn typed(field: &FormField) -> bool {
    field.kind == FieldKind::Text || field.kind == FieldKind::Combo && field.editable
}

/// Boxes that share a value are on together.
fn is_on(field: &FormField, widget: usize) -> bool {
    let twin = |i: usize| field.widgets.get(i).map(|w| w.twin);
    field.on.is_some_and(|on| twin(on) == twin(widget))
}

impl Session {
    /// Filling in drops a second copy of the form.
    pub(crate) fn has_adobe_copy(&self) -> bool {
        self.forms.form.second_copy
    }

    /// It was filled in, so there is nothing left to ask about that copy.
    pub(crate) fn lost_adobe_copy(&self) -> bool {
        self.edit.drops_second_copy()
    }

    /// The form in the document, as it is now.
    pub fn form(&mut self) -> &Form {
        let revision = self.edit.revision();
        if self.forms.read_revision != Some(revision) {
            self.forms.form = self.edit.form();
            self.forms.read_revision = Some(revision);
            if self
                .forms
                .focused
                .is_some_and(|p| p >= self.forms.form.order.len())
            {
                self.forms.focused = None;
            }
        }
        &self.forms.form
    }

    /// Mix what the fields of each page show into `looks`, to know which pages to draw again.
    pub(crate) fn mix_form_looks(&mut self, looks: &mut [u64]) {
        for field in &self.form().fields {
            let mut h = std::hash::DefaultHasher::new();
            (&field.text, field.on, &field.items).hash(&mut h);
            for page in field.widgets.iter().filter_map(|w| w.page) {
                if let Some(slot) = looks.get_mut(page) {
                    *slot = slot.rotate_left(7) ^ h.finish();
                }
            }
        }
    }

    fn field_at(&self, place: usize) -> Option<(&FormField, usize)> {
        let &(f, w) = self.forms.form.order.get(place)?;
        Some((self.forms.form.fields.get(f)?, w))
    }

    /// Where the fields of a page are, in the page's own space.
    pub(crate) fn field_quads(&self, page: usize) -> Vec<Quad> {
        (0..self.forms.form.order.len())
            .filter_map(|place| self.field_at(place))
            .filter_map(|(field, widget)| field.widgets.get(widget))
            .filter(|w| w.page == Some(page))
            .map(|w| w.quad)
            .collect()
    }

    fn box_rect(&self, field: &FormField, widget: usize) -> Option<(usize, Rect)> {
        let w = field.widgets.get(widget)?;
        let page = w.page?;
        let info = self.doc.page_info(page).ok()?;
        let r = self.doc.quad_display(page, &w.quad).ok()?;
        Some((page, page_rect_to_view(info, self.options.rotation, r)))
    }

    fn form_boxes(&self) -> HashMap<usize, Vec<FormBox>> {
        let mut out: HashMap<usize, Vec<FormBox>> = HashMap::new();
        for place in 0..self.forms.form.order.len() {
            let Some((field, widget)) = self.field_at(place) else {
                continue;
            };
            let Some((page, r)) = self.box_rect(field, widget) else {
                continue;
            };
            let on = is_on(field, widget);
            out.entry(page).or_default().push(FormBox {
                place: place as i32,
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
                kind: kind_number(field.kind),
                label: field.label.as_str().into(),
                option: field
                    .widgets
                    .get(widget)
                    .map_or("", |w| w.option.as_str())
                    .into(),
                text: if field.kind == FieldKind::List {
                    field
                        .items
                        .iter()
                        .filter_map(|i| field.options.get(*i))
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                        .into()
                } else {
                    field.text.as_str().into()
                },
                on,
                required: field.required,
                empty: field.is_empty(),
                multiline: field.multiline,
                typed: typed(field),
                date: matches!(field.format, FieldFormat::Date(_)),
                size: field.font_size,
                limit: field.max_len.map_or(0, |n| n.min(i32::MAX as usize) as i32),
            });
        }
        out
    }

    fn missing(&self) -> impl Iterator<Item = usize> + '_ {
        self.forms
            .form
            .order
            .iter()
            .enumerate()
            .filter(|(_, (f, w))| {
                // A group of radio buttons counts once.
                *w == 0
                    && self.forms.form.fields[*f].required
                    && self.forms.form.fields[*f].is_empty()
            })
            .map(|(place, _)| place)
    }
}

fn missing_text(n: usize, rtl: bool) -> String {
    match (n, rtl) {
        (0, _) => String::new(),
        (1, false) => "1 required field is empty.".into(),
        (_, false) => format!("{n} required fields are empty."),
        _ => {
            const FORMS: ArabicForms<'static> = ArabicForms {
                zero: "",
                one: "بقي حقل مطلوب واحد.",
                two: "بقي حقلان مطلوبان.",
                few: "بقيت {n} حقول مطلوبة.",
                many: "بقي {n} حقلًا مطلوبًا.",
                other: "بقي {n} حقل مطلوب.",
            };
            FORMS.format(n as u64)
        }
    }
}

/// What to know about this form before relying on it.
fn note(form: &Form, notice: EditNotice, rtl: bool) -> String {
    if form.adobe_only {
        return if rtl {
            "هذا النموذج بصيغة أدوبي XFA ولا يمكن تعبئته هنا."
        } else {
            "This form uses Adobe's XFA format and can't be filled in here."
        }
        .into();
    }
    if form.order.is_empty() {
        return String::new();
    }
    if notice.is_refusal() {
        return if rtl {
            "هذا النموذج محمي ولا يمكن تعبئته هنا."
        } else {
            "This form is protected and can't be filled in here."
        }
        .into();
    }
    let mut out = Vec::new();
    let warning;
    if form.scripted > 0 {
        let names = form.review.join(if rtl { "، " } else { ", " });
        warning = if rtl {
            format!("راجع {names}. تعذّر حساب هذه الحقول أو التحقق منها. لا يشغّل وثائق البرامج النصية المخصّصة.")
        } else {
            format!("Check {names}. Wathaeq could not calculate or validate these fields. Custom scripts do not run here.")
        };
        out.push(warning.as_str());
    }
    if form.second_copy {
        out.push(if rtl {
            "تُحذف نسخة أدوبي XFA من النموذج عند الحفظ لأنها ستبقى بالقيم القديمة."
        } else {
            "Saving drops the form's Adobe XFA copy, which would keep the old values."
        });
    }
    out.join(" ")
}

fn problem_text(problem: &FieldProblem, rtl: bool) -> String {
    match (problem, rtl) {
        (FieldProblem::ReadOnly, false) => "This field doesn't accept that value.".into(),
        (FieldProblem::ReadOnly, true) => "لا يقبل هذا الحقل هذه القيمة.".into(),
        (FieldProblem::Date(p), false) => {
            format!("Write a date here as {}.", write_date(p, 2027, 3, 25))
        }
        (FieldProblem::Date(p), true) => {
            format!(
                "اكتب التاريخ هنا بهذا الشكل: \u{2066}{}\u{2069}.",
                write_date(p, 2027, 3, 25)
            )
        }
        (FieldProblem::Number, false) => "Write a number here.".into(),
        (FieldProblem::Number, true) => "اكتب رقمًا هنا.".into(),
        (FieldProblem::TooLong(n), false) => format!("This field takes at most {n} characters."),
        (FieldProblem::TooLong(n), true) => format!("الحد الأقصى لعدد الأحرف في هذا الحقل: {n}."),
        (FieldProblem::Digits(n), false) => format!("This field needs {n} digits."),
        (FieldProblem::Digits(n), true) => format!("عدد الأرقام المطلوب في هذا الحقل: {n}."),
        (FieldProblem::Letter(c), false) => format!("“{c}” can't be written in this form."),
        (FieldProblem::Letter(c), true) => format!("لا يمكن كتابة «{c}» في هذا النموذج."),
    }
}

/// Why a field could not be made or changed. Names are left out: they may say too much on a
/// picture of the window.
fn design_text(problem: DesignProblem, rtl: bool) -> &'static str {
    match (problem, rtl) {
        (DesignProblem::Name, false) => {
            "Enter a name of up to 256 bytes, with words between the periods."
        }
        (DesignProblem::Name, true) => "أدخل اسمًا لا يزيد على 256 بايت، مع كلمة بين كل نقطتين.",
        (DesignProblem::Depth, false) => "Use at most 16 parts in a name.",
        (DesignProblem::Depth, true) => "استخدم 16 جزءًا على الأكثر في الاسم.",
        (DesignProblem::Taken, false) => "Another field already uses this name.",
        (DesignProblem::Taken, true) => "يستخدم حقل آخر هذا الاسم.",
        (DesignProblem::Group, false) => {
            "This name clashes with a group or with a field of another kind. Choose another name."
        }
        (DesignProblem::Group, true) => {
            "يتعارض هذا الاسم مع مجموعة أو مع حقل من نوع آخر. اختر اسمًا آخر."
        }
        (DesignProblem::Missing, false) => "There is no such field or option on this page.",
        (DesignProblem::Missing, true) => "لا يوجد حقل أو خيار كهذا في هذه الصفحة.",
        (DesignProblem::OptionNeeded, false) => {
            "This group has several buttons. Enter the option of one of them."
        }
        (DesignProblem::OptionNeeded, true) => "في هذه المجموعة عدة أزرار. أدخل خيار أحدها.",
        (DesignProblem::Option, false) => "Enter an option for this button. It can't be “Off”.",
        (DesignProblem::Option, true) => "أدخل خيارًا لهذا الزر. لا يمكن استخدام «Off».",
        (DesignProblem::OptionTaken, false) => "This group already has a button for that option.",
        (DesignProblem::OptionTaken, true) => "في هذه المجموعة زر لهذا الخيار.",
        (DesignProblem::Choices, false) => {
            "Enter the choices with commas between them, each only once."
        }
        (DesignProblem::Choices, true) => "أدخل الخيارات مفصولة بفواصل، كل خيار مرة واحدة.",
        (DesignProblem::MaxLength, false) => {
            "Enter the maximum length as a whole number above zero."
        }
        (DesignProblem::MaxLength, true) => "أدخل الحد الأقصى للأحرف رقمًا صحيحًا أكبر من صفر.",
        (DesignProblem::Description, false) => "Use a shorter description on one line.",
        (DesignProblem::Description, true) => "استخدم وصفًا أقصر في سطر واحد.",
        (DesignProblem::Position, false) => {
            "The field must be inside the page, with a width and a height."
        }
        (DesignProblem::Position, true) => "يجب أن يكون الحقل داخل الصفحة وله عرض وارتفاع.",
        (_, false) => "This form can't be changed here. Check the document's permissions.",
        (_, true) => "لا يمكن تغيير هذا النموذج هنا. تحقّق من أذونات المستند.",
    }
}

/// Say why a field was not made or changed: beside its name while the designer is open.
fn say_design(win: &ViewerWindow, words: &str) {
    let ui = win.global::<Forms>();
    ui.set_problem(words.into());
    ui.set_at_design(true);
    win.set_error_text(if ui.get_designing() { "" } else { words }.into());
}

/// The document did not take the change.
pub(crate) fn design_refused(win: &ViewerWindow, problem: DesignProblem) {
    say_design(win, design_text(problem, win.get_rtl()));
}

/// Digits of Arabic as those a number is read from.
fn plain_digits(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '٠'..='٩' => char::from(b'0' + (c as u32 - 0x660) as u8),
            '۰'..='۹' => char::from(b'0' + (c as u32 - 0x6f0) as u8),
            '٫' => '.',
            _ => c,
        })
        .collect()
}

/// The place in points: left, top, width and height.
fn place_from(text: &str) -> Option<Rect> {
    let digits = plain_digits(text);
    let numbers: Option<Vec<f32>> = digits
        .split_whitespace()
        .map(|n| n.parse::<f32>().ok().filter(|n| n.is_finite()))
        .collect();
    match numbers?[..] {
        [x, y, w, h] => Some(Rect { x, y, w, h }),
        _ => None,
    }
}

/// What was asked for in the designer belongs to the last document, and so does what was wrong.
pub(crate) fn reset_design(win: &ViewerWindow) {
    let ui = win.global::<Forms>();
    ui.set_problem("".into());
    ui.set_at_design(false);
    ui.set_design_kind(0);
    ui.set_design_name("".into());
    ui.set_design_about("".into());
    ui.set_design_choices("".into());
    ui.set_design_option("".into());
    ui.set_design_limit("".into());
    ui.set_design_left("36".into());
    ui.set_design_top("36".into());
    ui.set_design_width("144".into());
    ui.set_design_height("24".into());
    ui.set_design_required(false);
    ui.set_design_read_only(false);
    ui.set_design_multiline(false);
    ui.set_design_multiple(false);
    ui.set_design_editable(false);
}

/// What the designer asks for, from the number of its tool. `None` for a number it does not have.
fn design_tool(
    ui: &Forms<'_>,
    kind: i32,
    options: &str,
) -> Option<Result<FieldTool, DesignProblem>> {
    let option = options.trim();
    let choices = || {
        options
            .split([',', '،'])
            .map(|s| s.trim().to_string())
            .collect::<Vec<_>>()
    };
    let shape = match kind {
        0 => FieldShape::Text {
            multiline: ui.get_design_multiline(),
        },
        1 => FieldShape::Tick,
        2 => FieldShape::Combo {
            options: choices(),
            editable: ui.get_design_editable(),
        },
        3 => FieldShape::Date,
        4 => FieldShape::Signature,
        5 if option.is_empty() => return Some(Ok(FieldTool::Move)),
        5 => return Some(Ok(FieldTool::MoveOption(option.into()))),
        6 if option.is_empty() => return Some(Ok(FieldTool::Remove)),
        6 => return Some(Ok(FieldTool::RemoveOption(option.into()))),
        7 => FieldShape::Radio {
            option: option.into(),
        },
        8 => FieldShape::List {
            options: choices(),
            multiple: ui.get_design_multiple(),
        },
        _ => return None,
    };
    let limit = plain_digits(ui.get_design_limit().trim());
    let max_len = match kind {
        0 if !limit.is_empty() => match limit.parse::<usize>() {
            Ok(most) => Some(most),
            Err(_) => return Some(Err(DesignProblem::MaxLength)),
        },
        _ => None,
    };
    Some(Ok(FieldTool::Field(FieldDesign {
        shape,
        description: ui.get_design_about().trim().into(),
        required: ui.get_design_required(),
        read_only: ui.get_design_read_only(),
        max_len,
    })))
}

fn import_summary(report: &wathaeq_core::forms::exchange::Report, rtl: bool) -> String {
    use std::fmt::Write;
    use wathaeq_core::forms::exchange::Rejection;
    let count = report.changed;
    let mut summary = if rtl {
        format!("عدد الحقول التي تغيّرت: {count}")
    } else {
        format!("Fields changed: {count}")
    };
    if !report.rejected.is_empty() {
        summary.push_str(if rtl {
            "\n\nتعذّر استيراد الحقول التالية"
        } else {
            "\n\nThese fields could not be imported"
        });
    }
    for (name, why) in &report.rejected {
        let explanation = match (why, rtl) {
            (Rejection::Unknown, false) => "Field not found.".into(),
            (Rejection::Unknown, true) => "الحقل غير موجود.".into(),
            (Rejection::Ambiguous, false) => "The field name is repeated.".into(),
            (Rejection::Ambiguous, true) => "اسم الحقل مكرّر.".into(),
            (Rejection::Choice, false) => "The value is not an allowed choice.".into(),
            (Rejection::Choice, true) => "القيمة ليست من الخيارات المسموح بها.".into(),
            (Rejection::SameWords, false) => "Several buttons have this option.".into(),
            (Rejection::SameWords, true) => "هذا الخيار مشترك بين عدة أزرار.".into(),
            (Rejection::Type, false) => "The value does not match the field type.".into(),
            (Rejection::Type, true) => "القيمة لا تناسب نوع الحقل.".into(),
            (Rejection::Field(FieldProblem::ReadOnly), false) => "This field is read-only.".into(),
            (Rejection::Field(FieldProblem::ReadOnly), true) => "هذا الحقل للقراءة فقط.".into(),
            (Rejection::Field(problem), _) => problem_text(problem, rtl),
        };
        let name = name.replace(['\r', '\n'], " ");
        let _ = write!(summary, "\n\u{2068}{name}\u{2069} — {explanation}");
    }
    summary
}

/// Said before the first change to a form with a second copy.
pub(crate) fn copy_warning(rtl: bool) -> &'static str {
    if rtl {
        "في هذا النموذج نسخة إضافية لبرامج أدوبي (XFA). تعبئته هنا تحذف تلك النسخة لأنها ستبقى بالقيم القديمة."
    } else {
        "This form also holds a copy for Adobe programs (XFA). Filling it in here removes that copy, which would keep the old values."
    }
}

/// Whether the field takes this value. Says why when it does not.
pub(crate) fn fits(desk: &Desk, win: &ViewerWindow, action: &Action) -> bool {
    let Action::Fill(id, value) = action else {
        return true;
    };
    let checked = desk
        .parts
        .state
        .borrow()
        .edit
        .check_field(*id, value, font());
    if let Ok(Err(problem)) = checked {
        let ui = win.global::<Forms>();
        ui.set_problem(problem_text(&problem, win.get_rtl()).into());
        ui.set_at_design(false);
        ui.set_bar(true);
        return false;
    }
    true
}

/// Show what the document holds again, instead of what was typed.
pub(crate) fn put_back(win: &ViewerWindow, session: &mut Session) {
    session.forms.edited = None;
    sync(win, session);
}

/// Show the session's form in the window. Called after every edit, undo and redo.
pub(crate) fn sync(win: &ViewerWindow, session: &mut Session) {
    if !win.get_can_save() {
        return;
    }
    let ui = win.global::<Forms>();
    let rtl = win.get_rtl();
    session.form();
    let notice = session.edit.fill_notice();
    let form = &session.forms.form;
    let available = !form.order.is_empty() && !notice.is_refusal();
    ui.set_note(note(form, notice, rtl).into());
    ui.set_available(available);
    if !available {
        for model in session.forms.boxes.borrow().values() {
            super::markup::sync_rows(model, Vec::new());
        }
        session.forms.focused = None;
        ui.set_focused(-1);
        ui.set_menu(false);
        return;
    }
    ui.set_missing(missing_text(session.missing().count(), rtl).into());
    let mut fresh = session.form_boxes();
    let models = Rc::clone(&session.forms.boxes);
    let mut added = false;
    for (page, model) in models.borrow().iter() {
        super::markup::sync_rows(model, fresh.remove(page).unwrap_or_default());
    }
    for (page, rows) in fresh {
        models
            .borrow_mut()
            .insert(page, Rc::new(VecModel::from(rows)));
        added = true;
    }
    if added {
        ui.set_version(ui.get_version().wrapping_add(1));
    }
    show_focused(win, session);
}

/// Show the value and choices of the field being filled in.
fn show_focused(win: &ViewerWindow, session: &mut Session) {
    let ui = win.global::<Forms>();
    let Some((field, _)) = session.forms.focused.and_then(|p| session.field_at(p)) else {
        ui.set_focused(-1);
        ui.set_menu(false);
        return;
    };
    // Text typed since then is only on the screen, so it is never replaced.
    let shown = Some((field.id, field.text.clone()));
    if (shown != session.forms.edited || !typed(field)) && ui.get_draft() != field.text.as_str() {
        ui.set_draft(field.text.as_str().into());
    }
    let chosen = |i: usize| match field.kind {
        FieldKind::List => field.items.contains(&i),
        _ => field.options[i] == field.text,
    };
    let rows: Vec<FormOption> = if matches!(field.kind, FieldKind::List | FieldKind::Combo) {
        field
            .options
            .iter()
            .enumerate()
            .map(|(i, text)| FormOption {
                text: text.as_str().into(),
                chosen: chosen(i),
            })
            .collect()
    } else {
        Vec::new()
    };
    let model = ui.get_options();
    match model.as_any().downcast_ref::<VecModel<FormOption>>() {
        Some(model) => super::markup::sync_rows(model, rows),
        None => ui.set_options(Rc::new(VecModel::from(rows)).into()),
    }
    ui.set_multiple(field.multiple);
    if let FieldFormat::Date(pattern) = &field.format {
        let (y, m, d) = read_date(pattern, &field.text).unwrap_or_else(|| {
            let (y, m, d) = super::markup::today();
            (y, m, d)
        });
        ui.set_year(y);
        ui.set_month(m as i32);
        ui.set_day(d as i32);
    }
    ui.set_focused(session.forms.focused.map_or(-1, |p| p as i32));
    session.forms.edited = shown;
}

/// Put a value into a field, or clear the form. Runs once any question is answered.
pub(crate) fn run(desk: &Desk, win: &ViewerWindow, action: &Action) -> bool {
    let rtl = win.get_rtl();
    let ui = win.global::<Forms>();
    let mut s = desk.parts.state.borrow_mut();
    let result = match action {
        Action::Fill(id, value) => s.edit.fill_field(*id, value.clone(), font()),
        Action::ClearForm => s.edit.clear_form(font()).map(Ok),
        Action::ImportData(bytes) => {
            match wathaeq_core::forms::exchange::import(&mut s.edit, bytes, font()) {
                Ok(report) => {
                    let summary = import_summary(&report, rtl);
                    if report.rejected.is_empty() {
                        win.set_status(summary.into());
                    } else {
                        ui.set_report(summary.into());
                    }
                    s.forms.edited = None;
                    Ok(Ok(report.changed != 0))
                }
                Err(_) => {
                    win.set_error_text(
                        if rtl {
                            "تعذّر استيراد البيانات. اختر ملف XFDF أو FDF صالحًا."
                        } else {
                            "Could not import data. Choose a valid XFDF or FDF file."
                        }
                        .into(),
                    );
                    return false;
                }
            }
        }
        _ => return false,
    };
    match result {
        Ok(Ok(changed)) => {
            ui.set_problem("".into());
            win.set_error_text("".into());
            // The field shows the value as it was understood.
            let open = s
                .forms
                .focused
                .and_then(|p| s.field_at(p))
                .map(|(f, _)| f.id);
            if matches!(action, Action::Fill(id, _) if open == Some(*id)) {
                s.forms.edited = None;
            }
            if changed {
                (desk.parts.refresh)(win, &mut s);
            } else {
                show_focused(win, &mut s);
            }
            true
        }
        Ok(Err(problem)) => {
            ui.set_problem(problem_text(&problem, rtl).into());
            ui.set_at_design(false);
            ui.set_bar(true);
            false
        }
        Err(err) => {
            drop(s);
            win.set_error_text(
                if rtl {
                    "تعذّرت تعبئة هذا الملف.".to_string()
                } else {
                    format!("This file couldn't be filled in ({err}).")
                }
                .into(),
            );
            false
        }
    }
}

/// Everything the boxes on the page can ask for.
pub(crate) struct Filler {
    desk: Rc<Desk>,
    /// Focus is moving, so losing it is not leaving the form.
    moving: Cell<bool>,
    /// The field that was left last.
    left: Cell<Option<usize>>,
}

impl Filler {
    fn window(&self) -> Option<ViewerWindow> {
        self.desk.weak.upgrade()
    }

    fn fill(&self, place: usize, value: FieldValue) -> bool {
        let id = {
            let s = self.desk.parts.state.borrow();
            s.field_at(place).map(|(f, _)| f.id)
        };
        id.is_some_and(|id| self.desk.request(Action::Fill(id, value)))
    }

    /// Keep what was typed into the field being filled in.
    pub(crate) fn commit(&self) -> bool {
        let Some(win) = self.window() else {
            return true;
        };
        let ui = win.global::<Forms>();
        let draft = ui.get_draft().to_string();
        let place = {
            let s = self.desk.parts.state.borrow();
            s.forms.focused.filter(|p| {
                s.field_at(*p)
                    .is_some_and(|(f, _)| typed(f) && f.text != draft)
            })
        };
        match place {
            Some(place) => self.fill(place, FieldValue::Text(draft)),
            None => {
                ui.set_problem("".into());
                true
            }
        }
    }

    /// Keep what was typed, or put the keyboard back where it can be corrected.
    pub(crate) fn settle(&self) -> bool {
        let done = self.commit();
        if let Some(win) = self.window().filter(|_| !done) {
            let ui = win.global::<Forms>();
            ui.set_again(ui.get_again().wrapping_add(1));
        }
        done
    }

    fn focus(&self, place: Option<usize>) -> bool {
        let Some(win) = self.window() else {
            return false;
        };
        // Someone who clicked elsewhere is not pulled back.
        let done = if place.is_some() {
            self.settle()
        } else {
            self.commit()
        };
        if !done {
            return false;
        }
        let ui = win.global::<Forms>();
        ui.set_menu(false);
        ui.set_resumed(false);
        self.moving.set(true);
        let jump = {
            let mut s = self.desk.parts.state.borrow_mut();
            s.forms.focused = place;
            let first = place.and_then(|p| s.field_at(p)).map_or(-1, |(f, _)| {
                let at = match f.kind {
                    FieldKind::List => f.items.first().copied(),
                    _ => f.options.iter().position(|o| *o == f.text),
                };
                at.map_or(-1, |i| i as i32)
            });
            ui.set_cursor(first);
            show_focused(&win, &mut s);
            place
                .and_then(|p| s.field_at(p))
                .and_then(|(f, w)| s.box_rect(f, w))
                .filter(|(page, _)| !s.visible_pages.contains(page))
        };
        if let Some((page, r)) = jump {
            win.invoke_jump(page as i32, r.y);
        }
        self.moving.set(false);
        true
    }

    fn go(&self, by: i32) -> bool {
        let Some(win) = self.window() else {
            return false;
        };
        let next = {
            let s = self.desk.parts.state.borrow();
            let count = s.forms.form.order.len();
            match s.forms.focused {
                Some(p) => p.checked_add_signed(by as isize).filter(|n| *n < count),
                // Start with the page being read.
                None => {
                    let page = (win.get_current_page().max(1) - 1) as usize;
                    s.forms.form.order.iter().position(|(f, w)| {
                        s.forms.form.fields[*f].widgets[*w]
                            .page
                            .is_some_and(|p| p >= page)
                    })
                }
            }
        };
        match next {
            // Stay on a value that does not fit, with the reason shown.
            Some(place) => {
                self.focus(Some(place));
                true
            }
            None => !self.focus(None),
        }
    }

    fn choose(&self, option: usize) {
        let value = {
            let s = self.desk.parts.state.borrow();
            let Some(place) = s.forms.focused else { return };
            let Some((f, _)) = s.field_at(place) else {
                return;
            };
            let Some(text) = f.options.get(option) else {
                return;
            };
            let value = if f.kind == FieldKind::List {
                let mut items = f.items.clone();
                match items.iter().position(|i| *i == option) {
                    Some(at) if f.multiple => {
                        items.remove(at);
                    }
                    _ if f.multiple => items.push(option),
                    _ => items = vec![option],
                }
                FieldValue::Items(items)
            } else {
                FieldValue::Text(text.clone())
            };
            (place, value)
        };
        if let Some(win) = self.window() {
            win.global::<Forms>().set_cursor(option as i32);
        }
        self.fill(value.0, value.1);
    }

    /// Move to an option, which also chooses it unless several can be chosen.
    fn step_to(&self, option: usize) {
        let Some(win) = self.window() else { return };
        let ui = win.global::<Forms>();
        ui.set_cursor(option as i32);
        if !ui.get_multiple() {
            self.choose(option);
        }
    }

    fn set_date(&self, year: i32, month: u32, day: u32) {
        let filled = {
            let s = self.desk.parts.state.borrow();
            let Some(place) = s.forms.focused else { return };
            match s.field_at(place).map(|(f, _)| &f.format) {
                Some(FieldFormat::Date(p)) => (place, write_date(p, year, month, day)),
                _ => return,
            }
        };
        self.fill(filled.0, FieldValue::Text(filled.1));
    }
}

/// Days from 1970 of a date, and back (Howard Hinnant's algorithms).
fn days_from(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn month_length(y: i32, m: u32) -> u32 {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    (days_from(ny, nm, 1) - days_from(y, m, 1)) as u32
}

fn moved(date: (i32, u32, u32), days: i32, months: i32) -> (i32, u32, u32) {
    let (y, m, d) = date;
    if months != 0 {
        let at = y * 12 + m as i32 - 1 + months;
        let (y, m) = (at.div_euclid(12), at.rem_euclid(12) as u32 + 1);
        return (y.clamp(1, 9999), m, d.min(month_length(y, m)));
    }
    let next = super::markup::civil(days_from(y, m, d) + i64::from(days));
    if (1..=9999).contains(&next.0) {
        next
    } else {
        date
    }
}

fn month(y: i32, m: i32, rtl: bool) -> FormMonth {
    const EN: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const AR: [&str; 12] = [
        "يناير",
        "فبراير",
        "مارس",
        "أبريل",
        "مايو",
        "يونيو",
        "يوليو",
        "أغسطس",
        "سبتمبر",
        "أكتوبر",
        "نوفمبر",
        "ديسمبر",
    ];
    let m = m.clamp(1, 12) as u32;
    let y = y.clamp(1, 9999);
    let names = if rtl { AR } else { EN };
    FormMonth {
        title: format!("{} {y}", names[m as usize - 1]).into(),
        // 1970 began on a Thursday; the week starts on Sunday.
        first: (days_from(y, m, 1) + 4).rem_euclid(7) as i32,
        days: month_length(y, m) as i32,
    }
}

/// Keep words that do not fit their field until this file shows again.
pub(crate) fn set_aside(win: &ViewerWindow, session: &mut Session) {
    let words = win.global::<Forms>().get_draft().to_string();
    let place = session.forms.focused.filter(|p| {
        session
            .field_at(*p)
            .is_some_and(|(f, _)| typed(f) && f.text != words)
    });
    session.forms.aside = place.map(|place| (place, words));
}

impl Session {
    /// Whether words that do not fit their field wait for this file to show again.
    pub(crate) fn has_words_aside(&self) -> bool {
        self.forms.aside.is_some()
    }
}

/// Wire the form of `win` to its session.
pub(crate) fn bind(win: &ViewerWindow, desk: &Rc<Desk>, can_save: bool) -> Rc<Filler> {
    let filler = Rc::new(Filler {
        desk: Rc::clone(desk),
        moving: Cell::new(false),
        left: Cell::new(None),
    });
    if !can_save {
        return filler;
    }
    let ui = win.global::<Forms>();
    ui.set_options(Rc::new(VecModel::<FormOption>::default()).into());
    ui.on_month_of(month);
    ui.set_report("".into());
    let f = Rc::clone(&filler);
    ui.on_exchange(move |export, path| {
        use wathaeq_core::forms::exchange::{self, Format};
        let Some(win) = f.window() else { return };
        if !f.settle()
            || !f.desk.parts.state.borrow().pending.borrow().is_empty()
            || f.desk
                .parts
                .installing
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let path = std::path::Path::new(path.as_str());
        let rtl = win.get_rtl();
        if export {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let format = match ext.as_str() {
                "xfdf" => Some(Format::Xfdf),
                "fdf" => Some(Format::Fdf),
                "csv" => Some(Format::Csv),
                _ => None,
            };
            let state = f.desk.parts.state.borrow();
            let bytes = format.and_then(|kind| exchange::export(&state.edit, kind).ok());
            if bytes.is_some_and(|bytes| wathaeq_core::write_atomic(path, &bytes).is_ok()) {
                win.set_error_text("".into());
                win.set_status(
                    if rtl {
                        "صُدّرت بيانات النموذج."
                    } else {
                        "Form data exported."
                    }
                    .into(),
                );
                return;
            }
        } else {
            let limits = wathaeq_core::Limits {
                max_input_bytes: exchange::MAX_BYTES,
                ..Default::default()
            };
            if let Ok(bytes) = super::read_bounded_local_file(path, limits) {
                f.desk.request(Action::ImportData(bytes.into()));
                return;
            }
        }
        win.set_error_text(
            if rtl {
                "تعذّر نقل بيانات النموذج. تحقّق من الأذونات واستخدم XFDF أو FDF. يتوفر CSV للتصدير فقط."
            } else {
                "Could not transfer form data. Check permissions and use XFDF or FDF. CSV is for export only."
            }
            .into(),
        );
    });
    let f = Rc::clone(&filler);
    ui.on_design(move |kind, name, options, position| {
        let Some(win) = f.window() else { return };
        let ui = win.global::<Forms>();
        ui.set_problem("".into());
        ui.set_at_design(false);
        let Some(tool) = design_tool(&ui, kind, &options) else {
            return;
        };
        let page = (win.get_current_page() - 1).max(0) as usize;
        let place = place_from(&position);
        // Numbers and switches only: names, descriptions and options belong to the document.
        tracing::info!(
            page,
            kind,
            hierarchical = name.contains('.'),
            depth = name.split('.').count(),
            options_count = match &tool {
                Ok(FieldTool::Field(FieldDesign {
                    shape: FieldShape::List { options, .. } | FieldShape::Combo { options, .. },
                    ..
                })) => options.len(),
                Ok(FieldTool::Field(FieldDesign {
                    shape: FieldShape::Radio { .. },
                    ..
                })) => 1,
                _ => 0,
            },
            required = ui.get_design_required(),
            read_only = ui.get_design_read_only(),
            multiline = ui.get_design_multiline(),
            multiple = ui.get_design_multiple(),
            editable = ui.get_design_editable(),
            has_max_len = !ui.get_design_limit().trim().is_empty(),
            valid_settings = tool.is_ok(),
            valid_place = place.is_some(),
            rtl = win.get_rtl(),
            "asked for a change to the form layout"
        );
        let tool = match tool {
            Ok(tool) => tool,
            Err(problem) => return design_refused(&win, problem),
        };
        let rect = match place {
            Some(rect) => rect,
            // What goes needs no place.
            None if kind == 6 => Rect {
                x: 0.,
                y: 0.,
                w: 0.,
                h: 0.,
            },
            None => {
                return say_design(
                    &win,
                    if win.get_rtl() {
                        "أدخل المسافة من اليسار ومن الأعلى ثم العرض والارتفاع بالنقاط."
                    } else {
                        "Enter left, top, width and height in points."
                    },
                );
            }
        };
        if f.commit() {
            f.focus(None);
            f.desk
                .request(Action::Design(page, name.to_string(), tool, rect));
        }
    });
    let boxes = Rc::clone(&desk.parts.state.borrow().forms.boxes);
    ui.on_boxes(move |page, _| {
        let page = page.max(0) as usize;
        match boxes.borrow().get(&page) {
            Some(model) => Rc::clone(model).into(),
            None => Rc::new(VecModel::default()).into(),
        }
    });
    ui.on_is_letter(|text| {
        // Arrows and the like come as private characters.
        text.chars().any(|c| {
            c == '\n' || c == '\r' || !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(&c)
        })
    });
    let f = Rc::clone(&filler);
    ui.on_focus(move |place| {
        f.focus(usize::try_from(place).ok());
    });
    let f = Rc::clone(&filler);
    ui.on_go(move |by| f.go(by));
    let f = Rc::clone(&filler);
    ui.on_commit(move || f.commit());
    let f = Rc::clone(&filler);
    ui.on_revert(move || {
        let Some(win) = f.window() else { return };
        {
            let mut s = f.desk.parts.state.borrow_mut();
            s.forms.edited = None;
            show_focused(&win, &mut s);
        }
        f.focus(None);
        win.invoke_focus_viewer();
    });
    let f = Rc::clone(&filler);
    ui.on_leave(move |place| {
        let still = usize::try_from(place).ok() == f.desk.parts.state.borrow().forms.focused;
        if still && !f.moving.get() {
            f.left.set(usize::try_from(place).ok());
            f.focus(None);
        }
    });
    let f = Rc::clone(&filler);
    ui.on_resume(move || {
        let place = f.left.get();
        let there = place.is_some_and(|p| f.desk.parts.state.borrow().field_at(p).is_some());
        if there && f.focus(place) {
            if let Some(win) = f.window() {
                win.global::<Forms>().set_resumed(true);
            }
        }
    });
    let f = Rc::clone(&filler);
    ui.on_toggle(move |place| {
        let Ok(place) = usize::try_from(place) else {
            return;
        };
        let on = {
            let s = f.desk.parts.state.borrow();
            let Some((field, widget)) = s.field_at(place) else {
                return;
            };
            (!is_on(field, widget)).then_some(widget)
        };
        let Some(win) = f.window() else { return };
        // Pressing a button that must stay on changes nothing, and is no mistake.
        f.fill(place, FieldValue::On(on));
        if on.is_none() {
            win.global::<Forms>().set_problem("".into());
        }
    });
    let f = Rc::clone(&filler);
    ui.on_choose(move |option| {
        if let Ok(option) = usize::try_from(option) {
            f.choose(option);
        }
    });
    let f = Rc::clone(&filler);
    ui.on_step(move |by| {
        let Some(win) = f.window() else { return };
        let ui = win.global::<Forms>();
        let count = ui.get_options().row_count() as i32;
        if count > 0 {
            f.step_to((ui.get_cursor() + by).clamp(0, count - 1) as usize);
        }
    });
    let f = Rc::clone(&filler);
    ui.on_find(move |letter| {
        let Some(win) = f.window() else { return };
        let ui = win.global::<Forms>();
        let options = ui.get_options();
        let letter = letter.to_lowercase();
        let count = options.row_count();
        let start = (ui.get_cursor() + 1).max(0) as usize;
        let found = (0..count).map(|i| (start + i) % count).find(|i| {
            options
                .row_data(*i)
                .is_some_and(|o| o.text.trim_start().to_lowercase().starts_with(&letter))
        });
        if let Some(i) = found {
            f.step_to(i);
        }
    });
    let f = Rc::clone(&filler);
    ui.on_move_date(move |days, months| {
        let Some(win) = f.window() else { return };
        // Start from what is typed, if it is a date already.
        if !f.commit() {
            return;
        }
        let ui = win.global::<Forms>();
        let empty = ui.get_draft().is_empty();
        let now = (ui.get_year(), ui.get_month() as u32, ui.get_day() as u32);
        let (y, m, d) = if empty { now } else { moved(now, days, months) };
        f.set_date(y, m, d);
    });
    let f = Rc::clone(&filler);
    ui.on_pick_day(move |day| {
        let Some(win) = f.window() else { return };
        let ui = win.global::<Forms>();
        f.set_date(
            ui.get_year(),
            ui.get_month() as u32,
            day.clamp(1, 31) as u32,
        );
    });
    let f = Rc::clone(&filler);
    ui.on_next_missing(move || {
        let next = {
            let s = f.desk.parts.state.borrow();
            let from = s.forms.focused.map_or(0, |p| p + 1);
            let next = s
                .missing()
                .find(|p| *p >= from)
                .or_else(|| s.missing().next());
            next
        };
        if next.is_some() {
            f.focus(next);
        }
    });
    let f = Rc::clone(&filler);
    ui.on_clear(move || {
        let Some(win) = f.window() else { return };
        // What is being typed goes too, so it need not fit its field.
        {
            let mut s = f.desk.parts.state.borrow_mut();
            s.forms.edited = None;
            show_focused(&win, &mut s);
            s.forms.focused = None;
        }
        let ui = win.global::<Forms>();
        ui.set_focused(-1);
        ui.set_menu(false);
        ui.set_problem("".into());
        f.desk.request(Action::ClearForm);
    });
    let mut s = desk.parts.state.borrow_mut();
    // Nobody is typing yet. A file that shows again must not take the words in the field for its
    // own, because they were typed in another file.
    s.forms.focused = None;
    s.forms.edited = None;
    sync(win, &mut s);
    // Only the words that were typed in this file come back.
    if let Some((place, words)) = s.forms.aside.take() {
        if s.field_at(place).is_some_and(|(f, _)| typed(f)) {
            s.forms.focused = Some(place);
            show_focused(win, &mut s);
            ui.set_draft(words.into());
        }
    }
    drop(s);
    filler
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_and_moves_follow_the_calendar() {
        let m = month(2027, 3, false);
        assert_eq!((m.title.as_str(), m.first, m.days), ("March 2027", 1, 31));
        assert_eq!(month(2028, 2, true).days, 29);
        assert_eq!(moved((2027, 12, 31), 1, 0), (2028, 1, 1));
        assert_eq!(moved((2027, 3, 31), 0, -1), (2027, 2, 28));
        assert_eq!(moved((2027, 1, 15), 0, -1), (2026, 12, 15));
        assert_eq!(moved((1, 1, 1), -1, 0), (1, 1, 1));
    }

    #[test]
    fn the_bar_counts_in_both_languages() {
        assert_eq!(missing_text(0, true), "");
        assert_eq!(missing_text(1, false), "1 required field is empty.");
        assert_eq!(missing_text(2, true), "بقي حقلان مطلوبان.");
        assert_eq!(missing_text(5, true), "بقيت 5 حقول مطلوبة.");
    }
}
