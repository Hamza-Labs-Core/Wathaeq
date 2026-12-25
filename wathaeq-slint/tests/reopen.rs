// SPDX-License-Identifier: MPL-2.0
//! "Update now" with several windows open. Every window is a real process of its own, as in the
//! app: this test program, copied into an install folder and drawn without a display. Only the
//! installer is replaced.
mod common;

use common::{press_button, sample_book, sample_form, READING};
use maktab_kit::print::{
    session::{Config, Printers},
    system::{JobOptions, Printer},
    Cancel, Printout, Result as PrintResult, Setup, Source, Tell,
};
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Store, Theme};
use maktab_kit::update::{
    command_without_console,
    peers::{Handoff, Initiator, Progress, Stopped},
    reopen, AuthenticodePolicy, Lang, ReleaseAsset, StagedUpdate, TransferError, UpdateConfig,
    UpdateError,
};
use slint::{platform::WindowEvent, ComponentHandle, LogicalSize, Model};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    rc::{Rc, Weak},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use wathaeq_core::Limits;
use wathaeq_render::ExportedPageImage;
use wathaeq_slint::{
    drives::silence,
    new_window_with_update_backend, print_window,
    update::{parse_release_public_key, saved_as, UpdateBackend, RELEASE_PUB_HEX},
    window_after_update, window_editable_with_update_backend,
    window_locked_editable_with_update_backend, window_with_tabs_and_update_backend, CloseAnswer,
    CloseQuestion, ExportTarget, Forms, Markup, PageLayout, PageView, PrintState, Protecting,
    Session, TabSet, Tabs, ViewerWindow, Waiting,
};

thread_local! {
    /// The tabs of this window process.
    static TABS: RefCell<Weak<TabSet>> = const { RefCell::new(Weak::new()) };
}

fn tabs() -> Rc<TabSet> {
    TABS.with(|tabs| tabs.borrow().upgrade()).expect("a window with tabs")
}

/// What a window process should do: its part, its name, the test folder and the file it opens,
/// one a line.
const PART: &str = "WATHAEQ_REOPEN_TEST";
/// The titles inside the two sample files. A document without its password shows the file name.
const ENGLISH: &str = "file=[Recording equipment agreement]";
const ARABIC: &str = "file=[عقد توريد أجهزة مختبرية]";
/// Set by the Kit for a window it opens again.
const AGAIN: &str = "MAKTAB_UPDATE_WINDOW";
const OLD: &str = "0.1.14";
const NEW: &str = "0.2.0";

fn config(root: &Path, version: &str) -> UpdateConfig {
    let mut config = UpdateConfig::with_dirs(
        "Wathaeq",
        "وثائق",
        version,
        "https://example.org/release.json",
        parse_release_public_key(RELEASE_PUB_HEX).unwrap(),
        root.join("install"),
        root.join("staging"),
    );
    config.authenticode_policy = AuthenticodePolicy::RequireValid;
    config
}

/// Write a whole file at once: another process is waiting for it.
fn publish(path: &Path, text: &str) {
    let part = path.with_extension(format!("part-{}", std::process::id()));
    std::fs::write(&part, text).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while std::fs::rename(&part, path).is_err() {
        assert!(Instant::now() < end, "cannot write {}", path.display());
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// A window
// ---------------------------------------------------------------------------

struct Installer(PathBuf);

impl UpdateBackend for Installer {
    fn check_and_stage(
        &self,
        _: &UpdateConfig,
        _: &AtomicBool,
        _: &AtomicBool,
    ) -> Result<Option<StagedUpdate>, TransferError> {
        Ok(Some(StagedUpdate {
            version: NEW.into(),
            target: "windows-x64".into(),
            path: self.0.join("setup"),
            asset: ReleaseAsset {
                size: 1,
                sha256: "0".repeat(64),
                url: None,
                filename: None,
            },
        }))
    }

    fn install(
        &self,
        initiator: &Initiator,
        staged: &StagedUpdate,
        _: Lang,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(Progress),
        check: &dyn Fn() -> Result<(), UpdateError>,
    ) -> Result<Handoff<()>, Stopped> {
        check()?;
        let replace = || {
            if self.0.join("broken").exists() {
                return Err(UpdateError::Io("disk".into()));
            }
            std::fs::write(self.0.join("replaced"), "").map_err(UpdateError::from)
        };
        initiator.update(&staged.version, cancel, progress, replace, |()| Ok(()))
    }
}

type Saved = Result<String, String>;

/// Saves beside the file, as the app does.
#[allow(clippy::type_complexity)]
fn sinks(
    file: PathBuf,
) -> (
    impl Fn(Vec<u8>, bool, &[PathBuf]) -> Saved,
    impl Fn(ExportedPageImage, &ExportTarget) -> Saved + Send + Sync,
) {
    let save = move |bytes: Vec<u8>, _: bool, _: &[PathBuf]| {
        let name = file.file_stem().unwrap().to_string_lossy();
        let out = file.with_file_name(format!("{name}-edited.pdf"));
        std::fs::write(&out, bytes).map_err(|e| e.to_string())?;
        saved_as(&out);
        Ok("Saved".into())
    };
    (save, |_: ExportedPageImage, _: &ExportTarget| {
        Ok(String::new())
    })
}

/// A window of the old version, with a file, with several (`a.pdf|b.pdf`) or empty.
fn open(root: &Path, file: &str, config: UpdateConfig) -> ViewerWindow {
    let backend = Arc::new(Installer(root.into()));
    if file.is_empty() {
        return new_window_with_update_backend(config, true, None, backend).unwrap();
    }
    if file.contains('|') {
        let limits = Limits::standalone();
        let sinks = |path, _| sinks(path);
        let made =
            window_with_tabs_and_update_backend(false, limits, sinks, |_| {}, config, true, backend);
        let (ui, tabs) = made.unwrap();
        file.split('|').for_each(|file| tabs.open(root.join(file)));
        TABS.with(|all| all.replace(Rc::downgrade(&tabs)));
        return ui;
    }
    let path = root.join(file);
    let bytes = std::fs::read(&path).unwrap();
    let limits = Limits::standalone();
    let (save, export) = sinks(path.clone());
    let path = Some(path);
    match Session::open_with_limits(bytes.clone(), limits, file.into()) {
        Ok(session) => window_editable_with_update_backend(
            session, false, path, save, export, config, true, backend,
        ),
        Err(_) => window_locked_editable_with_update_backend(
            bytes,
            limits,
            file.into(),
            false,
            path,
            save,
            export,
            config,
            true,
            backend,
        ),
    }
    .unwrap()
}

fn state(ui: &ViewerWindow) -> String {
    let question = ui.global::<CloseQuestion>();
    let paper = ui.global::<PageView>();
    let layout = ui.global::<PageLayout>();
    let tabs = ui.global::<Tabs>();
    let names: Vec<_> = tabs.get_items().iter().map(|t| t.title).collect();
    let words = question.get_open().then(|| ui.get_close_question());
    format!(
        "{:?} [{}] file=[{}] pages={} page={} into={:.0} zoom={} turned={} single={} dark={} \
         rtl={} paper={} all={} selected=[{}] locked={} dirty={} asked={} waits={} frozen={} \
         two={}/{}/{} tabs=[{}] tab={} question=[{}] typed=[{}] error=[{}] \
         files=[{}] status=[{}] printing={} held=[{}] notice=[{}] close={:?}",
        ui.get_update_phase(),
        ui.get_update_message(),
        ui.get_doc_title(),
        ui.get_pages(),
        ui.get_current_page(),
        ui.get_page_offset(),
        ui.get_zoom(),
        ui.get_rotation(),
        ui.get_single_page_mode(),
        ui.get_dark(),
        ui.get_rtl(),
        paper.get_choice(),
        paper.get_force(),
        ui.invoke_selected_range(),
        ui.get_password_required(),
        ui.get_dirty(),
        question.get_open() && question.get_updating(),
        !ui.global::<Markup>().get_question().is_empty(),
        ui.get_update_installing(),
        layout.get_two(),
        layout.get_cover(),
        layout.get_from_right(),
        names.join("|"),
        tabs.get_current(),
        words.unwrap_or_default(),
        ui.global::<Forms>().get_draft(),
        ui.get_error_text(),
        ui.global::<Waiting>().get_text(),
        ui.get_status(),
        ui.global::<PrintState>().get_open(),
        ui.global::<PrintState>().get_why_not_printed(),
        ui.get_print_notice(),
        question.get_waits(),
    )
}

/// A page of which something is found out only after its job was asked for.
struct Page {
    pdf: Vec<u8>,
    asked: Arc<AtomicBool>,
}
impl Source for Page {
    fn build(&self, _: &Setup, _: &Cancel) -> PrintResult<Printout> {
        Ok(Printout {
            pdf: self.pdf.clone(),
            sheets: vec![(595., 842.)],
            partial: false,
            notes: vec![],
            paper_only: None,
            sides: None,
        })
    }
    fn look(&self, _: &Setup, _: usize, cancel: &Cancel, tell: &Tell<'_>) -> PrintResult<()> {
        while !self.asked.load(Ordering::SeqCst) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        tell(vec![("Something is missing.".into(), "ينقص شيء.".into())]);
        Ok(())
    }
}

/// Takes a job only when the test asks again, and has done it when the test says so.
struct Office {
    root: PathBuf,
}
impl Printers for Office {
    fn list(&self) -> PrintResult<Vec<Printer>> {
        Ok(vec![Printer {
            name: "Office".into(),
            title: "Office".into(),
            default: true,
            duplex: true,
            color: true,
        }])
    }
    fn print(&self, _: &Printout, _: &JobOptions, cancel: &Cancel) -> PrintResult<()> {
        std::fs::write(self.root.join("job-begun"), "").unwrap();
        while !self.root.join("job-may-end").exists() {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::write(self.root.join("job-done"), "").unwrap();
        Ok(())
    }
}

/// Opens the print window, and with `held` asks for a job that is held back.
fn print(ui: &ViewerWindow, held: bool) {
    let part = std::env::var(PART).unwrap();
    let root = Path::new(part.split('\n').nth(2).unwrap());
    let asked = Arc::new(AtomicBool::new(false));
    let page = Page {
        pdf: std::fs::read(root.join("a.pdf")).unwrap(),
        asked: Arc::clone(&asked),
    };
    let hooks = print_window::Hooks {
        printers: Arc::new(Office { root: root.into() }),
        ..Default::default()
    };
    print_window::open(ui, Config::new(false, "a"), Arc::new(page), hooks);
    let state = ui.global::<PrintState>();
    let end = Instant::now() + Duration::from_secs(30);
    while held && !state.get_can_print() {
        assert!(Instant::now() < end, "no printer");
        std::thread::sleep(Duration::from_millis(5));
        state.invoke_refresh();
    }
    if held {
        state.invoke_print();
        asked.store(true, Ordering::SeqCst);
    }
}

/// Where the test of this window process has its files.
fn own_folder() -> PathBuf {
    let part = std::env::var(PART).unwrap();
    part.split('\n').nth(2).unwrap().into()
}

fn obey(ui: &ViewerWindow, order: &str) {
    let mut words = order.split(' ');
    let verb = words.next().unwrap();
    let rest: Vec<&str> = words.collect();
    let number = |i: usize| rest[i].parse::<f32>().unwrap();
    let answer = |answer| ui.global::<CloseQuestion>().invoke_answer(answer);
    match verb {
        "zoom" => ui.set_zoom(number(0)),
        "go" => ui.invoke_come_back(number(0) as i32, number(1), 0., false),
        "turn" => ui.set_rotation(number(0) as i32),
        "single" => ui.set_single_page_mode(true),
        "two" => {
            let layout = ui.global::<PageLayout>();
            layout.set_two(true);
            layout.invoke_changed_layout();
            layout.set_cover(true);
            layout.set_from_right(true);
            layout.invoke_changed_layout();
        }
        // In Settings, for every window.
        "dark" => _ = settings::change(Choices {
            theme: Some(Theme::Dark),
            ..Choices::default()
        }),
        "paper" => {
            settings::choose_page(number(0) as i32);
            ui.global::<PageView>().set_force(true);
        }
        // As with `--lang=ar`: this window, for this run.
        "arabic" => settings::for_this_run(Choices {
            language: Some(Language::Arabic),
            ..Choices::default()
        }),
        "select" => ui.invoke_select_all(number(0) as i32),
        "unlock" => ui.invoke_unlock_password(rest[0].into()),
        "edit" => ui.invoke_organize_insert_blank(),
        "lock" => {
            let panel = ui.global::<Protecting>();
            panel.invoke_start();
            panel.set_password(rest[0].into());
            panel.set_password_again(rest[0].into());
            panel.invoke_apply();
        }
        "keep" => ui.invoke_organize_save(false, false),
        // The same, while the drive of the files says nothing for a while.
        "keep-late" => {
            let part = std::env::var(PART).unwrap();
            let root = part.split('\n').nth(2).unwrap();
            let gone = silence(Path::new(root));
            ui.invoke_organize_save(false, false);
            ui.invoke_check_updates();
            slint::Timer::single_shot(Duration::from_secs(1), move || drop(gone));
        }
        // Files whose drive says nothing for a while go between the pages.
        "add-late" => {
            let part = std::env::var(PART).unwrap();
            let far = Path::new(part.split('\n').nth(2).unwrap()).join("far");
            let gone = silence(&far);
            let file = far.join("more.pdf");
            ui.invoke_organize_insert_from_file(file.to_str().unwrap().into(), "".into(), 0);
            ui.invoke_check_updates();
            slint::Timer::single_shot(Duration::from_millis(1500), move || drop(gone));
        }
        // The next press marks something, so files wait until this is put down.
        "pen" => ui.global::<Markup>().set_tool(1),
        "no-files" => ui.global::<Waiting>().invoke_cancel(),
        "note" => {
            let marks = ui.global::<Markup>();
            marks.invoke_place_note(0, 520., 300.);
            ui.invoke_organize_save(false, false);
            marks.set_draft("Still being typed".into());
        }
        "reword" => {
            ui.global::<Markup>().invoke_select(0);
            ui.global::<Markup>().set_draft("new words".into());
        }
        "agree" => ui.global::<Markup>().invoke_answer(1),
        "tab" => ui.global::<Tabs>().invoke_select(number(0) as i32),
        "misfit" => {
            // Not a date, in a field for one.
            let label = sample_form::words(false).birth;
            let forms = ui.global::<Forms>();
            let boxes = forms.invoke_boxes(0, forms.get_version());
            let place = boxes.iter().find(|b| b.label == label).unwrap().place;
            forms.invoke_focus(place);
            forms.set_draft("soon".into());
        }
        "print" => print(ui, false),
        "print-held" => print(ui, true),
        "print-change" => ui
            .global::<PrintState>()
            .invoke_write("copies".into(), "2".into()),
        "print-again" => press_button(ui.window(), "Print"),
        "keep-copies" => tabs().keep_unsaved(&own_folder().join("unsaved")),
        "session-ends" => assert!(tabs().keep_for_shutdown(Duration::from_secs(60))),
        "close" => ui.window().dispatch_event(WindowEvent::CloseRequested),
        "print-drop" => ui.global::<CloseQuestion>().invoke_cut_off(true),
        "print-close" => ui.global::<PrintState>().invoke_close(),
        "check" => ui.invoke_check_updates(),
        "update" => ui.invoke_install_update(),
        "retry" => ui.invoke_retry_update(),
        "stop" => ui.invoke_dismiss_update(),
        "cancel" => answer(CloseAnswer::Cancel),
        "discard" => answer(CloseAnswer::Discard),
        "save" => answer(CloseAnswer::Save),
        "quit" => ui.hide().unwrap(),
        _ => panic!("unknown order {order}"),
    }
}

/// The window process. In a normal test run this does nothing.
#[test]
fn window() {
    let Ok(part) = std::env::var(PART) else {
        return;
    };
    let mut lines = part.split('\n');
    let mut next = || lines.next().unwrap().to_owned();
    let (mut part, mut name, root, mut file) = (next(), next(), PathBuf::from(next()), next());
    if std::env::var_os(AGAIN).is_some() {
        // The Kit opened this one, without arguments, for a waiting document.
        if part != "new" {
            part = "old".into();
        }
        name = format!("again-{}", std::process::id());
        // The file is that of the window which opened this one.
        file.clear();
    }
    let version = if part == "new" { NEW } else { OLD };
    let config = config(&root, version);
    i_slint_backend_testing::init_integration_test_with_system_time();
    settings::start_in(
        Some(Store::at(root.join("shared"))),
        Choices {
            language: Some(Language::English),
            theme: Some(Theme::Light),
            ..Choices::default()
        },
    );

    let ui = if part == "open" {
        open(&root, &file, config)
    } else {
        // As in the app: no argument, or a file alone.
        let args: Vec<_> = (!file.is_empty())
            .then(|| root.join(&file))
            .into_iter()
            .collect();
        let (again, failed) = reopen::plain_start(&args, || Ok(config.clone()));
        if file.is_empty() {
            let limits = Limits::standalone();
            window_after_update(again, failed, false, limits, |path, _| sinks(path)).unwrap()
        } else {
            open(&root, &file, config)
        }
    };
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1120., 820.));

    let path = |kind: &str| root.join(format!("{name}.{kind}"));
    let end = Instant::now() + Duration::from_secs(120);
    let mut last = String::new();
    while ui.window().is_visible() && Instant::now() < end {
        let _ = slint::quit_event_loop();
        slint::run_event_loop().unwrap();
        // Lay the pages out as drawing them would. Until then the list keeps its old height,
        // and scrolls back to within it.
        i_slint_core::window::WindowInner::from_pub(ui.window()).ensure_tree_instantiated();
        if let Ok(order) = std::fs::read_to_string(path("do")) {
            obey(&ui, &order);
            std::fs::remove_file(path("do")).unwrap();
        }
        let now = state(&ui);
        if now != last {
            publish(&path("state"), &now);
            last = now;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(Instant::now() < end, "left open: {last}");
}

// ---------------------------------------------------------------------------
// The user
// ---------------------------------------------------------------------------

struct App {
    root: PathBuf,
    windows: Vec<(String, Child)>,
}

/// `None` inside a window process, which runs only [`window`].
fn app(name: &str) -> Option<App> {
    if std::env::var_os(PART).is_some() {
        return None;
    }
    let root = std::env::temp_dir().join(format!("wathaeq-reopen-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("install")).unwrap();
    std::fs::create_dir_all(root.join("staging")).unwrap();
    // The long real path: a runner may name its temporary folder in the short form.
    let root = root.canonicalize().unwrap();
    #[cfg(windows)]
    let root = PathBuf::from(root.to_str().unwrap().trim_start_matches(r"\\?\"));
    let app = App {
        root,
        windows: vec![],
    };
    std::fs::copy(std::env::current_exe().unwrap(), app.exe()).unwrap();
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (from, to) in [
        ("../docs/samples/agreement-en.pdf", "a.pdf"),
        ("../docs/samples/agreement-ar.pdf", "عقد جديد.pdf"),
        ("tests/data/locked.pdf", "locked.pdf"),
    ] {
        std::fs::copy(here.join(from), app.root.join(to)).unwrap();
    }
    Some(app)
}

impl App {
    fn exe(&self) -> PathBuf {
        let name = if cfg!(windows) {
            "Wathaeq.exe"
        } else {
            "wathaeq"
        };
        self.root.join("install").join(name)
    }

    fn start(&mut self, part: &str, name: &str, file: &str) {
        let end = Instant::now() + Duration::from_secs(5);
        let child = loop {
            let mut command = command_without_console(self.exe());
            command
                .args(["--exact", "window", "--test-threads=1"])
                .env(
                    PART,
                    format!("{part}\n{name}\n{}\n{file}", self.root.display()),
                )
                .env_remove(AGAIN)
                // The remembered page belongs to this test alone.
                .env("APPDATA", self.root.join("settings"))
                .env("XDG_CONFIG_HOME", self.root.join("settings"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            match command.spawn() {
                // On Unix another test may still hold the new copy open.
                Err(e)
                    if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && Instant::now() < end =>
                {
                    std::thread::sleep(Duration::from_millis(20))
                }
                child => break child.unwrap(),
            }
        };
        self.windows.push((name.into(), child));
        self.until(name, &["error="]);
    }

    fn open(&mut self, name: &str, file: &str) {
        self.start("open", name, file);
    }

    fn state(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join(format!("{name}.state"))).unwrap_or_default()
    }

    /// Wait until the window shows all of this.
    fn until(&self, name: &str, all: &[&str]) {
        self.wait(&format!("{name}: {all:?}"), || {
            let state = self.state(name);
            all.iter().all(|part| state.contains(part))
        });
    }

    fn wait(&self, what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(60);
        while !done() {
            if Instant::now() > end {
                let states = self.states();
                panic!("timed out: {what}\n{states:#?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn tell(&self, name: &str, order: &str) {
        let file = self.root.join(format!("{name}.do"));
        publish(&file, order);
        self.wait(order, || !file.exists());
    }

    fn update_from(&self, name: &str) {
        self.tell(name, "check");
        self.until(name, &["Available"]);
        self.tell(name, "update");
    }

    fn all_closed(&mut self) {
        self.all_ended();
        assert!(self.root.join("replaced").exists());
    }

    fn all_ended(&mut self) {
        for (name, mut child) in std::mem::take(&mut self.windows) {
            let end = Instant::now() + Duration::from_secs(60);
            let status = loop {
                match child.try_wait().unwrap() {
                    Some(status) => break status,
                    None if Instant::now() > end => {
                        let _ = child.kill();
                        panic!("{name} stayed open: {}", self.state(&name));
                    }
                    None => std::thread::sleep(Duration::from_millis(20)),
                }
            };
            assert!(status.success(), "{name}: {}", self.state(&name));
        }
    }

    fn all_open(&mut self) {
        for (name, child) in &mut self.windows {
            assert!(child.try_wait().unwrap().is_none(), "{name} closed");
        }
        assert!(!self.root.join("replaced").exists());
    }

    /// The state of every window, by name.
    fn states(&self) -> Vec<(String, String)> {
        let files = self.root.read_dir().unwrap().flatten();
        files
            .filter_map(|e| e.file_name().into_string().ok())
            .filter_map(|n| Some(n.strip_suffix(".state")?.to_owned()))
            .map(|n| (n.clone(), self.state(&n)))
            .collect()
    }

    /// The window that holds these tabs.
    fn with_tabs(&self, tabs: &str) -> String {
        let states = self.states();
        let found = states.iter().find(|(_, s)| s.contains(tabs));
        found.unwrap_or_else(|| panic!("{tabs} in {states:#?}")).0.clone()
    }

    /// Start the app once, as from its shortcut, and list the documents that come back. A second
    /// start must bring back none of them again.
    fn come_back(&mut self, count: usize) -> Vec<String> {
        for (name, _) in self.states() {
            std::fs::remove_file(self.root.join(format!("{name}.state"))).unwrap();
        }
        self.start("new", "first", "");
        self.wait("the documents", || self.states().len() == count);
        // Until every window is where it was.
        std::thread::sleep(Duration::from_secs(1));
        let found = self.states().into_iter().map(|(_, state)| state).collect();
        assert_eq!(self.states().len(), count);
        self.start("new", "second", "");
        self.until("second", &["pages=0", "locked=false", "error=[]"]);
        found
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Windows the Kit opened are not our children: ask them to end.
        for entry in self.root.read_dir().into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "state") {
                let _ = std::fs::write(path.with_extension("do"), "quit");
            }
        }
        let end = Instant::now() + Duration::from_secs(10);
        for (_, child) in &mut self.windows {
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        while std::fs::remove_dir_all(&self.root).is_err() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn has(states: &[String], all: &[&str]) {
    let found = states
        .iter()
        .filter(|s| all.iter().all(|part| s.contains(part)));
    assert_eq!(found.count(), 1, "{all:?} in {states:#?}");
}

#[test]
fn every_document_comes_back_once_where_the_reader_was() {
    let Some(mut app) = app("all") else { return };
    app.open("a", "a.pdf");
    app.open("arabic", "عقد جديد.pdf");
    app.open("unsaved", "a.pdf");
    app.open("locked", "locked.pdf");
    app.open("unlocked", "locked.pdf");
    app.open("empty", "");
    // Large, so that there is something to scroll.
    app.tell("a", "zoom 6");
    app.tell("a", "select 0");
    app.tell("a", "go 1 100");
    app.until("a", &["page=1 into=100 zoom=6", "dark=false"]);
    let selected = app.state("a");
    let selected = selected.split("selected=").nth(1).unwrap();
    let selected = format!(
        "selected={}",
        selected.split(' ').take(3).collect::<Vec<_>>().join(" ")
    );
    assert!(selected.starts_with("selected=[0 0 "), "{selected}");
    for order in ["arabic", "dark", "paper 2", "single", "turn 90"] {
        app.tell("arabic", order);
    }
    app.until("arabic", &["turned=90 single=true dark=true rtl=true paper=2 all=true"]);
    // The other windows follow the theme and the page, and nothing else.
    app.until("a", &["page=1 into=100 zoom=6", "dark=true rtl=false paper=2 all=false"]);
    app.tell("unlocked", "unlock secret");
    app.until("unlocked", &["pages=3", "locked=false"]);
    app.tell("unlocked", "zoom 6");
    app.tell("unlocked", "go 3 40");
    app.until("unlocked", &["page=3 into=40 zoom=6"]);
    app.tell("unsaved", "edit");
    app.until("unsaved", &["dirty=true"]);

    // Nothing closes while one window still asks its user.
    app.update_from("a");
    app.until("unsaved", &["asked=true", "frozen=false"]);
    for frozen in ["arabic", "locked", "unlocked", "empty"] {
        app.until(frozen, &["Closing", "frozen=true"]);
    }
    app.until(
        "a",
        &[
            "Waiting [Checking the other Wathaeq windows…]",
            "frozen=true",
        ],
    );
    app.all_open();
    app.tell("unsaved", "save");
    app.all_closed();

    // The documents come back once, and the empty window does not.
    let back = app.come_back(5);
    has(
        &back,
        &[
            ENGLISH,
            "page=1 into=100 zoom=6",
            selected.as_str(),
            "dark=true rtl=false paper=2 all=false",
            "error=[]",
        ],
    );
    has(
        &back,
        &[
            ARABIC,
            // A language for one run is not kept.
            "turned=90 single=true dark=true rtl=false paper=2 all=true",
        ],
    );
    // The saved copy with its new page, not the file it was made from.
    has(&back, &[ENGLISH, "pages=2", "dirty=false", "error=[]"]);
    // Both locked ones ask for their password first.
    let locked = back
        .iter()
        .filter(|s| s.contains("pages=0") && s.contains("locked=true"));
    assert_eq!(locked.count(), 2, "{back:#?}");
    // The one that was open then goes on where it was.
    for (name, _) in app.states() {
        if app.state(&name).contains("locked=true") {
            app.tell(&name, "unlock secret");
            app.until(&name, &["pages=3", "locked=false"]);
        }
    }
    app.wait("the page of the unlocked one", || {
        let all = app.states();
        let there = |s: &str| s.contains("page=3 into=40 zoom=6");
        all.iter().filter(|(_, s)| there(s)).count() == 1
    });
}

#[test]
fn any_cancel_keeps_every_window_and_its_changes() {
    let Some(mut app) = app("cancel") else {
        return;
    };
    app.open("a", "a.pdf");
    app.open("b", "عقد جديد.pdf");
    app.open("clean", "a.pdf");
    app.tell("b", "edit");
    app.until("b", &["dirty=true"]);
    let edited = app.state("b");

    // In the window that is asked.
    app.update_from("a");
    app.until("b", &["asked=true"]);
    app.until("clean", &["frozen=true"]);
    app.tell("b", "cancel");
    app.until(
        "a",
        &[
            "Blocked [The update was canceled in another Wathaeq window. Nothing was closed.]",
            "frozen=false",
        ],
    );
    app.until("clean", &["Idle", "frozen=false"]);
    app.until("b", &["asked=false"]);
    assert_eq!(app.state("b"), edited);
    app.all_open();

    // In the window that updates: the question of the other one goes away.
    app.tell("a", "retry");
    app.until("b", &["asked=true"]);
    app.tell("a", "stop");
    app.until("a", &["The update was canceled.", "frozen=false"]);
    app.until("b", &["asked=false"]);
    app.until("clean", &["Idle", "frozen=false"]);
    assert_eq!(app.state("b"), edited);
    app.all_open();

    // Nothing is left behind to open these documents a second time.
    app.start("new", "later", "");
    app.until("later", &["pages=0", "error=[]"]);
}

#[test]
fn a_note_still_being_typed_is_asked_about() {
    let Some(mut app) = app("note") else {
        return;
    };
    app.open("a", "a.pdf");
    app.open("b", "عقد جديد.pdf");
    app.tell("b", "note");
    app.until("b", &["dirty=false", "error=[]"]);
    app.update_from("a");
    app.until("b", &["asked=true", "dirty=true"]);
    app.tell("b", "cancel");
    app.until("a", &["frozen=false"]);
    app.all_open();
}

#[test]
fn two_pages_side_by_side_come_back() {
    let Some(mut app) = app("two") else { return };
    std::fs::write(app.root.join("book.pdf"), sample_book::bytes(false, 6, "")).unwrap();
    app.open("a", "book.pdf");
    app.tell("a", "two");
    // The whole page in the window.
    app.tell("a", "zoom -1");
    app.tell("a", "go 4 0");
    app.until("a", &["page=4 ", "zoom=-1 ", "two=true/true/true"]);
    app.update_from("a");
    app.all_closed();
    let back = app.come_back(1);
    let layout = "two=true/true/true";
    has(&back, &["pages=6 page=4 ", "zoom=-1 ", layout]);
}

#[test]
fn every_tab_of_every_window_comes_back() {
    let Some(mut app) = app("tabs") else { return };
    app.open("many", "a.pdf|عقد جديد.pdf|locked.pdf");
    app.open("two", "locked.pdf|a.pdf");
    app.until("many", &["tabs=[a.pdf|عقد جديد.pdf|locked.pdf] tab=2", "locked=true"]);
    app.tell("many", "unlock secret");
    app.until("many", &["pages=3", "locked=false"]);
    app.tell("many", "zoom 6");
    app.tell("many", "go 3 40");
    app.until("many", &["page=3 into=40 zoom=6"]);
    app.tell("many", "tab 0");
    app.until("many", &["tab=0 ", ENGLISH]);
    app.tell("many", "zoom 6");
    app.tell("many", "go 1 100");
    app.until("many", &["page=1 into=100 zoom=6"]);
    app.tell("many", "tab 1");
    app.until("many", &["tab=1 ", ARABIC]);
    app.tell("many", "turn 90");
    app.tell("many", "dark");
    app.until("many", &["turned=90", "dark=true"]);
    app.tell("two", "tab 0");
    app.until("two", &["tab=0 ", "locked=true"]);
    app.update_from("many");
    app.all_closed();

    let back = app.come_back(2);
    let many = "tabs=[a.pdf|عقد جديد.pdf|locked.pdf] tab=1 ";
    has(&back, &[many, ARABIC, "turned=90", "dark=true", "error=[]"]);
    let two = "tabs=[locked.pdf|a.pdf] tab=0 ";
    has(&back, &[two, "locked=true", "dark=true", "error=[]"]);
    // The other tabs go on where they were as well, once they show.
    let many = app.with_tabs(many);
    app.tell(&many, "tab 0");
    let place = "page=1 into=100 zoom=6 turned=0";
    app.until(&many, &["tab=0 ", ENGLISH, place, "dark=true"]);
    app.tell(&many, "tab 2");
    app.until(&many, &["tab=2 ", "locked=true"]);
    app.tell(&many, "unlock secret");
    app.until(&many, &["page=3 into=40 zoom=6", "locked=false"]);
}

#[test]
fn a_save_that_waits_for_its_drive_is_done_before_the_update() {
    let Some(mut app) = app("late-save") else { return };
    app.open("tabs", "عقد جديد.pdf|a.pdf");
    app.until("tabs", &["tab=1 ", ENGLISH, "dirty=false"]);
    app.tell("tabs", "keep-late");
    app.until("tabs", &["Available"]);
    // Nothing was changed, so the update would ask nothing.
    app.tell("tabs", "update");
    app.all_closed();
    assert!(app.root.join("a-edited.pdf").exists());
}

#[test]
fn files_that_are_still_to_come_are_not_lost_in_an_update() {
    let Some(mut app) = app("late-pages") else { return };
    std::fs::create_dir(app.root.join("far")).unwrap();
    std::fs::copy(app.root.join("a.pdf"), app.root.join("far").join("more.pdf")).unwrap();
    app.open("a", "a.pdf");
    app.until("a", &[ENGLISH, "dirty=false"]);
    app.tell("a", "add-late");
    app.until("a", &["Available"]);
    app.tell("a", "update");
    // The pages come first, and then they are a change to be asked about.
    app.until("a", &["dirty=true", "asked=true"]);
    app.tell("a", "discard");
    app.all_closed();
}

#[test]
fn an_update_goes_on_when_the_files_it_waits_for_are_cancelled() {
    let Some(mut app) = app("no-pages") else { return };
    std::fs::create_dir(app.root.join("far")).unwrap();
    std::fs::copy(app.root.join("a.pdf"), app.root.join("far").join("more.pdf")).unwrap();
    app.open("a", "a.pdf");
    app.until("a", &[ENGLISH, "dirty=false"]);
    app.tell("a", "pen");
    app.tell("a", "add-late");
    app.until("a", &["Available", "is ready. It is added"]);
    app.tell("a", "update");
    app.until("a", &["status=[The update waits for files", "asked=false"]);
    app.tell("a", "no-files");
    app.all_closed();
}

/// A window with files that wait for the pen to be put down, and an update that is ready.
fn with_waiting_files(name: &str) -> Option<App> {
    let mut app = app(name)?;
    std::fs::create_dir(app.root.join("far")).unwrap();
    std::fs::copy(app.root.join("a.pdf"), app.root.join("far").join("more.pdf")).unwrap();
    app.open("a", "a.pdf");
    app.until("a", &[ENGLISH, "dirty=false"]);
    app.tell("a", "pen");
    app.tell("a", "add-late");
    app.until("a", &["Available", "is ready. It is added"]);
    Some(app)
}

/// What the print window says about a held job. The reason comes first.
const HELD: &str = "held=[Some parts of this document could not be drawn. Nothing was printed yet.";

/// Who asked for a job and did not see that it was held back would believe that it was printed.
#[test]
fn an_update_waits_while_a_print_job_is_held_back() {
    let Some(mut app) = with_waiting_files("held") else {
        return;
    };
    app.tell("a", "print-held");
    let held = ["printing=true", HELD];
    app.until("a", &held);
    app.tell("a", "update");
    // It asks this window ten times a second.
    std::thread::sleep(Duration::from_secs(1));
    app.all_open();
    has(&[app.state("a")], &held);
    assert!(!app.root.join("job-begun").exists());
    // Then come the files.
    app.tell("a", "print-close");
    app.until("a", &["printing=false", "status=[The update waits for files"]);
    app.tell("a", "no-files");
    app.all_closed();
}

/// A changed choice drops the held job. Whoever makes it still wants to print.
#[test]
fn an_update_waits_until_the_window_of_a_held_job_closes() {
    let Some(mut app) = app("held-changed") else {
        return;
    };
    app.open("a", "a.pdf");
    app.until("a", &[ENGLISH, "dirty=false"]);
    app.tell("a", "check");
    app.until("a", &["Available"]);
    app.tell("a", "print-held");
    app.until("a", &["printing=true", HELD]);
    app.tell("a", "update");
    let waits = "notice=[An update is waiting";
    app.until("a", &[waits]);
    app.tell("a", "print-change");
    app.until("a", &["held=[]"]);
    // It asks this window ten times a second.
    std::thread::sleep(Duration::from_secs(1));
    app.all_open();
    has(&[app.state("a")], &["printing=true", "held=[]", waits]);
    assert!(!app.root.join("job-begun").exists());
    app.tell("a", "print-close");
    app.all_closed();
}

/// The end of the session changes nothing about the held job or the update that waits for it. Quit
/// ends the update, and asks because nothing was printed.
#[test]
fn quit_and_the_end_of_the_session_while_an_update_waits_for_a_held_job() {
    let Some(mut app) = app("held-quit") else {
        return;
    };
    app.open("tabs", "عقد جديد.pdf|a.pdf");
    app.until("tabs", &["tab=1 ", ENGLISH, "dirty=false"]);
    app.tell("tabs", "keep-copies");
    app.tell("tabs", "edit");
    app.until("tabs", &["dirty=true"]);
    app.tell("tabs", "check");
    app.until("tabs", &["Available"]);
    app.tell("tabs", "print-held");
    app.until("tabs", &["printing=true", HELD]);
    app.tell("tabs", "update");
    let waits = ["printing=true", HELD, "notice=[An update is waiting"];
    app.until("tabs", &waits);
    app.tell("tabs", "session-ends");
    // It asks this window ten times a second.
    std::thread::sleep(Duration::from_secs(1));
    app.all_open();
    has(&[app.state("tabs")], &waits);
    assert!(app.root.join("unsaved").read_dir().unwrap().next().is_some());

    app.tell("tabs", "close");
    let asks = ["printing=true", HELD, "close=Print"];
    app.until("tabs", &asks);
    std::thread::sleep(Duration::from_millis(1300));
    app.all_open();
    // Closing again answers nothing.
    app.tell("tabs", "close");
    app.until("tabs", &asks);
    app.all_open();
    app.tell("tabs", "print-drop");
    // Now it is about the changes, and not about the update.
    app.until("tabs", &["printing=false", "asked=false", "question=[Save"]);
    app.tell("tabs", "discard");
    app.all_ended();
    assert!(!app.root.join("replaced").exists());
    assert!(!app.root.join("job-begun").exists());
}

/// Asked again, the held job is printed to its end. Only then the update goes on.
#[test]
fn an_update_goes_on_after_a_held_job_is_printed() {
    let Some(mut app) = app("held-printed") else {
        return;
    };
    app.open("a", "a.pdf");
    app.until("a", &[ENGLISH, "dirty=false"]);
    app.tell("a", "check");
    app.until("a", &["Available"]);
    app.tell("a", "print-held");
    app.until("a", &["printing=true", HELD]);
    app.tell("a", "update");
    app.until("a", &["notice=[An update is waiting"]);
    // One click, once the message could be read.
    std::thread::sleep(READING);
    app.tell("a", "print-again");
    let file = |name: &str| app.root.join(name);
    let (begun, may_end, done) = (file("job-begun"), file("job-may-end"), file("job-done"));
    app.wait("the job begins", || begun.exists());
    // It asks this window ten times a second.
    std::thread::sleep(Duration::from_secs(1));
    app.all_open();
    has(&[app.state("a")], &["printing=true", "held=[]"]);
    assert!(!done.exists());
    std::fs::write(may_end, "").unwrap();
    app.all_closed();
    assert!(done.exists());
}

/// The way to cancel the files is behind the print window.
#[test]
fn an_update_closes_a_print_window_that_hides_waiting_files() {
    let Some(mut app) = with_waiting_files("hidden") else {
        return;
    };
    app.tell("a", "print");
    app.until("a", &["printing=true", "held=[]"]);
    app.tell("a", "update");
    app.until("a", &["printing=false", "status=[The update waits for files"]);
    app.tell("a", "no-files");
    app.all_closed();
}

#[test]
fn a_tab_with_a_password_comes_back_locked() {
    let Some(mut app) = app("protected") else { return };
    app.open("a", "a.pdf|عقد جديد.pdf");
    app.tell("a", "tab 0");
    app.until("a", &["tab=0 ", ENGLISH]);
    app.tell("a", "lock swordfish");
    app.until("a", &["dirty=false", "error=[]"]);
    let locked = app.root.join("a-edited.pdf");
    let opens = |file: &Path| {
        let bytes = std::fs::read(file).unwrap();
        Session::open_with_limits(bytes, Limits::standalone(), String::new()).is_ok()
    };
    assert!(!opens(&locked));
    // A change that is let go: the locked file comes back, not the open one it was made from.
    app.tell("a", "edit");
    app.until("a", &["dirty=true"]);
    app.update_from("a");
    app.until("a", &["asked=true"]);
    app.tell("a", "discard");
    app.all_closed();
    let back = app.come_back(1);
    let tabs = "tabs=[a-edited.pdf|عقد جديد.pdf] tab=0 ";
    has(&back, &[tabs, "locked=true", "error=[]"]);
    let a = app.with_tabs(tabs);
    app.tell(&a, "unlock swordfish");
    app.until(&a, &["locked=false", "pages=1 ", ENGLISH]);
    // Without asking for it, no open copy is made.
    app.tell(&a, "edit");
    app.until(&a, &["dirty=true"]);
    app.tell(&a, "keep");
    app.until(&a, &["dirty=true", "allow_decrypt"]);
    assert!(!opens(&locked) && !app.root.join("a-edited-edited.pdf").exists());
}

#[test]
fn each_changed_tab_is_asked_about_before_the_update() {
    let Some(mut app) = app("asked") else { return };
    app.open("a", "a.pdf");
    app.open("b", "a.pdf|عقد جديد.pdf|locked.pdf");
    for tab in ["0", "1"] {
        app.tell("b", &format!("tab {tab}"));
        app.until("b", &[&format!("tab={tab} "), "dirty=false"]);
        app.tell("b", "edit");
        app.until("b", &["dirty=true"]);
    }
    app.tell("b", "tab 2");
    app.until("b", &["tab=2 ", "dirty=false"]);

    // Cancelled at the second one: no change is lost, not even the one that was let go.
    app.update_from("a");
    let first = [
        "tab=0 ",
        "asked=true",
        "Save changes to “\u{2068}a.pdf\u{2069}” before updating?",
    ];
    let second = [
        "tab=1 ",
        "asked=true",
        "Save changes to “\u{2068}عقد جديد.pdf\u{2069}” before updating?",
    ];
    app.until("b", &first);
    app.tell("b", "discard");
    app.until("b", &second);
    app.tell("b", "cancel");
    app.until("a", &["Blocked", "frozen=false"]);
    app.until("b", &["asked=false", "tab=1 ", "dirty=true"]);
    app.tell("b", "tab 0");
    app.until("b", &["tab=0 ", "dirty=true", "asked=false"]);
    app.tell("b", "tab 2");
    app.until("b", &["tab=2 "]);
    app.all_open();

    // One saved and one let go. The tab that was showing shows again.
    app.tell("a", "retry");
    app.until("b", &first);
    app.tell("b", "save");
    app.until("b", &second);
    app.tell("b", "discard");
    app.all_closed();
    let back = app.come_back(2);
    let tabs = "tabs=[a-edited.pdf|عقد جديد.pdf|locked.pdf] tab=2 ";
    has(&back, &[tabs, "locked=true", "error=[]"]);
    let b = app.with_tabs(tabs);
    app.tell(&b, "tab 0");
    app.until(&b, &["tab=0 ", ENGLISH, "pages=2 ", "dirty=false"]);
    app.tell(&b, "tab 1");
    app.until(&b, &["tab=1 ", ARABIC, "pages=1 ", "dirty=false"]);
}

#[test]
fn a_tab_with_words_that_do_not_fit_does_not_stall_the_update() {
    let Some(mut app) = app("misfit-tab") else { return };
    std::fs::write(app.root.join("form.pdf"), sample_form::bytes(false, 0)).unwrap();
    app.open("a", "a.pdf");
    app.open("b", "form.pdf|a.pdf");
    app.tell("b", "edit");
    app.until("b", &["tab=1 ", "dirty=true"]);
    app.tell("b", "tab 0");
    app.until("b", &["tab=0 ", "dirty=false"]);
    app.tell("b", "misfit");
    app.update_from("a");
    app.until("b", &["tab=0 ", "asked=true"]);
    // They cannot be saved, so the window stays.
    app.tell("b", "save");
    app.until("a", &["Blocked", "frozen=false"]);
    app.until("b", &["tab=0 ", "asked=false"]);
    app.all_open();
    // Let go, but the update is cancelled at the next tab: the words are still there.
    app.tell("a", "retry");
    app.until("b", &["tab=0 ", "asked=true"]);
    app.tell("b", "discard");
    app.until("b", &["tab=1 ", "asked=true"]);
    app.tell("b", "cancel");
    app.until("a", &["Blocked", "frozen=false"]);
    app.until("b", &["tab=1 ", "asked=false"]);
    app.tell("b", "tab 0");
    app.until("b", &["tab=0 ", "typed=[soon]"]);
    app.all_open();
    // The same from the other tab, which nobody left in between.
    app.tell("a", "retry");
    app.until("b", &["tab=0 ", "asked=true"]);
    app.tell("b", "discard");
    app.until("b", &["tab=1 ", "asked=true"]);
    app.tell("b", "cancel");
    app.until("a", &["Blocked", "frozen=false"]);
    app.until("b", &["tab=1 ", "asked=false"]);
    app.tell("a", "retry");
    app.until("b", &["tab=1 ", "asked=true"]);
    app.tell("b", "discard");
    app.until("b", &["tab=0 ", "asked=true", "typed=[soon]"]);
    app.tell("b", "cancel");
    app.until("a", &["Blocked", "frozen=false"]);
    app.until("b", &["tab=0 ", "asked=false", "typed=[soon]"]);
    // Letting them go does not keep the update from the next tab.
    app.tell("a", "retry");
    app.until("b", &["tab=0 ", "asked=true"]);
    app.tell("b", "discard");
    app.until("b", &["tab=1 ", "asked=true"]);
    app.tell("b", "discard");
    app.all_closed();
    let back = app.come_back(2);
    has(&back, &["tabs=[form.pdf|a.pdf] tab=0 ", "error=[]"]);
}

#[test]
fn a_missing_tab_is_named_and_the_others_still_come_back() {
    let Some(mut app) = app("gone-tab") else { return };
    app.open("b", "a.pdf|عقد جديد.pdf|locked.pdf");
    app.tell("b", "tab 1");
    app.until("b", &["tab=1 "]);
    app.update_from("b");
    app.all_closed();
    std::fs::remove_file(app.root.join("a.pdf")).unwrap();
    let back = app.come_back(1);
    let gone = "error=[Could not reopen “\u{2068}a.pdf\u{2069}” after the update.]";
    has(&back, &["tabs=[عقد جديد.pdf|locked.pdf] tab=0 ", ARABIC, gone]);
}

#[test]
fn a_tab_opened_by_hand_first_does_not_open_again() {
    let Some(mut app) = app("hand-tab") else { return };
    app.open("b", "a.pdf|عقد جديد.pdf");
    app.until("b", &["tab=1 "]);
    app.update_from("b");
    app.all_closed();
    app.start("new", "by-hand", "locked.pdf|a.pdf");
    app.until("by-hand", &["tabs=[locked.pdf|a.pdf] tab=1 "]);
    app.tell("by-hand", "quit");
    let back = app.come_back(1);
    has(&back, &["tabs=[عقد جديد.pdf] tab=0 ", ARABIC, "error=[]"]);
}

#[test]
fn a_window_says_when_its_other_tabs_could_not_be_kept() {
    let Some(mut app) = app("unkept") else { return };
    app.open("b", "a.pdf|عقد جديد.pdf");
    app.until("b", &["tab=1 "]);
    // The folder for the list cannot be made.
    std::fs::write(app.root.join("staging/open-tabs"), "").unwrap();
    app.update_from("b");
    app.all_closed();
    let back = app.come_back(1);
    let lost = "error=[Some documents could not be reopened after the update.]";
    has(&back, &["tabs=[عقد جديد.pdf] tab=0 ", ARABIC, lost]);
}

/// A page with a note, certified so that any change breaks the certification.
fn certified() -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /Perms << /DocMDP 4 0 R >> >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << >> /Annots [5 0 R] >>",
        "<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached \
         /Contents <3000> /ByteRange [0 0 0 0] /Reference [<< /TransformMethod /DocMDP \
         /TransformParams << /P 1 >> >>] >>",
        "<< /Type /Annot /Subtype /Text /Rect [20 260 40 280] /Contents (old) /C [1 1 0] /F 4 >>",
    ];
    let mut out = "%PDF-1.7\n".to_string();
    let mut table = "0000000000 65535 f \n".to_string();
    for (i, object) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
    }
    let (start, size) = (out.len(), objects.len() + 1);
    out += &format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

#[test]
fn a_comment_that_breaks_a_certification_is_answered_before_the_update() {
    let Some(mut app) = app("certified") else { return };
    std::fs::write(app.root.join("certified.pdf"), certified()).unwrap();
    app.open("a", "a.pdf");
    app.open("b", "certified.pdf");
    app.tell("b", "reword");
    app.update_from("a");
    // First what the comment breaks, then whether to save it.
    app.until("b", &["waits=true", "asked=false", "dirty=false"]);
    app.tell("b", "agree");
    app.until("b", &["waits=false", "asked=true", "dirty=true"]);
    app.tell("b", "save");
    app.all_closed();
    let saved = std::fs::read(app.root.join("certified-edited.pdf")).unwrap();
    assert_eq!(Session::open(saved).unwrap().comments()[0].text, "new words");
    let back = app.come_back(2);
    has(&back, &[ENGLISH, "error=[]"]);
    has(&back, &["file=[certified-edited.pdf]", "dirty=false", "error=[]"]);
}

#[test]
fn words_that_do_not_fit_their_field_are_asked_about() {
    let Some(mut app) = app("misfit") else { return };
    std::fs::write(app.root.join("form.pdf"), sample_form::bytes(false, 0)).unwrap();
    app.open("a", "a.pdf");
    app.open("b", "form.pdf");
    app.tell("b", "misfit");
    app.update_from("a");
    app.until("b", &["asked=true"]);
    // They cannot be saved, so the window stays.
    app.tell("b", "save");
    app.until("a", &["Blocked", "frozen=false"]);
    app.until("b", &["asked=false"]);
    app.all_open();
    app.tell("a", "retry");
    app.until("b", &["asked=true"]);
    app.tell("b", "discard");
    app.all_closed();
    let back = app.come_back(2);
    has(&back, &[ENGLISH, "error=[]"]);
    has(&back, &["file=[form.pdf]", "dirty=false", "error=[]"]);
}

#[test]
fn a_missing_file_is_named_and_the_others_still_come_back() {
    let Some(mut app) = app("gone") else { return };
    app.open("a", "a.pdf");
    app.open("b", "عقد جديد.pdf");
    app.open("c", "locked.pdf");
    // Letting the changes go brings back the document as it is on disk.
    app.tell("b", "edit");
    app.until("b", &["dirty=true"]);
    app.update_from("a");
    app.until("b", &["asked=true"]);
    app.tell("b", "discard");
    app.all_closed();
    std::fs::remove_file(app.root.join("a.pdf")).unwrap();

    // Opened by hand first, so the next start does not open it again.
    app.start("new", "by-hand", "locked.pdf");
    app.until("by-hand", &["file=[locked.pdf]"]);
    app.tell("by-hand", "quit");
    let back = app.come_back(2);
    has(
        &back,
        &[
            "pages=0",
            "Could not reopen “\u{2068}a.pdf\u{2069}” after the update.",
        ],
    );
    has(&back, &[ARABIC, "pages=1", "dirty=false", "error=[]"]);
}

#[test]
fn a_failed_installation_opens_the_closed_windows_again() {
    let Some(mut app) = app("broken") else { return };
    app.open("a", "a.pdf");
    app.open("b", "locked.pdf");
    app.tell("b", "unlock secret");
    app.until("b", &["pages=3"]);
    std::fs::write(app.root.join("broken"), "").unwrap();
    app.update_from("a");
    app.until("a", &["Failed", "frozen=false", ENGLISH]);
    app.wait("the closed window", || {
        app.states()
            .iter()
            .any(|(name, s)| name.starts_with("again") && s.contains("file=[locked.pdf]"))
    });
    assert!(!app.root.join("replaced").exists());
}
