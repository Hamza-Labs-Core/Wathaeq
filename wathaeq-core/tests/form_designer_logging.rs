// SPDX-License-Identifier: MPL-2.0
//! The log tells what was done to a form, never what the form says.
#![cfg(feature = "write-text")]

use std::fmt::{Debug, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use wathaeq_core::{
    create, EditSession, FieldDesign, FieldShape, FieldTool, FieldValue, Limits, PageSize, Rect,
    SaveMode,
};

/// Whether an event is wanted is remembered for the whole program, so one test at a time decides.
static ALONE: Mutex<()> = Mutex::new(());

/// Everything that is logged, at every level, as lines of text.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<String>>);

impl Log {
    fn text(&self) -> MutexGuard<'_, String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Line(String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        let _ = write!(self.0, " {}={value:?}", field.name());
    }
}

impl Subscriber for Log {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, span: &Attributes<'_>) -> Id {
        let mut line = Line(span.metadata().name().into());
        span.record(&mut line);
        self.text().push_str(&(line.0 + "\n"));
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, values: &Record<'_>) {
        let mut line = Line(String::new());
        values.record(&mut line);
        self.text().push_str(&(line.0 + "\n"));
    }
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        let mut line = Line(format!("{} {}", meta.level(), meta.target()));
        event.record(&mut line);
        self.text().push_str(&(line.0 + "\n"));
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// What is logged while `work` runs.
fn logged(work: impl FnOnce()) -> String {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let log = Log::default();
    tracing::subscriber::with_default(log.clone(), || {
        // Another test may have met these events when nobody listened.
        tracing::callsite::rebuild_interest_cache();
        work();
    });
    tracing::callsite::rebuild_interest_cache();
    let text = log.text().clone();
    text
}

fn font() -> Arc<[u8]> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../wathaeq-slint/tests/NotoNaskhArabic.ttf");
    std::fs::read(path).unwrap().into()
}

fn blank() -> EditSession {
    let limits = Limits::standalone();
    let bytes = create::blank(2, PageSize::Letter, limits).unwrap();
    EditSession::open(bytes, limits).unwrap()
}

fn place(row: usize) -> Rect {
    Rect {
        x: 40.,
        y: 20. + 60. * row as f32,
        w: 200.,
        h: 50.,
    }
}

/// The one line of the log with all of these.
fn line<'a>(log: &'a str, wanted: &[&str]) -> &'a str {
    let mut found = log
        .lines()
        .filter(|line| wanted.iter().all(|w| line.contains(w)));
    let first = found
        .next()
        .unwrap_or_else(|| panic!("no {wanted:?} in\n{log}"));
    assert!(found.next().is_none(), "{wanted:?} twice in\n{log}");
    first
}

const CANARIES: [&str; 12] = [
    "patientCanary",
    "diagnosisCanary",
    "descriptionCanary",
    "choiceCanary",
    "valueCanary",
    "refusedCanary",
    "المريض",
    "التشخيص",
    "وصف سرّي",
    "خيار سرّي",
    "قيمة سرّية",
    "مرفوض",
];

fn assert_private(log: &str) {
    assert!(!log.is_empty());
    for canary in CANARIES {
        assert!(!log.contains(canary), "{canary} in\n{log}");
        // Not in the way Rust writes other letters either.
        let escaped: String = canary.chars().flat_map(char::escape_unicode).collect();
        assert!(!log.contains(&escaped), "{canary} in\n{log}");
    }
}

#[test]
fn designing_a_form_logs_numbers_and_never_words() {
    let log = logged(|| {
        let mut edit = blank();
        let mut row = 0;
        let mut make = |edit: &mut EditSession, name: &str, design: FieldDesign, rtl: bool| {
            edit.design_field(0, name, FieldTool::Field(design), place(row), rtl)
                .unwrap();
            row += 1;
        };
        make(
            &mut edit,
            "patientCanary.diagnosisCanary",
            FieldDesign {
                description: "descriptionCanary".into(),
                required: true,
                max_len: Some(40),
                ..FieldDesign::new(FieldShape::Text { multiline: true })
            },
            false,
        );
        for option in ["choiceCanary", "خيار سرّي"] {
            let design = FieldDesign {
                description: "وصف سرّي".into(),
                ..FieldDesign::new(FieldShape::Radio {
                    option: option.into(),
                })
            };
            make(&mut edit, "المريض.الحالة.التشخيص", design, true);
        }
        make(
            &mut edit,
            "listCanary",
            FieldDesign {
                read_only: true,
                ..FieldDesign::new(FieldShape::List {
                    options: vec!["choiceCanary".into(), "خيار سرّي".into(), "x".into()],
                    multiple: true,
                })
            },
            false,
        );
        make(
            &mut edit,
            "comboCanary",
            FieldDesign::new(FieldShape::Combo {
                options: vec!["choiceCanary".into(), "خيار سرّي".into()],
                editable: true,
            }),
            false,
        );
        for (label, value) in [
            ("descriptionCanary", "valueCanary"),
            ("comboCanary", "قيمة سرّية"),
        ] {
            let form = edit.form();
            let id = form.fields.iter().find(|f| f.label == label).unwrap().id;
            edit.fill_field(id, FieldValue::Text(value.into()), &font())
                .unwrap()
                .unwrap();
        }
        let group = "المريض.الحالة.التشخيص";
        for (name, tool) in [
            ("patientCanary.diagnosisCanary", FieldTool::Move),
            (group, FieldTool::MoveOption("choiceCanary".into())),
            (group, FieldTool::RemoveOption("خيار سرّي".into())),
            (group, FieldTool::Remove),
        ] {
            edit.design_field(0, name, tool, place(10), true).unwrap();
        }
        edit.save_bytes(SaveMode::Incremental).unwrap();
    });
    assert_private(&log);
    assert!(!log.contains("listCanary") && !log.contains("comboCanary"));

    let made = "updated PDF form layout";
    let text = line(&log, &[made, "action=\"create\"", "kind=\"text\""]);
    for part in [
        "INFO wathaeq_core",
        " page=0",
        " hierarchical=true",
        " depth=2",
        " options_count=0",
        " required=true",
        " read_only=false",
        " multiline=true",
        " multiple=false",
        " editable=false",
        " has_max_len=true",
        " rtl=false",
    ] {
        assert!(text.contains(part), "no {part} in {text}");
    }
    let radio = |line: &&str| {
        line.contains(made)
            && line.contains("action=\"create\"")
            && line.contains("kind=\"radio\"")
            && line.contains(" depth=3")
            && line.contains(" rtl=true")
    };
    assert_eq!(log.lines().filter(radio).count(), 2, "{log}");
    line(
        &log,
        &[made, "kind=\"list\"", " options_count=3", " multiple=true"],
    );
    line(
        &log,
        &[made, "kind=\"combo\"", " options_count=2", " editable=true"],
    );
    for action in ["move", "move_option", "remove_option", "remove"] {
        line(&log, &[made, &format!("action=\"{action}\"")]);
    }
}

#[test]
fn refusing_a_field_logs_the_reason_and_never_words() {
    let log = logged(|| {
        let mut edit = blank();
        let radio = |option: &str| {
            FieldTool::Field(FieldDesign::new(FieldShape::Radio {
                option: option.into(),
            }))
        };
        edit.design_field(
            0,
            "patientCanary.مرفوض",
            radio("choiceCanary"),
            place(0),
            false,
        )
        .unwrap();
        for (name, tool) in [
            ("patientCanary.مرفوض", radio("choiceCanary")),
            ("patientCanary.مرفوض.refusedCanary", radio("choiceCanary")),
            ("refusedCanary..مرفوض", FieldTool::Text),
            ("refusedCanary", FieldTool::Remove),
        ] {
            let error = edit
                .design_field(0, name, tool, place(1), false)
                .unwrap_err();
            // What is said about the error can end in a log as well.
            assert_private(&format!("{error} {error:?}"));
        }
    });
    assert_private(&log);
    let refused = "refused PDF form layout";
    for reason in ["OptionTaken", "Group", "Name", "Missing"] {
        line(&log, &[refused, &format!("reason={reason}")]);
    }
}
