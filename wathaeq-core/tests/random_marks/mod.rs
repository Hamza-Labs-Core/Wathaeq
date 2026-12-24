// SPDX-License-Identifier: MPL-2.0
//! Files made at random, with marks at random. Every word and every picture in them is there under
//! a name of its own, so that it is easy to say what may still be in the new file: nothing that
//! was marked in all places where it is seen. Used by the tests and by the fuzz target.

use hayro_syntax::object::Object;
use std::collections::BTreeMap;
use wathaeq_core::{Document, EditSession, Limits, Rect, RedactArea, RedactError, RedactOptions};

pub fn pdf<T: AsRef<str>>(objects: &[T]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    append(&mut out, 1, objects, "");
    out
}

/// Adds objects from number `first` on, with their own table.
pub fn append<T: AsRef<str>>(out: &mut Vec<u8>, first: usize, objects: &[T], more: &str) {
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(
            format!("{} 0 obj\n{}\nendobj\n", first + i, body.as_ref()).as_bytes(),
        );
    }
    let table = out.len();
    out.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
    out.extend_from_slice(format!("{first} {}\n", objects.len()).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    let size = first + objects.len();
    out.extend_from_slice(
        format!("trailer\n<< /Size {size} /Root 1 0 R {more} >>\nstartxref\n{table}\n%%EOF\n")
            .as_bytes(),
    );
}

pub fn stream(dict: &str, data: &str) -> String {
    format!(
        "<< {dict} /Length {} >>\nstream\n{data}\nendstream",
        data.len()
    )
}

/// Everything in the file, unpacked.
pub fn inside(bytes: &[u8]) -> Vec<u8> {
    let doc = Document::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let mut out = bytes.to_vec();
    for object in doc.raw_pdf().objects() {
        match object {
            Object::Stream(s) => {
                out.extend_from_slice(s.dict().data());
                out.extend_from_slice(&s.decoded_data().unwrap_or_default());
            }
            Object::Dict(d) => out.extend_from_slice(d.data()),
            _ => {}
        }
        out.push(b'\n');
    }
    out
}

pub fn find(all: &[u8], needle: &str) -> bool {
    all.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// Numbers from the input, and only zeros after its end.
struct Take<'a>(std::slice::Iter<'a, u8>);

impl Take<'_> {
    fn below(&mut self, n: usize) -> usize {
        usize::from(*self.0.next().unwrap_or(&0)) % n.max(1)
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 1
    }
}

/// How much of a place is under a mark.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Seen {
    All,
    Part,
    None,
}

#[derive(Clone, Copy)]
enum Kind {
    Picture,
    Drawing,
    Pattern,
}

/// Something that can be drawn in several places.
struct Thing {
    kind: Kind,
    object: String,
    /// The words that are seen where it is drawn.
    words: Vec<String>,
}

const COLUMNS: usize = 4;
const ROWS: usize = 4;
/// The font, the list that pages share, and the things after them.
const FONT: usize = 3;
const SHARED: usize = 4;
const FIRST: usize = 5;

fn corner(cell: usize) -> (usize, usize) {
    (15 + 95 * (cell % COLUMNS), 15 + 70 * (cell / COLUMNS))
}

fn name(i: usize, thing: &Thing) -> String {
    match thing.kind {
        Kind::Pattern => format!("/P{i}"),
        _ => format!("/X{i}"),
    }
}

fn lists(things: &[Thing]) -> String {
    let (mut objects, mut patterns) = (String::new(), String::new());
    for (i, thing) in things.iter().enumerate() {
        let entry = format!("{} {} 0 R ", name(i, thing), FIRST + i);
        match thing.kind {
            Kind::Pattern => patterns += &entry,
            _ => objects += &entry,
        }
    }
    format!("<< /Font << /F1 {FONT} 0 R >> /XObject << {objects} >> /Pattern << {patterns} >> >>")
}

/// How a thing is drawn in a part of 70 by 50 points from the origin.
fn drawn(i: usize, thing: &Thing) -> String {
    let name = name(i, thing);
    match thing.kind {
        Kind::Picture => format!("q 40 0 0 30 5 5 cm {name} Do Q\n"),
        Kind::Drawing => format!("{name} Do\n"),
        Kind::Pattern => format!("q /Pattern cs {name} scn 5 5 60 40 re f Q\n"),
    }
}

fn a_thing(take: &mut Take<'_>, before: &[Thing], words: &mut usize) -> Thing {
    let mut word = |kind: &str| {
        *words += 1;
        format!("{kind}{words:03}Z")
    };
    match take.below(4) {
        0 | 1 => {
            let own = word("IMG");
            // Sixteen pixels.
            let pixels = format!("{own}{own}IM");
            Thing {
                kind: Kind::Picture,
                object: stream(
                    "/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceGray \
                     /BitsPerComponent 8",
                    &pixels,
                ),
                words: vec![own],
            }
        }
        2 => {
            let own = word("TXT");
            let mut content = format!("BT /F1 8 Tf 5 38 Td ({own}) Tj ET\n");
            let mut all = vec![own];
            if !before.is_empty() && take.below(3) > 0 {
                let j = take.below(before.len());
                content += &format!("q 0.6 0 0 0.6 0 0 cm\n{}Q\n", drawn(j, &before[j]));
                all.extend(before[j].words.iter().cloned());
            }
            let list = match take.below(4) {
                // It uses the list of the page.
                0 => String::new(),
                1 => format!("/Resources {SHARED} 0 R"),
                _ => format!("/Resources {}", lists(before)),
            };
            Thing {
                kind: Kind::Drawing,
                object: stream(
                    &format!("/Type /XObject /Subtype /Form /BBox [0 0 70 50] {list}"),
                    &content,
                ),
                words: all,
            }
        }
        _ => {
            let own = word("TIL");
            let mut content = format!("BT /F1 6 Tf 2 10 Td ({own}) Tj ET\n");
            let mut all = vec![own];
            let picture = before.iter().position(|t| matches!(t.kind, Kind::Picture));
            if let Some(j) = picture.filter(|_| take.one_in(3)) {
                content += &format!("q 0.2 0 0 0.2 0 0 cm {}Q\n", drawn(j, &before[j]));
                all.extend(before[j].words.iter().cloned());
            }
            let list = match take.below(2) {
                0 => format!("{SHARED} 0 R"),
                _ => lists(before),
            };
            Thing {
                kind: Kind::Pattern,
                object: stream(
                    &format!(
                        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 \
                         /BBox [0 0 30 20] /XStep 30 /YStep 20 /Resources {list}"
                    ),
                    &content,
                ),
                words: all,
            }
        }
    }
}

/// What came of one file.
pub enum Came {
    /// Nothing was marked.
    Nothing,
    Clean,
    Refused(RedactError),
}

/// Makes a file and marks from `data`, blacks them out, and looks for what should be gone.
pub fn check(data: &[u8]) -> Came {
    let take = &mut Take(data.iter());
    let mut words = 0;
    let mut things: Vec<Thing> = Vec::new();
    for _ in 0..2 + take.below(6) {
        let thing = a_thing(take, &things, &mut words);
        things.push(thing);
    }
    let pages = 1 + take.below(3);
    let first_page = FIRST + things.len();
    // Each word with what is marked of the places where it is seen.
    let mut seen: BTreeMap<String, Vec<Seen>> = BTreeMap::new();
    let mut see = |words: &[String], how: Seen| {
        for word in words {
            seen.entry(word.clone()).or_default().push(how);
        }
    };
    let mut areas = Vec::new();
    let mut later: Vec<String> = Vec::new();
    let mut fields = String::new();
    let mut page_objects = Vec::new();
    let after = first_page + 2 * pages;
    for page in 0..pages {
        let marks: Vec<Seen> = (0..COLUMNS * ROWS)
            .map(|cell| {
                let how = match take.below(5) {
                    1 | 2 => Seen::All,
                    3 => Seen::Part,
                    _ => Seen::None,
                };
                let (x, y) = corner(cell);
                let (w, h) = match how {
                    Seen::All => (80, 60),
                    Seen::Part => (30, 60),
                    Seen::None => return how,
                };
                areas.push(RedactArea {
                    page,
                    rect: Rect {
                        x: x as f32 - 5.0,
                        y: 300.0 - (y + 55) as f32,
                        w: w as f32,
                        h: h as f32,
                    },
                });
                how
            })
            .collect();
        let marked = marks.iter().any(|m| *m != Seen::None);
        let mut content = String::new();
        let mut annots = String::new();
        for (cell, how) in marks.iter().enumerate() {
            let (x, y) = corner(cell);
            let i = take.below(things.len());
            let thing = &things[i];
            let inner = match take.below(9) {
                0 => continue,
                1 | 2 => {
                    words += 1;
                    let word = format!("PAG{words:03}Z");
                    see(std::slice::from_ref(&word), *how);
                    format!("BT /F1 8 Tf 5 20 Td ({word}) Tj ET\n")
                }
                3 => {
                    // Only set, and a line that is painted with another colour.
                    match thing.kind {
                        Kind::Pattern => {
                            format!("/Pattern cs {} scn 5 5 m 60 5 l S\n", name(i, thing))
                        }
                        _ => "5 5 m 60 5 l S\n".into(),
                    }
                }
                4 => {
                    // Beside its frame, where nobody sees it.
                    words += 1;
                    let word = format!("OUT{words:03}Z");
                    let how = if marked { Seen::All } else { Seen::None };
                    see(std::slice::from_ref(&word), how);
                    format!("5 5 60 8 re W n BT /F1 8 Tf 5 30 Td ({word}) Tj ET\n")
                }
                5 => {
                    // A comment that looks like one of the drawings, or a field.
                    words += 1;
                    let word = format!("ANN{words:03}Z");
                    let number = after + later.len();
                    let hidden = take.one_in(3);
                    let how = if hidden { Seen::All } else { *how };
                    see(std::slice::from_ref(&word), how);
                    let flag = if hidden { "/F 2" } else { "/F 4" };
                    let place = format!("/Rect [{x} {y} {} {}] {flag}", x + 70, y + 50);
                    let look = match thing.kind {
                        Kind::Drawing if !thing.object.contains("/Resources") => String::new(),
                        Kind::Drawing => {
                            see(&thing.words, how);
                            format!("/AP << /N {} 0 R >>", FIRST + i)
                        }
                        _ => String::new(),
                    };
                    later.push(if take.one_in(2) {
                        fields += &format!("{number} 0 R ");
                        format!(
                            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (f{number}) /V ({word}) \
                             {place} {look} >>"
                        )
                    } else {
                        format!(
                            "<< /Type /Annot /Subtype /Stamp /Contents ({word}) {place} {look} >>"
                        )
                    });
                    annots += &format!("{number} 0 R ");
                    continue;
                }
                _ => {
                    see(&thing.words, *how);
                    drawn(i, thing)
                }
            };
            content += &format!("q 1 0 0 1 {x} {y} cm\n{inner}Q\n");
        }
        let list = match take.below(2) {
            0 => format!("{SHARED} 0 R"),
            _ => lists(&things),
        };
        page_objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {} 0 R \
             /Resources {list} /Annots [{annots}] >>",
            first_page + 2 * page + 1
        ));
        page_objects.push(stream("", &content));
    }
    if take.one_in(3) {
        // A value without a box.
        words += 1;
        let word = format!("VAL{words:03}Z");
        see(std::slice::from_ref(&word), Seen::All);
        fields += &format!("{} 0 R ", after + later.len());
        later.push(format!("<< /FT /Tx /T (none) /V ({word}) >>"));
    }
    if areas.is_empty() {
        return Came::Nothing;
    }
    let kids: String = (0..pages)
        .map(|p| format!("{} 0 R ", first_page + 2 * p))
        .collect();
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [{fields}] >> >>"),
        format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
        lists(&things),
    ];
    objects.extend(things.into_iter().map(|t| t.object));
    objects.extend(page_objects);
    objects.extend(later);
    let file = pdf(&objects);

    let edit = EditSession::open(file.clone(), Limits::standalone()).unwrap();
    let new = match edit.redact(&areas, &RedactOptions::default(), None) {
        Ok(new) => new,
        Err(why) => return Came::Refused(why),
    };
    let all = inside(&new.bytes);
    let source = || String::from_utf8_lossy(&file).into_owned();
    for (word, places) in &seen {
        let there = find(&all, word);
        if places.iter().all(|p| *p == Seen::All) {
            assert!(!there, "{word} is still there: {places:?}\n{}", source());
        } else if places.contains(&Seen::None) {
            assert!(there, "{word} is lost: {places:?}\n{}", source());
        }
    }
    Came::Clean
}
