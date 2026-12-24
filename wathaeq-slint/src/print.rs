// SPDX-License-Identifier: MPL-2.0
//! Printing and "Save as PDF": the pages of the document, with what is not
//! saved yet, one or more to a side or as a booklet.
use crate::{Session, ViewerWindow};
use maktab_kit::print::{
    session::{Config, Extra, Outcome, Printers, System},
    setup::{Orientation, Scale},
    system::Sides,
    Cancel, Error, Printout, Result, Setup, Source,
};
use slint::ComponentHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wathaeq_core::print::{
    arrange, may_print, reads_rtl, write_sheets, Arrangement, Faces, SheetOptions,
};
use wathaeq_core::{Document, PrintScale};

/// What the desktop does for the print window. Tests bring their own, so that
/// nothing reaches a real printer.
#[derive(Clone, Copy)]
pub struct Desktop {
    /// Asks where to save a PDF, in Arabic or English, starting from this path.
    pub save_pdf: fn(&Path, bool) -> Option<PathBuf>,
    /// Where the printers are.
    pub printers: fn() -> Arc<dyn Printers>,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            save_pdf: maktab_kit::print::ask_for_pdf,
            printers: || Arc::new(System),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    All,
    Current,
    Chosen,
}

const LAYOUTS: [Arrangement; 9] = [
    Arrangement::Single,
    Arrangement::Several(2),
    Arrangement::Several(4),
    Arrangement::Several(6),
    Arrangement::Several(9),
    Arrangement::Several(16),
    Arrangement::Booklet(Faces::Both),
    Arrangement::Booklet(Faces::Fronts),
    Arrangement::Booklet(Faces::Backs),
];

/// The document as it was when the print window opened.
pub struct Paper {
    doc: Arc<Document>,
    title: String,
    current: usize,
    chosen: Vec<usize>,
    what: Vec<What>,
}

impl Paper {
    /// The document of this session, of which the page `current` is on screen.
    pub fn new(session: &Session, current: usize) -> Self {
        let doc = Arc::clone(session.document());
        let name = Path::new(session.title());
        let title = match name.extension() {
            Some(end) if end.eq_ignore_ascii_case("pdf") => name.file_stem(),
            _ => name.file_name(),
        };
        let count = doc.page_count();
        let mut chosen = session.selected_organizer_pages();
        chosen.retain(|&page| page < count);
        let mut what = vec![What::All];
        if count > 1 {
            what.push(What::Current);
            if !chosen.is_empty() {
                what.push(What::Chosen);
            }
        }
        Self {
            title: title.unwrap_or_default().to_string_lossy().into_owned(),
            current: current.min(count.saturating_sub(1)),
            doc,
            chosen,
            what,
        }
    }

    /// Whether the author of the document lets it be printed.
    pub fn allowed(&self) -> bool {
        may_print(&self.doc)
    }

    /// The name offered for a saved PDF: not that of the document, which has
    /// links, form fields and signatures that paper has not.
    pub fn suggested(&self, arabic: bool) -> PathBuf {
        let what = if arabic { "طباعة" } else { "print" };
        format!("{} ({what}).pdf", self.title).into()
    }

    /// What the print window offers.
    pub fn config(&self, arabic: bool) -> Config {
        let mut config = Config::new(arabic, self.title.clone());
        // A PDF has its margins on the page.
        config.margins = false;
        if self.what.len() > 1 {
            let words = |what: &What| match what {
                What::All => ("All pages", "كل الصفحات"),
                What::Current => ("Current page", "الصفحة الحالية"),
                What::Chosen => ("Selected pages", "الصفحات المحددة"),
            };
            config.extras.push(Extra {
                id: "what",
                label: ("Print", "المطبوع"),
                choices: self.what.iter().map(words).collect(),
            });
        }
        config.extras.push(Extra {
            id: "layout",
            label: ("Pages per side", "صفحات الوجه"),
            choices: vec![
                ("1", "1"),
                ("2", "2"),
                ("4", "4"),
                ("6", "6"),
                ("9", "9"),
                ("16", "16"),
                ("Booklet", "كتيّب"),
                ("Booklet, front sides", "كتيّب، الأوجه الأمامية"),
                ("Booklet, back sides", "كتيّب، الأوجه الخلفية"),
            ],
        });
        config.extras.push(Extra {
            id: "order",
            label: ("Reading order", "اتجاه القراءة"),
            choices: vec![
                ("As in the document", "كما في المستند"),
                ("Left to right", "من اليسار إلى اليمين"),
                ("Right to left", "من اليمين إلى اليسار"),
            ],
        });
        config
    }
}

impl Source for Paper {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        let pages = match self.what.get(setup.option("what")) {
            Some(What::Current) => vec![self.current],
            Some(What::Chosen) => {
                // The range counts the pages of the document here too.
                let named = setup.selected(self.doc.page_count())?;
                let mut pages = self.chosen.clone();
                pages.retain(|page| named.contains(page));
                pages
            }
            _ => setup.selected(self.doc.page_count())?,
        };
        if pages.is_empty() {
            return Err(Error::NoPages);
        }
        let arrangement = LAYOUTS[setup.option("layout").min(LAYOUTS.len() - 1)];
        let rtl = match setup.option("order") {
            1 => false,
            2 => true,
            _ => reads_rtl(&self.doc),
        };
        cancel.check()?;
        let options = SheetOptions {
            paper: setup.paper.size(),
            landscape: match setup.orientation {
                Orientation::Document => None,
                Orientation::Portrait => Some(false),
                Orientation::Landscape => Some(true),
            },
            arrangement,
            rtl,
        };
        let sizes: Vec<_> = self
            .doc
            .pages()
            .iter()
            .map(|page| (page.width, page.height))
            .collect();
        let sheets = arrange(&sizes, &pages, &options);
        let scale = match setup.scale {
            Scale::Fit | Scale::Width => PrintScale::Fit,
            Scale::Actual => PrintScale::Actual,
            Scale::Percent(percent) => PrintScale::CustomPercent(percent.into()),
        };
        let stop = || cancel.is_cancelled();
        let pdf =
            write_sheets(&self.doc, &sheets, scale, &self.title, rtl, &stop).map_err(|error| {
                match error {
                    wathaeq_core::Error::Cancelled => Error::Cancelled,
                    error => {
                        tracing::warn!(%error, "the document could not be laid out for printing");
                        Error::Document(error.to_string())
                    }
                }
            })?;
        Ok(Printout {
            pdf,
            sheets: sheets.iter().map(|sheet| sheet.size).collect(),
            // Pages over the safety limits are not on screen either.
            partial: self.doc.has_unexposed_pages(),
            sides: (arrangement == Arrangement::Booklet(Faces::Both)).then_some(Sides::ShortEdge),
        })
    }
}

/// Opens the print window over the document.
pub fn open(win: &ViewerWindow, session: &Session, desktop: Desktop) {
    let page = usize::try_from(win.get_current_page() - 1).unwrap_or(0);
    let paper = Paper::new(session, page);
    let arabic = win.get_rtl();
    if !paper.allowed() {
        let words = if arabic {
            "صاحب هذا المستند لا يسمح بطباعته."
        } else {
            "The author of this document does not allow printing it."
        };
        win.set_status(words.into());
        return;
    }
    // The boxes on screen would look like a promise that paper does not keep.
    let marks = win.global::<crate::Redacting>();
    if marks.get_open() && marks.get_count() > 0 {
        let words = if arabic {
            "ما حددته لم يُحجب بعد. احجب واحفظ نسخة ثم اطبعها، أو أغلق شريط الحجب لطباعة الصفحات كما هي."
        } else {
            "What you marked is not blacked out yet. Black out and save a copy, then print that. To print the pages as they are, close the black-out bar."
        };
        win.set_status(words.into());
        return;
    }
    let suggested = paper.suggested(arabic);
    let hooks = crate::print_window::Hooks {
        suggest: Box::new(move |_| suggested.clone()),
        save_as: Box::new(desktop.save_pdf),
        closed: Box::new(|win, outcome| {
            if let Some(told) = told(&outcome, win.get_rtl()) {
                win.set_status(told.into());
            }
            win.invoke_focus_viewer();
        }),
        printers: (desktop.printers)(),
    };
    crate::print_window::open(win, paper.config(arabic), Arc::new(paper), hooks);
}

/// What to tell when the print window closed.
fn told(outcome: &Outcome, arabic: bool) -> Option<String> {
    let name = |path: &Path| {
        let name = path.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    };
    Some(match (outcome, arabic) {
        (Outcome::None, _) => return None,
        (Outcome::Printed, false) => "Sent to the printer.".into(),
        (Outcome::Printed, true) => "أُرسل المستند إلى الطابعة.".into(),
        (Outcome::Saved(path), false) => format!("Saved as {}", name(path)),
        (Outcome::Saved(path), true) => format!("حُفظ باسم \u{2068}{}\u{2069}", name(path)),
    })
}

/// Opens the print window for the document of `session` when asked to.
pub(crate) fn bind(win: &ViewerWindow, session: std::rc::Rc<std::cell::RefCell<Session>>) {
    let weak = win.as_weak();
    win.on_print(move || {
        let Some(win) = weak.upgrade() else { return };
        if win.get_update_installing() {
            return;
        }
        // What is still being typed belongs on the paper too, unless it cannot
        // be taken as it is or its file asks a question first.
        let stuck = win.invoke_finish_typing();
        if !stuck && win.global::<crate::Markup>().get_question().is_empty() {
            open(&win, &session.borrow(), Desktop::default());
        }
    });
}
