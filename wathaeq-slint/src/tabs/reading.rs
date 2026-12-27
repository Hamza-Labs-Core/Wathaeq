// SPDX-License-Identifier: MPL-2.0
//! Per-file reading places, independent of the list of tabs to reopen.
use super::{Held, TabSet, ViewerWindow};
use crate::SettingsWindow;
use sha2::{Digest, Sha256};
use slint::ComponentHandle;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const LIMIT: usize = 100;
const MAX_BYTES: u64 = 32 * 1024;

#[cfg(any(test, feature = "test-probe"))]
thread_local! {
    static TEST_FOLDER: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn folder() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-probe"))]
    {
        TEST_FOLDER.with_borrow(Clone::clone)
    }
    #[cfg(not(any(test, feature = "test-probe")))]
    {
        crate::data_folder()
    }
}

#[derive(Debug, PartialEq)]
struct Place {
    key: String,
    page: i32,
    offset: f32,
    zoom: f32,
    sideways: f32,
}

impl Place {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split_ascii_whitespace();
        let key = fields.next()?;
        if key.len() != 64 || !key.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let page = fields.next()?.parse().ok()?;
        let mut number = || fields.next()?.parse::<f32>().ok().filter(|v| v.is_finite());
        let offset = number()?.clamp(-1e6, 1e6);
        let zoom = match number()? {
            z if z < 0. => -1.,
            z if z > 0. => z.clamp(0.25, 8.),
            _ => 0.,
        };
        let sideways = number()?.clamp(0., 1.);
        Some(Self {
            key: key.into(),
            page,
            offset,
            zoom,
            sideways,
        })
    }

    fn restore(self, win: &ViewerWindow) {
        if win.get_pages() < 1 {
            return;
        }
        let page = self.page.clamp(1, win.get_pages());
        win.set_zoom(self.zoom);
        win.invoke_come_back(
            page,
            if page == self.page { self.offset } else { 0. },
            self.sideways,
            win.get_invert_paper(),
        );
        let message = if win.get_rtl() {
            format!("استؤنفت القراءة من الصفحة {page}.")
        } else {
            format!("Resumed reading on page {page}.")
        };
        win.set_status(message.into());
    }
}

#[derive(Default)]
struct History {
    off: bool,
    places: Vec<Place>,
}

impl History {
    fn read(path: &Path) -> io::Result<Self> {
        let file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            file => file?,
        };
        let mut text = String::new();
        file.take(MAX_BYTES + 1).read_to_string(&mut text)?;
        let mut lines = text.lines();
        if text.len() as u64 > MAX_BYTES || lines.next() != Some("on") {
            return Ok(Self {
                off: true,
                places: vec![],
            });
        }
        Ok(Self {
            off: false,
            places: lines.filter_map(Place::parse).take(LIMIT).collect(),
        })
    }

    fn insert(&mut self, place: Place) {
        self.places.retain(|old| old.key != place.key);
        self.places.insert(0, place);
        self.places.truncate(LIMIT);
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        use std::fmt::Write;
        let mut text = String::from(if self.off { "off\n" } else { "on\n" });
        for Place {
            key,
            page,
            offset,
            zoom,
            sideways,
        } in &self.places
        {
            writeln!(text, "{key} {page} {offset} {zoom} {sideways}").unwrap();
        }
        wathaeq_core::write_atomic(path, text.as_bytes())
    }
}

const FILE: &str = "reading-places";

fn read() -> Option<History> {
    History::read(&folder()?.join(FILE)).ok()
}

enum Change {
    Save(Place),
    Enable(bool),
    Clear,
}

// A separate lock survives atomic replacement. Re-read under it so another window's
// preference or clear action cannot be undone by an old copy of the list.
fn change(action: Change) -> io::Result<()> {
    let dir = folder().ok_or(io::ErrorKind::NotFound)?;
    fs::create_dir_all(&dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("reading-places.lock"))?;
    lock.lock()?;
    let path = dir.join(FILE);
    let mut history = match History::read(&path) {
        Err(e) if e.kind() == io::ErrorKind::InvalidData => History {
            off: true,
            places: vec![],
        },
        result => result?,
    };
    match action {
        Change::Save(place) => {
            if history.off {
                return Ok(());
            }
            history.insert(place);
        }
        Change::Enable(on) => {
            history.off = !on;
            if !on {
                history.places.clear();
            }
        }
        Change::Clear => history.places.clear(),
    }
    history.write(&path)
}

fn apply(ui: &slint::Weak<SettingsWindow>, action: Change) {
    let Some(ui) = ui.upgrade() else { return };
    let clearing = !matches!(action, Change::Enable(true));
    let ok = change(action).is_ok();
    ui.set_reading_error(!ok);
    ui.set_places_cleared(ok && clearing);
    ui.set_remember_reading(read().is_some_and(|h| !h.off));
}

pub(crate) fn settings(ui: &SettingsWindow) {
    ui.set_remember_reading(read().is_some_and(|h| !h.off));
    let weak = ui.as_weak();
    ui.on_clear_places(move || apply(&weak, Change::Clear));
    let weak = ui.as_weak();
    ui.on_remember_places(move |on| apply(&weak, Change::Enable(on)));
}

impl TabSet {
    #[cfg(feature = "test-probe")]
    pub fn reading_folder(&self, dir: PathBuf) {
        TEST_FOLDER.with_borrow_mut(|folder| *folder = Some(dir));
    }

    fn reading_key(&self) -> Option<String> {
        let tabs = self.tabs.borrow();
        let tab = tabs.get(self.current.get()?)?;
        if !matches!(tab.held, Held::Open(_)) {
            return None;
        }
        let path = tab.real.as_ref().unwrap_or(&tab.path);
        let path = std::path::absolute(path).ok()?;
        Some(format!(
            "{:x}",
            Sha256::digest(path.as_os_str().as_encoded_bytes())
        ))
    }

    pub(super) fn save_reading_place(&self) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        if win.get_pages() < 1 || folder().is_none() {
            return;
        }
        let Some(key) = self.reading_key() else {
            return;
        };
        let place = Place {
            key,
            page: win.get_current_page(),
            offset: win.get_page_offset(),
            zoom: win.get_zoom(),
            sideways: win.get_sideways(),
        };
        let _ = change(Change::Save(place));
    }

    pub(super) fn restore_reading_place(&self, win: &ViewerWindow) {
        let Some(history) = read() else { return };
        let Some(key) = self.reading_key() else {
            return;
        };
        if let Some(place) = history.places.into_iter().find(|p| p.key == key) {
            place.restore(win);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_only_the_newest_place_per_file_and_evicts_the_oldest() {
        let mut history = History::default();
        let place = |id, page| Place {
            key: format!("{id:064x}"),
            page,
            offset: 27.5,
            zoom: -1.,
            sideways: 0.,
        };
        for id in 0..LIMIT {
            history.insert(place(id, 1));
        }
        history.insert(place(0, 7));
        history.insert(place(LIMIT, 2));
        assert_eq!(history.places.len(), LIMIT);
        assert_eq!(history.places[1], place(0, 7));
        assert!(!history.places.contains(&place(1, 1)));
    }

    #[test]
    fn damaged_records_cannot_supply_nonfinite_coordinates_or_extreme_zoom() {
        let key = "a".repeat(64);
        for bad in ["", "3 NaN 1 0", "3 0 inf 0", "3 0 1 NaN"] {
            assert!(Place::parse(&format!("{key} {bad}")).is_none());
        }
        for (saved, zoom) in [(-2., -1.), (0., 0.), (0.1, 0.25), (1.5, 1.5), (10., 8.)] {
            let p = Place::parse(&format!("{key} 9 1e20 {saved} -3")).unwrap();
            assert_eq!((p.zoom, p.offset, p.sideways), (zoom, 1e6, 0.));
        }
    }
}
