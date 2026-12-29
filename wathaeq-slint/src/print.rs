// SPDX-License-Identifier: MPL-2.0
//! Printing and "Save as PDF": the pages of the document, with what is not
//! saved yet, one or more to a side or as a booklet.
use crate::{Session, ViewerWindow};
use maktab_kit::print::{
    session::{Config, Extra, Outcome, Printers, System},
    setup::{Orientation, Scale},
    system::Sides,
    Cancel, Error, Printout, Result, Setup, Source, Tell,
};
use slint::ComponentHandle;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use wathaeq_core::print::{
    arrange, enlargement, reads_rtl, write_pictures, write_sheets, Arrangement, Faces, NotPrinted,
    PagePicture, PaperDocument, Sheet, SheetOptions,
};
use wathaeq_core::{format_page_label, read_page_labels, Document, PrintScale};
use wathaeq_render::{render_checked, PartialReason, RenderOptions};

/// What the desktop does for the print window. Tests bring their own, so that
/// nothing reaches a real printer.
#[derive(Clone, Copy)]
pub struct Desktop {
    /// Where the printers are.
    pub printers: fn() -> Arc<dyn Printers>,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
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
    /// The authors of the file and of the pages put into it allow these.
    may_print: bool,
    may_copy: bool,
    /// They allow printing in low quality only.
    only_coarse: bool,
    /// The file has a protection that a PDF from here would not have.
    locked: bool,
    /// The user agreed to an open copy of it already.
    open_copy: bool,
    /// The pages with places that are marked and not blacked out yet.
    marked: BTreeSet<usize>,
    /// The pages have other names than their numbers. Found out off the thread
    /// of the window, since there can be very many.
    named: OnceLock<bool>,
    /// The document without what is hidden on paper, once it is needed.
    on_paper: Mutex<Option<Arc<PaperDocument>>>,
    /// The pages that turned out to be damaged.
    damaged: Mutex<BTreeSet<usize>>,
    /// Those of them with a picture that is too large.
    too_large: Mutex<BTreeSet<usize>>,
    /// Such a picture is why none of the chosen pages can be printed.
    only_too_large: AtomicBool,
    /// Whether a page has a picture or a font that cannot be drawn, as far as
    /// it was looked at.
    undrawn: Mutex<BTreeMap<usize, bool>>,
    /// The pages as pictures, where only low quality is allowed. Most choices leave them as they
    /// are.
    kept: Mutex<BTreeMap<usize, Arc<Coarse>>>,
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
        // What was changed is not locked any more in memory: the files it
        // comes from are asked.
        let edit = session.edit_session();
        let rights = edit.rights();
        Self {
            may_print: rights.print,
            may_copy: rights.copy,
            only_coarse: rights.only_coarse,
            locked: edit.requires_decrypt_consent() || edit.protection().is_some(),
            open_copy: false,
            named: OnceLock::new(),
            on_paper: Mutex::default(),
            damaged: Mutex::default(),
            too_large: Mutex::default(),
            only_too_large: AtomicBool::new(false),
            undrawn: Mutex::default(),
            kept: Mutex::default(),
            marked: session.marked.pages(),
            title: title.unwrap_or_default().to_string_lossy().into_owned(),
            current: current.min(count.saturating_sub(1)),
            doc,
            chosen,
            what,
        }
    }

    /// The user agreed, or did not, to a copy of a locked file without its
    /// protection.
    #[must_use]
    pub fn open_copy(self, agreed: bool) -> Self {
        Self {
            open_copy: agreed,
            ..self
        }
    }

    fn is_named(&self) -> bool {
        *self.named.get_or_init(|| {
            let labels = read_page_labels(&self.doc);
            let is_other = |page| format_page_label(&labels, page) != (page + 1).to_string();
            !labels.is_empty() && (0..self.doc.page_count()).any(is_other)
        })
    }

    /// Whether the author of the document lets it be printed.
    pub fn allowed(&self) -> bool {
        self.may_print
    }

    /// Why there is nothing to print, if a picture is the reason. The print window has the same
    /// words for all documents that it cannot prepare.
    pub fn why_nothing(&self, arabic: bool) -> &'static str {
        match (self.only_too_large.load(Ordering::SeqCst), arabic) {
            (false, _) => "",
            (true, false) => "A picture on these pages is too large to print.",
            (true, true) => "في هذه الصفحات صورة أكبر من أن تُطبع.",
        }
    }

    /// The document as it goes on paper. It is made once for all choices.
    fn on_paper(&self) -> wathaeq_core::Result<Arc<PaperDocument>> {
        let mut known = self.on_paper.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(paper) = &*known {
            return Ok(Arc::clone(paper));
        }
        let paper = Arc::new(PaperDocument::new(&self.doc)?);
        *known = Some(Arc::clone(&paper));
        Ok(paper)
    }

    /// Why the pages must not be saved as a PDF, in English and Arabic.
    fn paper_only(
        &self,
        setup: &Setup,
        left: NotPrinted,
        marked: bool,
    ) -> Option<(String, String)> {
        let (english, arabic) = if !self.may_copy {
            (
                "The author does not allow taking pages out of this file, so they can only be printed.",
                "لا يسمح صاحب هذا الملف باستخراج صفحات منه، فيمكن طباعتها فقط.",
            )
        } else if marked {
            MARKED
        } else if left.marked > 0 {
            (
                "Another app marked parts of these pages to be blacked out, but they can still be read. They are printed as you see them, and cannot be saved as a PDF.",
                "حدّد تطبيق آخر أجزاء من هذه الصفحات لحجبها، لكن قراءتها ما زالت ممكنة. ستُطبع كما تراها، ولا يمكن حفظها بصيغة PDF.",
            )
        } else if self.locked && setup.option("open-copy") == 0 {
            (
                "This file is protected and the PDF would not be. If that is fine, turn on “PDF without protection”.",
                "هذا الملف محمي، ولن يكون ملف PDF محميًا. إن كان ذلك مناسبًا، ففعّل «ملف PDF دون حماية».",
            )
        } else {
            return None;
        };
        Some((english.into(), arabic.into()))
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
        if self.locked && self.may_copy {
            config.extras.push(Extra {
                id: "open-copy",
                label: ("PDF without protection", "ملف PDF دون حماية"),
                choices: Vec::new(),
            });
            let agreed = self.open_copy.into();
            config.setup.options.insert("open-copy", agreed);
        }
        config
    }
}

/// The pages that were chosen, and how they lie on the sheets.
struct Plan {
    pages: Vec<usize>,
    /// Of all pages of the document.
    sizes: Vec<(f32, f32)>,
    options: SheetOptions,
}

impl Plan {
    fn sheets(&self, pages: &[usize]) -> Vec<Sheet> {
        arrange(&self.sizes, pages, &self.options)
    }
}

/// The edge that the paper turns on for a booklet: the one beside its fold,
/// which goes from top to bottom.
fn fold_side(sheets: &[Sheet]) -> Sides {
    let is_tall = |sheet: &Sheet| sheet.size.1 > sheet.size.0;
    if sheets.first().is_some_and(is_tall) {
        Sides::LongEdge
    } else {
        Sides::ShortEdge
    }
}

fn failed(error: wathaeq_core::Error) -> Error {
    match error {
        wathaeq_core::Error::Cancelled => Error::Cancelled,
        error => {
            tracing::warn!(%error, "the document could not be laid out for printing");
            Error::Document(error.to_string())
        }
    }
}

impl Source for Paper {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        let plan = self.plan(setup)?;
        cancel.check()?;
        let scale = match setup.scale {
            Scale::Fit | Scale::Width => PrintScale::Fit,
            Scale::Actual => PrintScale::Actual,
            Scale::Percent(percent) => PrintScale::CustomPercent(percent.into()),
        };
        let SheetOptions {
            arrangement, rtl, ..
        } = plan.options;
        let stop = || cancel.is_cancelled();
        let paper = self.on_paper().map_err(failed)?;
        cancel.check()?;
        self.only_too_large.store(false, Ordering::SeqCst);
        let mut damaged = self.damaged();
        let mut drawn = BTreeMap::new();
        // One damaged page does not keep the others from the paper.
        let (pdf, sheets, printed) = loop {
            let mut good = plan.pages.clone();
            good.retain(|page| !damaged.contains(page));
            if good.is_empty() {
                cancel.check()?;
                let is_large = plan
                    .pages
                    .iter()
                    .any(|page| self.too_large().contains(page));
                self.only_too_large.store(is_large, Ordering::SeqCst);
                return Err(Error::Document("no page can be printed".into()));
            }
            let sheets = plan.sheets(&good);
            // Also for a saved PDF, which would be as good as the file otherwise.
            let found = if self.only_coarse {
                let bad =
                    self.draw_pages(&paper, &plan.sizes, &sheets, scale, &mut drawn, cancel)?;
                if bad.is_empty() {
                    // Only one that is kept for the next choice has to be copied.
                    let mut picture = |page: usize| {
                        let one = drawn.remove(&page)?;
                        Some(match Arc::try_unwrap(one) {
                            Ok(one) => one.picture,
                            Err(kept) => kept.picture.clone(),
                        })
                    };
                    let limits = self.doc.limits();
                    let title = &self.title;
                    let pdf = write_pictures(&sheets, &mut picture, scale, title, rtl, limits)
                        .map_err(failed)?;
                    cancel.check()?;
                    break (pdf, sheets, good);
                }
                bad
            } else {
                match write_sheets(&paper, &sheets, scale, &self.title, rtl, &stop) {
                    Ok(pdf) => break (pdf, sheets, good),
                    Err(wathaeq_core::Error::Cancelled) => return Err(Error::Cancelled),
                    Err(error) => {
                        let found = paper.damaged(&good, &stop).map_err(failed)?;
                        if found.is_empty() {
                            return Err(failed(error));
                        }
                        found
                    }
                }
            };
            let large = found
                .iter()
                .filter(|page| paper.is_picture_too_large(**page));
            self.too_large().extend(large);
            damaged.extend(found);
            let mut known = self.damaged.lock().unwrap_or_else(PoisonError::into_inner);
            known.extend(&damaged);
        };
        let mut missing = plan.pages;
        missing.retain(|page| damaged.contains(page));
        let left = paper.not_printed(&printed);
        let marked = printed.iter().any(|page| self.marked.contains(page));
        let (large, other): (Vec<usize>, Vec<usize>) = {
            let known = self.too_large();
            let all = missing.iter().copied();
            all.partition(|page| known.contains(page))
        };
        let mut notes = notes(&large, &other, left, self.is_named());
        let current = self.what.get(setup.option("what")) == Some(&What::Current);
        if current && !setup.pages.trim().is_empty() {
            notes.push((
                "Only the current page is printed. What is typed in Pages does not count.".into(),
                "تُطبع الصفحة الحالية فقط، ولا يُؤخذ بما هو مكتوب في «الصفحات».".into(),
            ));
        }
        if self.only_coarse {
            notes.push((
                "The author allows printing only in low quality, so the pages are printed as pictures.".into(),
                "لا يسمح صاحب هذا الملف بالطباعة إلا بجودة منخفضة، فتُطبع الصفحات كصور.".into(),
            ));
        }
        // Otherwise it is the reason not to save them.
        if marked && !self.may_copy {
            notes.insert(0, (MARKED.0.into(), MARKED.1.into()));
        }
        Ok(Printout {
            pdf,
            sheets: sheets.iter().map(|sheet| sheet.size).collect(),
            // Pages over the safety limits are not on screen either.
            partial: self.doc.has_unexposed_pages() || !missing.is_empty(),
            notes,
            paper_only: self.paper_only(setup, left, marked),
            sides: (arrangement == Arrangement::Booklet(Faces::Both)).then(|| fold_side(&sheets)),
        })
    }

    /// Finds the pages with a picture or a font that cannot be drawn. That
    /// takes longer than the preview, which does not wait for it.
    fn look(&self, setup: &Setup, sheet: usize, cancel: &Cancel, tell: &Tell<'_>) -> Result<()> {
        let mut plan = self.plan(setup)?;
        cancel.check()?;
        let paper = self.on_paper().map_err(failed)?;
        let damaged = self.damaged();
        let mut good = std::mem::take(&mut plan.pages);
        good.retain(|page| !damaged.contains(page));
        if good.is_empty() {
            return Ok(());
        }
        let sheets = plan.sheets(&good);
        // The sheet on screen, those after it, and then those before it.
        let (before, rest) = sheets.split_at(sheet.min(sheets.len()));
        let mut pages = Vec::new();
        for &(page, _) in rest.iter().chain(before).flat_map(|sheet| &sheet.pages) {
            if !pages.contains(&page) {
                pages.push(page);
            }
        }
        self.find_undrawn(&paper, &pages, cancel, tell)
    }
}

/// Dots for each point where only low quality is allowed: 150 for an inch, the most that other apps
/// print then.
const COARSE: f32 = 150. / 72.;
/// A page that is enlarged gets more dots, but not more than these for that.
const ENLARGED: f32 = 8_000_000.;
/// Dots that are drawn at the same time. Each takes about eight bytes until the page is packed.
const AT_ONCE: f64 = 32_000_000.;
/// Bytes of the drawn pages that are kept for the next choice in the print window.
const KEPT: usize = 256 << 20;

/// A page as it is printed where only low quality is allowed.
struct Coarse {
    /// Dots for each point of the page that it was asked for with.
    dots: f32,
    picture: PagePicture,
}

/// Pages that were drawn. `None` for those that cannot be printed.
type Drawn = Vec<(usize, Option<Arc<Coarse>>)>;

impl Coarse {
    fn is_for(&self, dots: f32) -> bool {
        (self.dots - dots).abs() <= dots * 0.01
    }
}

/// Dots for each point of a page of this size that is printed `scale` times as large.
fn coarse_dots((w, h): (f32, f32), scale: f32) -> f32 {
    let most = (ENLARGED / (w * h).max(1.)).sqrt();
    (COARSE * scale).min(most).max(COARSE)
}

/// How many pages are drawn at the same time, if the largest has this many dots.
fn workers(dots: f64) -> usize {
    ((AT_ONCE / dots.max(1.)) as usize).clamp(1, 4)
}

impl Paper {
    fn kept(&self) -> MutexGuard<'_, BTreeMap<usize, Arc<Coarse>>> {
        let kept = self.kept.lock();
        kept.unwrap_or_else(PoisonError::into_inner)
    }

    /// Draws each page on the `sheets`, unless `drawn` or an earlier choice has it, and tells which
    /// cannot be printed. Each is drawn alone: a sheet of many could be over a limit that none of
    /// them is over, and would stay white.
    fn draw_pages(
        &self,
        paper: &PaperDocument,
        sizes: &[(f32, f32)],
        sheets: &[Sheet],
        scale: PrintScale,
        drawn: &mut BTreeMap<usize, Arc<Coarse>>,
        cancel: &Cancel,
    ) -> Result<Vec<usize>> {
        let mut wanted: BTreeMap<usize, f32> = BTreeMap::new();
        for &(page, room) in sheets.iter().flat_map(|sheet| &sheet.pages) {
            let dots = coarse_dots(sizes[page], enlargement(sizes[page], room, scale));
            let most = wanted.entry(page).or_insert(dots);
            *most = most.max(dots);
        }
        drawn.retain(|page, one| wanted.get(page).is_some_and(|&dots| one.is_for(dots)));
        for (page, one) in self.kept().iter() {
            if wanted.get(page).is_some_and(|&dots| one.is_for(dots)) {
                drawn.insert(*page, Arc::clone(one));
            }
        }
        wanted.retain(|page, _| !drawn.contains_key(page));
        let dots_of = |&(page, dots): &(usize, f32)| {
            let (w, h) = sizes[page];
            f64::from(w * dots) * f64::from(h * dots)
        };
        // Few large ones do not slow down the others.
        let (small, large): (Vec<_>, Vec<_>) = wanted
            .into_iter()
            .partition(|page| workers(dots_of(page)) == 4);
        let mut bad = Vec::new();
        for pages in [small, large] {
            for (page, one) in self.draw_some(paper, &pages, dots_of, cancel)? {
                match one {
                    Some(one) => {
                        drawn.insert(page, one);
                    }
                    None => bad.push(page),
                }
            }
        }
        Ok(bad)
    }

    /// Draws these pages with so many dots for each point, several at the same time. `None` for
    /// those that cannot be printed.
    fn draw_some(
        &self,
        paper: &PaperDocument,
        pages: &[(usize, f32)],
        dots_of: impl Fn(&(usize, f32)) -> f64,
        cancel: &Cancel,
    ) -> Result<Drawn> {
        let next = AtomicUsize::new(0);
        let draw = || -> Result<Drawn> {
            let mut done = Vec::new();
            while let Some(&(page, dots)) = pages.get(next.fetch_add(1, Ordering::Relaxed)) {
                cancel.check()?;
                done.push((page, self.draw_page(paper, page, dots, cancel)?));
            }
            Ok(done)
        };
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let most = workers(pages.iter().map(dots_of).fold(1., f64::max));
        let done = std::thread::scope(|scope| {
            let threads = cores.min(most).min(pages.len());
            let threads: Vec<_> = (0..threads).map(|_| scope.spawn(draw)).collect();
            let done = threads.into_iter().map(|thread| {
                let lost = |_| Err(Error::Document("a page could not be drawn".into()));
                thread.join().unwrap_or_else(lost)
            });
            // All have to end, also after one that failed.
            done.collect::<Vec<_>>()
        });
        let mut all = Vec::new();
        for done in done {
            all.extend(done?);
        }
        Ok(all)
    }

    /// Draws one page and keeps it for the next choice. `None` if it cannot be printed.
    fn draw_page(
        &self,
        paper: &PaperDocument,
        page: usize,
        dots: f32,
        cancel: &Cancel,
    ) -> Result<Option<Arc<Coarse>>> {
        let drawn = paper
            .alone(page, &|| cancel.is_cancelled())
            .and_then(|doc| {
                let info = doc.page_info(0)?;
                let options = RenderOptions::default();
                let drawn = render_checked(&doc, 0, dots, options, cancel.flag())?;
                let picture = PagePicture {
                    size: (info.width, info.height),
                    width: drawn.width,
                    height: drawn.height,
                    jpeg: drawn.to_jpeg(85)?,
                };
                Ok((picture, drawn.reasons))
            });
        // One that was cut short says nothing about its page.
        cancel.check()?;
        let (picture, reasons) = match drawn {
            Ok(drawn) => drawn,
            Err(error) => {
                tracing::warn!(%error, page, "a page could not be drawn for printing");
                return Ok(None);
            }
        };
        // Then nothing of the page is drawn, and it would be white paper.
        let is_white = |reason: &PartialReason| {
            matches!(
                reason,
                PartialReason::DecodeBudget
                    | PartialReason::ImageTooLarge
                    | PartialReason::OpBudget
                    | PartialReason::XObjectDepth
            )
        };
        if reasons.iter().any(is_white) {
            return Ok(None);
        }
        if reasons.iter().any(lacks_content) {
            // The closer look tells it, and the job waits for that.
            let mut known = self.undrawn.lock().unwrap_or_else(PoisonError::into_inner);
            known.insert(page, true);
        }
        let one = Arc::new(Coarse { dots, picture });
        let mut kept = self.kept();
        kept.remove(&page);
        let size: usize = kept.values().map(|one| one.picture.jpeg.len()).sum();
        if size + one.picture.jpeg.len() <= KEPT {
            kept.insert(page, Arc::clone(&one));
        }
        Ok(Some(one))
    }

    fn plan(&self, setup: &Setup) -> Result<Plan> {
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
        let options = SheetOptions {
            paper: setup.paper.size(),
            landscape: match setup.orientation {
                Orientation::Document => None,
                Orientation::Portrait => Some(false),
                Orientation::Landscape => Some(true),
            },
            arrangement: LAYOUTS[setup.option("layout").min(LAYOUTS.len() - 1)],
            rtl: match setup.option("order") {
                1 => false,
                2 => true,
                _ => reads_rtl(&self.doc),
            },
        };
        let sizes = self.doc.pages().iter();
        Ok(Plan {
            pages,
            sizes: sizes.map(|page| (page.width, page.height)).collect(),
            options,
        })
    }

    fn too_large(&self) -> MutexGuard<'_, BTreeSet<usize>> {
        let known = self.too_large.lock();
        known.unwrap_or_else(PoisonError::into_inner)
    }

    fn damaged(&self) -> BTreeSet<usize> {
        let known = self.damaged.lock();
        known.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Tells which of `pages` have a picture or a font that cannot be drawn,
    /// after each one that is found. Each page is drawn once, very small, for
    /// all choices, in the order given.
    fn find_undrawn(
        &self,
        paper: &PaperDocument,
        pages: &[usize],
        cancel: &Cancel,
        tell: &Tell<'_>,
    ) -> Result<()> {
        let known = || self.undrawn.lock().unwrap_or_else(PoisonError::into_inner);
        // Told while nobody else can add a page, so the longest list is last.
        let tell_of = |known: &BTreeMap<usize, bool>| {
            let mut found: Vec<usize> = pages.to_vec();
            found.retain(|page| known.get(page) == Some(&true));
            found.sort_unstable();
            if !found.is_empty() {
                tell(vec![undrawn_note(&found)]);
            }
        };
        let new: Vec<usize> = {
            let known = known();
            tell_of(&known);
            let new = pages.iter().filter(|page| !known.contains_key(*page));
            new.copied().collect()
        };
        let next = AtomicUsize::new(0);
        let look = || {
            while !cancel.is_cancelled() {
                let Some(&page) = new.get(next.fetch_add(1, Ordering::Relaxed)) else {
                    break;
                };
                let lacks = lacks_something(paper, page, cancel);
                // One that was cut short says nothing about its page.
                if cancel.is_cancelled() {
                    break;
                }
                let mut known = known();
                known.insert(page, lacks);
                if lacks {
                    tell_of(&known);
                }
            }
        };
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        std::thread::scope(|scope| {
            for _ in 0..cores.min(4).min(new.len()) {
                scope.spawn(look);
            }
        });
        cancel.check()
    }
}

fn lacks_something(paper: &PaperDocument, page: usize, cancel: &Cancel) -> bool {
    is_partial(paper.document(), page, cancel)
        || match paper.with_paper_comments(page) {
            Ok(None) => false,
            Ok(Some(printed)) => is_partial(&printed, 0, cancel),
            Err(_) => true,
        }
}

fn is_partial(doc: &Document, page: usize, cancel: &Cancel) -> bool {
    let small = render_checked(doc, page, 0.1, RenderOptions::default(), cancel.flag());
    small.map_or(true, |small| small.reasons.iter().any(lacks_content))
}

/// Whether something of the page is not drawn. Comments without a look are counted already.
fn lacks_content(reason: &PartialReason) -> bool {
    reason.omits_content() && *reason != PartialReason::UnresolvedAnnotationAppearance
}

/// What was marked here can still be read on the paper.
const MARKED: (&str, &str) = (
    "You marked parts of these pages, but they are not blacked out yet and can be read. The pages are printed as you see them, and cannot be saved as a PDF. Black out and save a copy first.",
    "حدّدت أجزاء من هذه الصفحات، لكنها لم تُحجب بعد وقراءتها ممكنة. ستُطبع الصفحات كما تراها، ولا يمكن حفظها بصيغة PDF. احجب واحفظ نسخة أولًا.",
);

/// Page numbers for people, those in a row together. More would fill the
/// window, so the rest is left out.
fn list(pages: &[usize], comma: &str) -> String {
    const SHOWN: usize = 12;
    let mut rows: Vec<(usize, usize)> = Vec::new();
    for page in pages.iter().map(|page| page + 1) {
        match rows.last_mut() {
            Some((_, last)) if *last + 1 == page => *last = page,
            _ => rows.push((page, page)),
        }
    }
    let shown = rows.iter().take(SHOWN).map(|&(first, last)| {
        if first == last {
            first.to_string()
        } else {
            format!("{first}–{last}")
        }
    });
    let mut list = shown.collect::<Vec<_>>().join(comma);
    if rows.len() > SHOWN {
        list += comma;
        list.push('…');
    }
    list
}

/// That these pages, at least one, have something that cannot be drawn.
fn undrawn_note(pages: &[usize]) -> (String, String) {
    if let [page] = pages {
        let page = page + 1;
        return (
            format!("Page {page} has a picture or a font that Wathaeq cannot draw. It can be missing or look different."),
            format!("في الصفحة {page} صورة أو خط لا يستطيع وثائق رسمه، فقد ينقص أو يظهر بشكل مختلف."),
        );
    }
    let n = pages.len();
    (
        format!(
            "{n} pages have pictures or fonts that Wathaeq cannot draw: {}. These can be missing or look different.",
            list(pages, ", ")
        ),
        format!(
            "في هذه الصفحات وعددها {n} صور أو خطوط لا يستطيع وثائق رسمها: {}. قد تنقص أو تظهر بشكل مختلف.",
            list(pages, "، ")
        ),
    )
}

/// What the user should know about the pages, in English and Arabic: those that
/// are missing, `large` for a picture on them, what is not on the others, and
/// how the pages are counted.
fn notes(
    large: &[usize],
    missing: &[usize],
    left: NotPrinted,
    named: bool,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    match large {
        [] => {}
        [page] => out.push((
            format!(
                "Page {} has a picture that is too large to print, and is left out.",
                page + 1
            ),
            format!("في الصفحة {} صورة أكبر من أن تُطبع، فتُركت.", page + 1),
        )),
        pages => out.push((
            format!(
                "{} pages have pictures that are too large to print, and are left out: {}.",
                pages.len(),
                list(pages, ", ")
            ),
            format!(
                "في هذه الصفحات وعددها {} صور أكبر من أن تُطبع، فتُركت: {}.",
                pages.len(),
                list(pages, "، ")
            ),
        )),
    }
    match missing.len() {
        0 => {}
        1 => out.push((
            format!(
                "Page {} could not be prepared and is left out.",
                missing[0] + 1
            ),
            format!("تعذّر تجهيز الصفحة {}، فتُركت.", missing[0] + 1),
        )),
        n => out.push((
            format!(
                "{n} pages could not be prepared and are left out: {}.",
                list(missing, ", ")
            ),
            format!(
                "تعذّر تجهيز هذه الصفحات وعددها {n}، فتُركت: {}.",
                list(missing, "، ")
            ),
        )),
    }
    match left.comments {
        0 => {}
        1 => out.push((
            "One comment is not printed.".into(),
            "لن يُطبع تعليق واحد.".into(),
        )),
        n => out.push((
            format!("{n} comments are not printed."),
            match (n, n % 100) {
                (2, _) => "لن يُطبع تعليقان.".into(),
                (_, 3..=10) => format!("لن تُطبع {n} تعليقات."),
                (_, 11..) => format!("لن يُطبع {n} تعليقًا."),
                _ => format!("لن يُطبع {n} تعليق."),
            },
        )),
    }
    match left.fields {
        0 => {}
        1 => out.push((
            "One filled form field is not printed.".into(),
            "لن يُطبع حقل معبأ واحد.".into(),
        )),
        n => out.push((
            format!("{n} filled form fields are not printed."),
            match (n, n % 100) {
                (2, _) => "لن يُطبع حقلان معبآن.".into(),
                (_, 3..=10) => format!("لن تُطبع {n} حقول معبأة."),
                (_, 11..) => format!("لن يُطبع {n} حقلًا معبأ."),
                _ => format!("لن يُطبع {n} حقل معبأ."),
            },
        )),
    }
    if named {
        out.push((
            "Pages are counted from the first one, not by their labels.".into(),
            "تُعدّ الصفحات من أولها، لا بتسمياتها.".into(),
        ));
    }
    out
}

/// Opens the print window over the document.
pub fn open(win: &ViewerWindow, session: &Session, desktop: Desktop) {
    let page = usize::try_from(win.get_current_page() - 1).unwrap_or(0);
    let paper = Paper::new(session, page).open_copy(win.get_allow_decrypt_save());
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
        closed: Box::new(|win, outcome| {
            if let Some(told) = told(&outcome, win.get_rtl()) {
                win.set_status(told.into());
            }
            win.invoke_focus_viewer();
            // What waited behind the window shows now, unless it is closing.
            win.global::<crate::CloseQuestion>().invoke_ended();
        }),
        printers: (desktop.printers)(),
    };
    // The button of a drag on the pages is let go over the print window.
    win.invoke_drag_stop();
    win.global::<crate::Waiting>().set_held(false);
    let (config, paper) = (paper.config(arabic), Arc::new(paper));
    let weak = Arc::downgrade(&paper);
    win.on_why_no_pages(move |message, arabic| {
        let paper = weak.upgrade().filter(|_| !message.is_empty());
        paper.map_or("", |paper| paper.why_nothing(arabic)).into()
    });
    crate::print_window::open(win, config, paper, hooks);
}

/// A job was held back for the user to read something, and waits for another
/// click. Someone who does not see that believes it was done.
pub(crate) fn is_held(win: &ViewerWindow) -> bool {
    if win.global::<crate::CloseQuestion>().get_keeps_print() {
        // It is out of sight while the window asks about the rest.
        return true;
    }
    let state = win.global::<crate::PrintState>();
    // Pages that must not be saved have their reason there too.
    let saving = state.get_can_save() && !state.get_why_not_saved().is_empty();
    state.get_open() && (saving || !state.get_why_not_printed().is_empty())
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
        (Outcome::Stopped, false) => {
            "Printing stopped. Some pages may already have been printed.".into()
        }
        (Outcome::Stopped, true) => "توقفت الطباعة. ربما طُبعت بعض الصفحات.".into(),
        (Outcome::Saved(path), false) => format!("Saved as {}", name(path)),
        (Outcome::Saved(path), true) => format!("حُفظ باسم \u{2068}{}\u{2069}", name(path)),
    })
}

/// Opens the print window for the document of `session` when asked to.
pub(crate) fn bind(win: &ViewerWindow, session: std::rc::Rc<std::cell::RefCell<Session>>) {
    let weak = win.as_weak();
    win.on_print(move || {
        let Some(win) = weak.upgrade() else { return };
        if win.get_update_installing()
            // Also when the window is about to close.
            || crate::close::settles(&win)
            || crate::files::waits_for_answer(&win)
        {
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

#[cfg(test)]
mod tests {
    use super::{coarse_dots, list, workers, Coarse, Paper, AT_ONCE, COARSE};
    use crate::Session;
    use maktab_kit::print::{setup::Scale, Cancel, Setup, Source};
    use std::sync::Arc;
    use wathaeq_core::Limits;

    /// Another choice lays the pages in another way. It does not draw them again.
    #[test]
    fn pages_for_low_quality_are_drawn_once() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../docs/samples/agreement-en.pdf"
        );
        let bytes = std::fs::read(path).unwrap();
        let session = Session::open_with(bytes, None, Limits::standalone(), "A.pdf".into());
        let mut paper = Paper::new(&session.unwrap(), 0);
        paper.only_coarse = true;
        let build = |setup: &Setup| -> Vec<Arc<Coarse>> {
            paper.build(setup, &Cancel::default()).unwrap();
            paper.kept().values().cloned().collect()
        };
        let first = build(&Setup::default());
        assert!(!first.is_empty() && first.iter().all(|one| one.dots == COARSE));
        let mut setup = Setup::default();
        setup.options.insert("layout", 2);
        setup.options.insert("order", 2);
        let again = build(&setup);
        assert_eq!(first.len(), again.len());
        assert!(first.iter().zip(&again).all(|(a, b)| Arc::ptr_eq(a, b)));
        // Four-up still fits each tile to its cell, even at 200%.
        setup.scale = Scale::Percent(200);
        let fitted = build(&setup);
        assert_eq!(first.len(), fitted.len());
        assert!(first.iter().zip(&fitted).all(|(a, b)| Arc::ptr_eq(a, b)));

        // On its own sheet the same page really does need more dots.
        setup.options.insert("layout", 0);
        let larger = build(&setup);
        assert_eq!(first.len(), larger.len());
        assert!(first
            .iter()
            .zip(&larger)
            .all(|(a, b)| a.dots < b.dots && a.picture.width < b.picture.width));
    }

    #[test]
    fn large_pages_are_drawn_one_after_the_other() {
        assert_eq!([1., 2e6, 12e6, AT_ONCE, 1e12].map(workers), [4, 4, 2, 1, 1]);
        // Smaller on paper is never coarser than the page itself, and larger has an end.
        assert_eq!(coarse_dots((595., 842.), 0.3), COARSE);
        assert_eq!(coarse_dots((9000., 9000.), 3.), COARSE);
        assert!(coarse_dots((300., 300.), 2.) > COARSE * 1.9);
        assert!(coarse_dots((595., 842.), 8.) < COARSE * 2.);
    }

    #[test]
    fn page_numbers_in_a_row_are_one_range() {
        assert_eq!(list(&[0, 1, 2, 4, 6, 7], ", "), "1–3, 5, 7–8");
        let many: Vec<usize> = (0..100).collect();
        assert_eq!(list(&many, ", "), "1–100");
        let odd: Vec<usize> = many.iter().copied().step_by(2).collect();
        assert_eq!(
            list(&odd, ", "),
            "1, 3, 5, 7, 9, 11, 13, 15, 17, 19, 21, 23, …"
        );
    }
}
