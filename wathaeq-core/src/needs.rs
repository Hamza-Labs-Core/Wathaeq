// SPDX-License-Identifier: MPL-2.0
//! What a page, a drawing or a font uses from its list of pictures, fonts and drawings. Many
//! files have one list for all pages, so a page taken along with the whole list brings what is
//! only on the others.

use crate::limits::Limits;
use crate::preflight::{decode_stream_bounded, expansion_limit};
use hayro_syntax::content::UntypedIter;
use hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::Filter;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// The parts of a list that are looked up by name.
pub(crate) const TABLES: [&[u8]; 7] = [
    b"ColorSpace",
    b"ExtGState",
    b"Font",
    b"Pattern",
    b"Properties",
    b"Shading",
    b"XObject",
];
const COLORS: &[u8] = b"ColorSpace";

/// Names, each with the part of the list it is in.
pub(crate) type Names = BTreeSet<(&'static [u8], Vec<u8>)>;

/// Read after the last operator only when nothing before it stopped the reader.
const END: &[u8] = b"WathaeqEnd";
/// How many names may be followed for one list. A file can nest them without end.
const MOST_STEPS: usize = 200_000;

/// Finds the names. Everything here answers `None` when something could not be read to its end,
/// so that nobody can say what it uses.
pub(crate) struct Needs {
    limits: Limits,
    /// What the operators of a stream name themselves.
    read: HashMap<ObjectIdentifier, Option<Arc<Names>>>,
    /// What streams and fonts with a list of their own do not find in it.
    missing: HashMap<ObjectIdentifier, Names>,
    open: HashSet<ObjectIdentifier>,
    steps: usize,
}

impl Needs {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            limits,
            read: HashMap::new(),
            missing: HashMap::new(),
            open: HashSet::new(),
            steps: 0,
        }
    }

    /// What a page uses from `list`. With `annots`, also what is drawn on top of it.
    pub(crate) fn page(&mut self, page: &Dict<'_>, list: &Dict<'_>, annots: bool) -> Option<Names> {
        self.steps = 0;
        let mut data = Vec::new();
        match page.get::<Object<'_>>(b"Contents") {
            Some(Object::Stream(s)) => {
                data = whole(&s, self.limits, self.limits.max_total_decompressed_bytes)?
            }
            Some(Object::Array(parts)) => {
                let streams: Vec<_> = parts.filter_iter::<Stream<'_>>().collect();
                if streams.len() != parts.raw_iter().count() {
                    return None;
                }
                for part in &streams {
                    let left = self.limits.max_total_decompressed_bytes - data.len();
                    data.extend(whole(part, self.limits, left)?);
                    if data.len() >= self.limits.max_total_decompressed_bytes {
                        return None;
                    }
                    data.push(b'\n');
                }
            }
            Some(Object::Null(_)) => {}
            None if !page.contains_key(b"Contents") => {}
            _ => return None,
        }
        let mut names = named(&data, self.limits)?;
        let on_top = page.get::<Array<'_>>(b"Annots").filter(|_| annots);
        for annot in on_top.iter().flat_map(|a| a.filter_iter::<Dict<'_>>()) {
            let Some(looks) = annot.get::<Dict<'_>>(b"AP") else {
                continue;
            };
            for key in looks.keys() {
                match looks.get::<Object<'_>>(&key) {
                    Some(Object::Stream(s)) => self.stream(&s, 0, &mut names)?,
                    Some(Object::Dict(states)) => {
                        for state in states.keys() {
                            if let Some(s) = states.get::<Stream<'_>>(&state) {
                                self.stream(&s, 0, &mut names)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        self.reach(names, list, 0)
    }

    /// What a drawing uses from `list`, which is its own.
    pub(crate) fn drawing(&mut self, stream: &Stream<'_>, list: &Dict<'_>) -> Option<Names> {
        self.steps = 0;
        let names = self.names(stream)?;
        self.reach(Names::clone(&names), list, 0)
    }

    /// What the letters of a font use from `list`, which is its own.
    pub(crate) fn letters(&mut self, font: &Dict<'_>, list: &Dict<'_>) -> Option<Names> {
        self.steps = 0;
        let mut names = Names::new();
        self.glyphs(font, 0, &mut names)?;
        self.reach(names, list, 0)
    }

    /// `names` and all that they use from `list` in turn.
    fn reach(&mut self, names: Names, list: &Dict<'_>, depth: usize) -> Option<Names> {
        if depth > self.limits.max_depth {
            return None;
        }
        let tables: HashMap<&[u8], Dict<'_>> = TABLES
            .into_iter()
            .filter_map(|table| Some((table, list.get::<Dict<'_>>(table)?)))
            .collect();
        let mut todo: Vec<_> = names.iter().cloned().collect();
        let mut all = names;
        while let Some((table, name)) = todo.pop() {
            self.steps += 1;
            if self.steps > MOST_STEPS {
                return None;
            }
            let Some(object) = tables
                .get(table)
                .and_then(|entries| entries.get::<Object<'_>>(&name))
            else {
                continue;
            };
            let mut found = Names::new();
            self.inside(table, &object, depth, &mut found)?;
            for one in found {
                if all.insert(one.clone()) {
                    todo.push(one);
                }
            }
        }
        (self.steps <= MOST_STEPS).then_some(all)
    }

    /// What something in a list uses from the same list.
    fn inside(
        &mut self,
        table: &[u8],
        object: &Object<'_>,
        depth: usize,
        out: &mut Names,
    ) -> Option<()> {
        let dict = match object {
            Object::Stream(s) => s.dict(),
            Object::Dict(d) => d,
            other => {
                if table == COLORS {
                    colors(other, out, 0);
                }
                return Some(());
            }
        };
        if let Some(space) = dict.get::<Object<'_>>(COLORS) {
            colors(&space, out, 0);
        }
        match (table, object) {
            (b"XObject", Object::Stream(s)) => {
                if dict.get::<Name<'_>>(b"Subtype").as_deref() == Some(b"Form".as_slice()) {
                    self.stream(s, depth, out)?;
                }
            }
            (b"Pattern", Object::Stream(s)) => self.stream(s, depth, out)?,
            (b"Pattern", _) => {
                let shading = match dict.get::<Object<'_>>(b"Shading") {
                    Some(Object::Dict(d)) => Some(d),
                    Some(Object::Stream(s)) => Some(s.dict().clone()),
                    _ => None,
                };
                if let Some(space) = shading.and_then(|d| d.get::<Object<'_>>(COLORS)) {
                    colors(&space, out, 0);
                }
                if let Some(state) = dict.get::<Dict<'_>>(b"ExtGState") {
                    self.state(&state, depth, out)?;
                }
            }
            (b"ExtGState", _) => self.state(dict, depth, out)?,
            (b"Font", _) => self.font(dict, depth, out)?,
            _ => {}
        }
        Some(())
    }

    fn state(&mut self, state: &Dict<'_>, depth: usize, out: &mut Names) -> Option<()> {
        let mask = state.get::<Dict<'_>>(b"SMask");
        if let Some(group) = mask.and_then(|m| m.get::<Stream<'_>>(b"G")) {
            self.stream(&group, depth, out)?;
        }
        let font = state.get::<Array<'_>>(b"Font");
        if let Some(font) = font.and_then(|f| f.filter_iter::<Dict<'_>>().next()) {
            self.font(&font, depth, out)?;
        }
        Some(())
    }

    /// What a drawing takes from the list around it: everything when it has none of its own.
    /// Some readers also look there for names that its own list does not have, so a drawing that
    /// cannot be read to its end may use anything there too.
    fn stream(&mut self, stream: &Stream<'_>, depth: usize, out: &mut Names) -> Option<()> {
        let dict = stream.dict();
        let group = dict.get::<Dict<'_>>(b"Group");
        let space = group.and_then(|g| g.get::<Object<'_>>(b"CS"));
        if let Some(space) = space {
            colors(&space, out, 0);
        }
        let names = self.names(stream)?;
        let Some(own) = dict.get::<Dict<'_>>(b"Resources") else {
            out.extend(names.iter().cloned());
            return Some(());
        };
        let id = Some(stream.obj_id());
        self.beyond(id, Names::clone(&names), &own, depth, out)
    }

    fn font(&mut self, font: &Dict<'_>, depth: usize, out: &mut Names) -> Option<()> {
        if !font.contains_key(b"CharProcs") {
            return Some(());
        }
        let Some(own) = font.get::<Dict<'_>>(b"Resources") else {
            return self.glyphs(font, depth, out);
        };
        let mut names = Names::new();
        self.glyphs(font, depth, &mut names)?;
        // Fonts written inside another object all have its number.
        self.beyond(None, names, &own, depth, out)
    }

    fn glyphs(&mut self, font: &Dict<'_>, depth: usize, out: &mut Names) -> Option<()> {
        let letters = font.get::<Dict<'_>>(b"CharProcs")?;
        for key in letters.keys() {
            self.steps += 1;
            if self.steps > MOST_STEPS {
                return None;
            }
            if let Some(letter) = letters.get::<Stream<'_>>(&key) {
                self.stream(&letter, depth, out)?;
            }
        }
        Some(())
    }

    /// Adds what `names` and all they lead to do not find in the list `own`.
    fn beyond(
        &mut self,
        id: Option<ObjectIdentifier>,
        names: Names,
        own: &Dict<'_>,
        depth: usize,
        out: &mut Names,
    ) -> Option<()> {
        if let Some(known) = id.and_then(|id| self.missing.get(&id)) {
            out.extend(known.iter().cloned());
            return Some(());
        }
        // It is in itself. What it uses is counted where it was first met.
        if id.is_some_and(|id| !self.open.insert(id)) {
            return Some(());
        }
        let lost = self.reach(names, own, depth + 1);
        if let Some(id) = id {
            self.open.remove(&id);
        }
        let mut lost = lost?;
        lost.retain(|(table, name)| {
            let entries = own.get::<Dict<'_>>(table);
            !entries.is_some_and(|entries| entries.contains_key(name))
        });
        out.extend(lost.iter().cloned());
        if let Some(id) = id {
            self.missing.insert(id, lost);
        }
        Some(())
    }

    fn names(&mut self, stream: &Stream<'_>) -> Option<Arc<Names>> {
        let id = stream.obj_id();
        if let Some(known) = self.read.get(&id) {
            return known.clone();
        }
        let names = whole(
            stream,
            self.limits,
            self.limits.max_total_decompressed_bytes,
        )
        .and_then(|data| named(&data, self.limits));
        let names = names.map(Arc::new);
        self.read.insert(id, names.clone());
        names
    }
}

/// The names of colours in a colour, which can be a list of others.
fn colors(object: &Object<'_>, out: &mut Names, depth: usize) {
    match object {
        Object::Name(name) => {
            out.insert((COLORS, name.as_ref().to_vec()));
        }
        Object::Array(items) if depth < 8 => {
            for item in items.filter_iter::<Object<'_>>() {
                colors(&item, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// The data of a stream, if none of it is lost and it fits in `most` bytes. The usual reader also
/// gives half of it.
fn whole(stream: &Stream<'_>, limits: Limits, most: usize) -> Option<Vec<u8>> {
    if matches!(stream.filters().first(), Some(Filter::FlateDecode)) {
        let raw = stream.raw_data();
        let most = most
            .min(limits.max_stream_bytes)
            .min(expansion_limit(raw.len(), limits));
        let data = match miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&raw, most) {
            Ok(data) => data,
            // A wrong check sum at the end takes nothing away.
            Err(e) if e.status == miniz_oxide::inflate::TINFLStatus::Adler32Mismatch => e.output,
            Err(_) => return None,
        };
        let dict = stream.dict();
        let more = dict.contains_key(b"DecodeParms") || dict.contains_key(b"DP");
        if stream.filters().len() == 1 && !more {
            return Some(data);
        }
    }
    let (data, _) = decode_stream_bounded(stream, limits, most, None, true, None).ok()?;
    data
}

/// The names that operators are given, if all of them can be read.
fn named(data: &[u8], limits: Limits) -> Option<Names> {
    let mut all = Vec::with_capacity(data.len() + END.len() + 2);
    all.extend_from_slice(data);
    all.push(b'\n');
    all.extend_from_slice(END);
    all.push(b'\n');
    let mut out = Names::new();
    let mut read = UntypedIter::new(&all);
    let mut ended = false;
    let mut count = 0usize;
    while let Some(next) = read.next() {
        count += 1;
        if count > limits.max_ops_per_page {
            return None;
        }
        let operator: &[u8] = next.operator;
        ended = operator == END;
        let table: &'static [u8] = match operator {
            b"Do" => b"XObject",
            b"gs" => b"ExtGState",
            b"cs" | b"CS" => COLORS,
            b"scn" | b"SCN" => b"Pattern",
            b"sh" => b"Shading",
            b"Tf" => b"Font",
            b"BDC" | b"DP" => {
                // The name before the last one only says what kind of part begins.
                if let Some(Object::Name(name)) = next.operands().last() {
                    out.insert((b"Properties".as_slice(), name.as_ref().to_vec()));
                }
                continue;
            }
            b"BI" => {
                for picture in next.operands() {
                    if let Object::Stream(picture) = picture {
                        for key in [b"CS".as_slice(), COLORS] {
                            if let Some(space) = picture.dict().get::<Object<'_>>(key) {
                                colors(&space, &mut out, 0);
                            }
                        }
                    }
                }
                continue;
            }
            _ => continue,
        };
        for operand in next.operands() {
            if let Object::Name(name) = operand {
                out.insert((table, name.as_ref().to_vec()));
            }
        }
    }
    ended.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(content: &str) -> Option<Vec<(String, String)>> {
        let names = named(content.as_bytes(), Limits::standalone())?;
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        Some(names.iter().map(|(t, n)| (text(t), text(n))).collect())
    }

    #[test]
    fn names_count_only_where_an_operator_is_given_them() {
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            of("q /Im1 Do Q % /Im2 Do\n(/Im3 Do) Tj /F1 9 Tf /OC /L1 BDC EMC /P1 scn"),
            Some(vec![
                pair("Font", "F1"),
                pair("Pattern", "P1"),
                pair("Properties", "L1"),
                pair("XObject", "Im1"),
            ])
        );
        assert_eq!(
            of("BI /W 1 /H 1 /BPC 8 /CS /Mine ID x EI /Im1 Do"),
            Some(vec![pair("ColorSpace", "Mine"), pair("XObject", "Im1")])
        );
        assert_eq!(of(""), Some(Vec::new()));
        assert_eq!(of("q Q % the end"), Some(Vec::new()));
    }

    #[test]
    fn what_breaks_off_is_not_read_to_its_end() {
        for broken in ["/Im1 Do (never closed", "/Im1 Do [1 2", "BI /W 1 /H 1 ID x"] {
            assert_eq!(of(broken), None, "{broken}");
        }
    }

    /// What a page uses that draws `/Fm`, which has its own list and this content, and shows a
    /// letter of `/T3`, which is a drawing with this other content.
    fn page_with(drawing: &str, letter: &str) -> Option<Vec<String>> {
        let stream = |dict: &str, data: &str| {
            format!(
                "<< {dict} /Length {} >>\nstream\n{data}\nendstream",
                data.len()
            )
        };
        let form = "/Type /XObject /Subtype /Form /BBox [0 0 9 9] /Resources << /Font << >> >>";
        let bodies = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] /Contents 4 0 R /Resources \
             << /XObject << /Fm 5 0 R >> /Font << /T3 6 0 R /Theirs 8 0 R /Other 8 0 R >> >> >>"
                .to_string(),
            stream("", "/Fm Do BT /T3 9 Tf (a) Tj ET"),
            stream(form, drawing),
            "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 9 9] /FontMatrix [1 0 0 1 0 0] \
             /FirstChar 97 /LastChar 97 /Widths [9] /Encoding << /Differences [97 /a] >> \
             /CharProcs << /a 7 0 R >> /Resources << /Font << >> >> >>"
                .to_string(),
            stream("", letter),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut file = String::from("%PDF-1.7\n");
        for (i, body) in bodies.iter().enumerate() {
            file += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
        }
        file += "trailer\n<< /Root 1 0 R >>\n%%EOF\n";
        let pdf = hayro_syntax::Pdf::new(file.into_bytes()).unwrap();
        let page = pdf.pages()[0].raw();
        let list = page.get::<Dict<'_>>(b"Resources").unwrap();
        let names = Needs::new(Limits::standalone()).page(page, &list, true)?;
        let text = |(_, name): &(&[u8], Vec<u8>)| String::from_utf8_lossy(name).into_owned();
        Some(names.iter().map(text).collect())
    }

    /// Wathaeq does not look for a font in the list around a drawing that has its own, but other
    /// readers do. Nobody knows what a broken one uses, so the page keeps everything.
    #[test]
    fn a_broken_drawing_with_its_own_list_may_use_anything_of_the_page() {
        let (good, broken) = ("BT /Theirs 9 Tf (a) Tj ET", "BT /Theirs 9 Tf (never closed");
        assert_eq!(
            page_with(good, "0 0 1 1 re f"),
            Some(vec!["T3".into(), "Theirs".into(), "Fm".into()])
        );
        assert_eq!(
            page_with("", good),
            Some(vec!["T3".into(), "Theirs".into(), "Fm".into()])
        );
        assert_eq!(page_with(broken, ""), None);
        assert_eq!(page_with("", broken), None);
    }

    #[test]
    fn data_that_is_too_large_or_breaks_off_is_not_read() {
        let content = "0 0 1 1 re f\n".repeat(400);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(content.as_bytes(), 6);
        let read = |data: &[u8], most: usize| {
            let mut file = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
                2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n3 0 obj\n\
                << /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] /Contents 4 0 R >>\nendobj\n"
                .to_vec();
            file.extend(
                format!(
                    "4 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n",
                    data.len()
                )
                .bytes(),
            );
            file.extend(data);
            file.extend(b"\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
            let pdf = hayro_syntax::Pdf::new(file).unwrap();
            let stream = pdf.pages()[0].raw().get::<Stream<'_>>(b"Contents").unwrap();
            whole(&stream, Limits::standalone(), most)
        };
        assert_eq!(read(&packed, 100_000), Some(content.clone().into_bytes()));
        assert_eq!(read(&packed, content.len() - 1), None);
        assert_eq!(read(&packed[..packed.len() / 2], 100_000), None);
    }
}
