// SPDX-License-Identifier: MPL-2.0
//! The PDF/A check that needs no other program: levels 1b, 2b, 2u, 3b and 3u.
//!
//! It reads the file, its packet of metadata, and everything that a page draws. What it finds is
//! named by the clause of ISO 19005 and the part of the format, never by what the document says.
//! It does not compare the widths in a font with its program, read the outlines of the letters, or
//! look inside a JPEG 2000 picture or at the schemas of the metadata. veraPDF does, where it is
//! installed.
use super::programs::{self, Outlines, Profile};
use super::{descriptions, Check, PDFA, RDF};
use crate::preflight::{decode_stream_bounded, is_external};
use crate::security::{decode_pdf_string, inspect_base_xref};
use crate::{Document, Limits};
use hayro_syntax::content::UntypedIter;
use hayro_syntax::object::{
    dict_or_stream, Array, Dict, MaybeRef, Name, Number, Object, ObjectIdentifier, Stream,
    String as Text,
};
use hayro_syntax::page::Resources;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Files inside files inside files: more than this is not looked at.
const MOST_NESTED: usize = 3;
/// More drawing commands than this in one file are not looked at.
const MOST_OPERATIONS: usize = 20_000_000;
/// Put after a content stream. When it is not reached, the end of the stream could not be read.
const END: &[u8] = b"WathaeqEnd";

/// The CMaps of ISO 32000 that need not be in the file.
const CMAPS: &str = "Identity-H Identity-V GB-EUC-H GB-EUC-V GBpc-EUC-H GBpc-EUC-V GBK-EUC-H \
    GBK-EUC-V GBKp-EUC-H GBKp-EUC-V GBK2K-H GBK2K-V UniGB-UCS2-H UniGB-UCS2-V UniGB-UTF16-H \
    UniGB-UTF16-V B5pc-H B5pc-V HKscs-B5-H HKscs-B5-V ETen-B5-H ETen-B5-V ETenms-B5-H \
    ETenms-B5-V CNS-EUC-H CNS-EUC-V UniCNS-UCS2-H UniCNS-UCS2-V UniCNS-UTF16-H UniCNS-UTF16-V \
    83pv-RKSJ-H 90ms-RKSJ-H 90ms-RKSJ-V 90msp-RKSJ-H 90msp-RKSJ-V 90pv-RKSJ-H Add-RKSJ-H \
    Add-RKSJ-V EUC-H EUC-V Ext-RKSJ-H Ext-RKSJ-V H V UniJIS-UCS2-H UniJIS-UCS2-V \
    UniJIS-UCS2-HW-H UniJIS-UCS2-HW-V UniJIS-UTF16-H UniJIS-UTF16-V KSC-EUC-H KSC-EUC-V \
    KSCms-UHC-H KSCms-UHC-V KSCms-UHC-HW-H KSCms-UHC-HW-V KSCpc-EUC-H UniKS-UCS2-H UniKS-UCS2-V \
    UniKS-UTF16-H UniKS-UTF16-V";

/// The letters that fonts name in the same way everywhere, besides A to Z and a to z.
const LETTERS: &str = "AE Aacute Acircumflex Adieresis Agrave Aring Atilde Ccedilla Eacute \
    Ecircumflex Edieresis Egrave Eth Euro Iacute Icircumflex Idieresis Igrave Lslash Ntilde OE \
    Oacute Ocircumflex Odieresis Ograve Oslash Otilde Scaron Thorn Uacute Ucircumflex Udieresis \
    Ugrave Yacute Ydieresis Zcaron aacute acircumflex acute adieresis ae agrave ampersand aring \
    asciicircum asciitilde asterisk at atilde backslash bar braceleft braceright bracketleft \
    bracketright breve brokenbar bullet caron ccedilla cedilla cent circumflex colon comma \
    copyright currency dagger daggerdbl degree dieresis divide dollar dotaccent dotlessi eacute \
    ecircumflex edieresis egrave eight ellipsis emdash endash equal eth exclam exclamdown fi five \
    fl florin four fraction germandbls grave greater guillemotleft guillemotright guilsinglleft \
    guilsinglright hungarumlaut hyphen iacute icircumflex idieresis igrave less logicalnot lslash \
    macron minus mu multiply nine ntilde numbersign oacute ocircumflex odieresis oe ogonek ograve \
    one onehalf onequarter onesuperior ordfeminine ordmasculine oslash otilde paragraph parenleft \
    parenright percent period periodcentered perthousand plus plusminus question questiondown \
    quotedbl quotedblbase quotedblleft quotedblright quoteleft quoteright quotesinglbase \
    quotesingle registered ring scaron section semicolon seven six slash space sterling thorn \
    three threequarters threesuperior tilde trademark two twosuperior uacute ucircumflex \
    udieresis ugrave underscore yacute ydieresis yen zcaron zero";

type Id = (usize, usize);

/// The same part of the file has the same identity, also when it has no number of its own.
fn identity(dict: &Dict<'_>) -> Id {
    (dict.data().as_ptr() as usize, dict.data().len())
}

fn lists(r: &Resources<'_>) -> [Id; 7] {
    [
        &r.ext_g_states,
        &r.fonts,
        &r.properties,
        &r.color_spaces,
        &r.x_objects,
        &r.patterns,
        &r.shadings,
    ]
    .map(identity)
}

fn is(dict: &Dict<'_>, key: &[u8], value: &[u8]) -> bool {
    dict.get::<Name<'_>>(key).is_some_and(|n| *n == *value)
}

fn number(dict: &Dict<'_>, key: &[u8]) -> Option<f64> {
    dict.get::<Number>(key).map(|n| n.as_f64())
}

/// `list` holds this name between its spaces.
fn among(list: &str, name: &[u8]) -> bool {
    list.split_ascii_whitespace().any(|n| n.as_bytes() == name)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Space {
    Gray,
    Rgb,
    Cmyk,
}

/// What a colour says: something for a device, or something that means the same everywhere.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Ink {
    Device(Space),
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct State {
    fill: Ink,
    stroke: Ink,
    /// How letters are drawn. With 3 nobody sees them.
    mode: i64,
    font: Option<usize>,
}

/// Where a content stream finds what it names.
struct Place<'r, 'a> {
    resources: &'r Resources<'a>,
    /// The stream has this list itself and not from what draws it.
    own: bool,
    depth: usize,
}

struct Font<'a> {
    dict: Dict<'a>,
    visible: bool,
    /// Something was written with it, whether anybody sees it or not.
    shown: bool,
    /// A text has bytes that are no code of this font.
    unmapped: bool,
    /// Its codes are the letters themselves.
    units: Option<Units>,
    /// How the bytes of a text become codes. Empty when that is not known.
    spaces: Vec<Codes>,
    /// The codes that were shown, with their length in bytes.
    codes: BTreeSet<(u8, u32)>,
}

/// How the CMaps of ISO 32000 with codes that are letters write them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Units {
    /// As UTF-16, with pairs of units for the letters that need them.
    Utf16,
    /// One unit for each letter, and no pairs.
    Ucs2,
}

impl Units {
    fn of(cmap: &[u8]) -> Option<Self> {
        if !cmap.starts_with(b"Uni") || !among(CMAPS, cmap) {
            return None;
        }
        // Those that are not in UTF-16 are in UCS-2.
        let wide = cmap.windows(7).any(|part| part == b"-UTF16-");
        Some(if wide { Self::Utf16 } else { Self::Ucs2 })
    }

    /// All of the bytes are letters.
    fn holds(self, bytes: &[u8]) -> bool {
        text_of(bytes).is_some_and(|text| {
            self == Self::Utf16 || !text.iter().any(|unit| (0xD800..=0xDFFF).contains(unit))
        })
    }
}

struct Checker<'a> {
    doc: &'a Document,
    limits: Limits,
    part: u8,
    /// The level asks for the meaning of every letter.
    unicode: bool,
    stop: &'a AtomicBool,
    found: BTreeSet<String>,
    /// Something could not be read, so there is no pass.
    unread: bool,
    /// Bytes that may still be unpacked, and commands that may still be read.
    left: usize,
    operations: usize,
    intent: Option<Space>,
    /// Something that lets through what is under it was drawn on this page.
    transparent: bool,
    info: Option<ObjectIdentifier>,
    fonts: Vec<Font<'a>>,
    known_fonts: HashMap<Id, usize>,
    programs: HashSet<ObjectIdentifier>,
    profiles: HashSet<ObjectIdentifier>,
    /// How many bytes the samples of a function are, where they can be read.
    samples: HashMap<ObjectIdentifier, Option<usize>>,
    /// Drawings that were read, and whether they let something through.
    forms: HashMap<(Id, [Id; 7], State), bool>,
    /// The drawings and fonts that are being read now. One that draws itself has no end.
    active: HashSet<Id>,
    files: Vec<Dict<'a>>,
    /// Everything that names files which belong to it, whether it may or not.
    naming: Vec<Dict<'a>>,
    linked: HashSet<Id>,
    /// The lists of properties that say which files a part of a page has.
    used_properties: HashSet<Id>,
}

pub(super) fn check(doc: &Document, stop: &AtomicBool, nested: usize) -> Check {
    if doc.security_report().encryption.encrypted {
        return Check::Violations(vec!["6.1.3 (/Encrypt)".into()]);
    }
    let profile = super::profile(doc);
    let mut checker = Checker {
        doc,
        limits: doc.limits(),
        part: profile
            .as_deref()
            .and_then(|p| p.as_bytes().first())
            .map_or(2, |digit| digit - b'0'),
        unicode: profile.as_deref().is_some_and(|p| p.ends_with('u')),
        stop,
        found: BTreeSet::new(),
        unread: doc.truncated(),
        left: doc.limits().max_total_decompressed_bytes,
        operations: MOST_OPERATIONS,
        intent: None,
        transparent: false,
        info: None,
        fonts: Vec::new(),
        known_fonts: HashMap::new(),
        programs: HashSet::new(),
        profiles: HashSet::new(),
        samples: HashMap::new(),
        forms: HashMap::new(),
        active: HashSet::new(),
        files: Vec::new(),
        naming: Vec::new(),
        linked: HashSet::new(),
        used_properties: HashSet::new(),
    };
    checker.file();
    if profile.is_some() {
        checker.content(nested);
    } else {
        let packet = "XMP pdfaid:part / pdfaid:conformance";
        checker.found.insert(packet.into());
    }
    if checker.stopped() {
        return Check::Incomplete;
    }
    match profile {
        _ if !checker.found.is_empty() => Check::Violations(checker.found.into_iter().collect()),
        Some(profile) if !checker.unread => Check::Passed(profile),
        _ => Check::Incomplete,
    }
}

impl<'a> Checker<'a> {
    /// Something breaks a rule: its clause in part 1 and in the later parts. An empty one means
    /// that there is no such rule.
    fn fail(&mut self, one: &str, later: &str, what: &str) {
        let clause = if self.part == 1 { one } else { later };
        if !clause.is_empty() {
            self.found.insert(format!("{clause} ({what})"));
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn root(&self) -> Option<Dict<'a>> {
        let xref = self.doc.raw_pdf().xref();
        xref.get::<Dict<'a>>(xref.root_id())
    }

    /// What a stream unpacks to. A stream that is elsewhere is told of in [`Self::stream`].
    fn decode(&mut self, stream: &Stream<'_>) -> Option<Vec<u8>> {
        if is_external(stream.dict()) {
            return None;
        }
        let read =
            decode_stream_bounded(stream, self.limits, self.left, Some(self.stop), true, None);
        match read {
            Ok((Some(data), size)) => {
                self.left = self.left.saturating_sub(size);
                Some(data)
            }
            Ok((None, _)) | Err(_) => {
                self.unread = true;
                None
            }
        }
    }

    /// The bytes around the objects.
    fn file(&mut self) {
        let data: &[u8] = self.doc.raw_pdf().data().as_ref();
        let head = data.starts_with(b"%PDF-1.") && matches!(data.get(7), Some(b'0'..=b'7'));
        let rest = data.get(8..).unwrap_or_default();
        let comment = match rest {
            [b'\r', b'\n', rest @ ..] | [b'\r' | b'\n', rest @ ..] => rest,
            _ => &[],
        };
        let binary =
            matches!(comment, [b'%', a, b, c, d, ..] if [a, b, c, d].iter().all(|b| **b > 127));
        if !head || !binary {
            self.fail("6.1.2", "6.1.2", "%PDF");
        }
        let end = data
            .strip_suffix(b"\r\n")
            .or_else(|| data.strip_suffix(b"\n"))
            .or_else(|| data.strip_suffix(b"\r"))
            .unwrap_or(data);
        if !end.ends_with(b"%%EOF") {
            self.fail("6.1.3", "6.1.3", "%%EOF");
        }
        match inspect_base_xref(data, self.limits) {
            Ok(base) if base.complete && !base.ambiguous => {
                if base.ids.is_none() {
                    self.fail("6.1.3", "6.1.3", "/ID");
                }
                if base.uses_xref_stream {
                    self.fail("6.1.4", "", "/XRef");
                }
                self.info = base.info_ref;
            }
            _ => self.fail("6.1.4", "6.1.4", "xref"),
        }
    }

    fn content(&mut self, nested: usize) {
        let Some(root) = self.root() else {
            self.unread = true;
            return;
        };
        self.metadata(&root);
        self.intents(&root);
        for object in self.doc.raw_pdf().objects() {
            if self.stopped() {
                return;
            }
            self.object(&object, 0);
        }
        self.catalog(&root);
        self.pages();
        // Only what was drawn says which lists of properties are used.
        self.associated(&root);
        for font in std::mem::take(&mut self.fonts) {
            self.program(&font);
            if self.unicode {
                self.meanings(&font);
            }
        }
        self.attached(nested);
    }

    // The packet of metadata.

    fn metadata(&mut self, root: &Dict<'a>) {
        let Some(stream) = root.get::<Stream<'a>>(b"Metadata") else {
            return;
        };
        let Some(data) = self.decode(&stream) else {
            return;
        };
        // The packet was read before, for its part and level.
        let Ok(text) = std::str::from_utf8(&data) else {
            return;
        };
        let Ok(xml) = roxmltree::Document::parse(text) else {
            return;
        };
        let packets = xml.descendants().filter_map(|n| n.pi());
        let packets = packets.filter(|pi| pi.target == "xpacket");
        let mut names = packets.flat_map(|pi| said_by(pi.value.unwrap_or_default()));
        if names.any(|name| matches!(name, "bytes" | "encoding")) {
            self.fail("6.7.5", "6.6.2.1", "xpacket");
        }
        let level = values(&xml, PDFA, "conformance", Value::Plain);
        if level.iter().any(|v| v.chars().any(char::is_lowercase)) {
            self.fail("6.7.11", "6.6.4", "pdfaid:conformance");
        }
        let other = |n: roxmltree::Node<'_, '_>| n.lookup_prefix(PDFA) != Some("pdfaid");
        if xml.descendants().any(|n| has(&n, PDFA) && other(n)) {
            self.fail("6.7.11", "6.6.4", "pdfaid");
        }
        // Later parts leave the document information to whoever writes the file.
        if self.part != 1 {
            return;
        }
        let xref = self.doc.raw_pdf().xref();
        let Some(info) = self.info.and_then(|id| xref.get::<Dict<'a>>(id)) else {
            return;
        };
        for (key, space, name, kind) in [
            ("Title", DC, "title", Value::Languages),
            ("Author", DC, "creator", Value::List),
            ("Subject", DC, "description", Value::Languages),
            ("Keywords", PDF, "Keywords", Value::Plain),
            ("Creator", XMP, "CreatorTool", Value::Plain),
            ("Producer", PDF, "Producer", Value::Plain),
            ("CreationDate", XMP, "CreateDate", Value::Date),
            ("ModDate", XMP, "ModifyDate", Value::Date),
        ] {
            let Some(said) = info.get::<Text<'a>>(key) else {
                continue;
            };
            let said = decode_pdf_string(said.as_bytes());
            let there = values(&xml, space, name, kind);
            let same = match there.as_slice() {
                [one] if kind == Value::Date => {
                    moment(&said).is_some_and(|m| Some(m) == moment(one))
                }
                [one] => *one == said,
                [] => said.is_empty(),
                // It is said more than once, so nobody knows which is right.
                _ => false,
            };
            if !same {
                self.fail("6.7.3", "", &format!("/Info /{key}"));
            }
        }
    }

    // Colours.

    fn intents(&mut self, root: &Dict<'a>) {
        let Some(list) = root.get::<Array<'a>>(b"OutputIntents") else {
            return;
        };
        let mut profiles = HashSet::new();
        for intent in list.filter_iter::<Dict<'a>>() {
            if intent.contains_key(b"DestOutputProfileRef") {
                self.fail("", "6.2.3", "/DestOutputProfileRef");
            }
            let Some(stream) = intent.get::<Stream<'a>>(b"DestOutputProfile") else {
                continue;
            };
            profiles.insert(stream.obj_id());
            let Some(data) = self.decode(&stream) else {
                continue;
            };
            let space = match Profile::read(&data) {
                Some(p) if p.fits(&stream, self.part) && p.is_output() => p.space(),
                _ => None,
            };
            if space.is_none() {
                self.fail("6.2.2", "6.2.3", "/DestOutputProfile");
            } else if is(&intent, b"S", b"GTS_PDFA1") {
                self.intent = space;
            }
        }
        if profiles.len() > 1 {
            self.fail("6.2.2", "6.2.3", "/OutputIntents");
        }
    }

    /// A colour for a device, or the space that this place has instead of it.
    fn device(&mut self, space: Space, place: &Place<'_, 'a>, depth: usize) -> Ink {
        let key: &[u8] = match space {
            Space::Gray => b"DefaultGray",
            Space::Rgb => b"DefaultRGB",
            Space::Cmyk => b"DefaultCMYK",
        };
        let Some(other) = place.resources.color_spaces.get::<Object<'a>>(key) else {
            return Ink::Device(space);
        };
        self.inherited(place);
        if depth >= 8 {
            self.unread = true;
            return Ink::Device(space);
        }
        let count = match space {
            Space::Gray => 1,
            Space::Rgb => 3,
            Space::Cmyk => 4,
        };
        if components(&other) != Some(count) {
            let what = format!("/{}", String::from_utf8_lossy(key));
            self.fail("6.2.3.3", "6.2.4.3", &what);
            return Ink::Device(space);
        }
        match self.color(&other, place, depth + 1) {
            Ink::Device(_) => Ink::Device(space),
            Ink::Other => Ink::Other,
        }
    }

    fn named_color(&mut self, name: &[u8], place: &Place<'_, 'a>, depth: usize) -> Ink {
        match name {
            b"DeviceGray" => return self.device(Space::Gray, place, depth),
            b"DeviceRGB" => return self.device(Space::Rgb, place, depth),
            b"DeviceCMYK" => return self.device(Space::Cmyk, place, depth),
            b"Pattern" => return Ink::Other,
            _ => {}
        }
        if let Some(space) = place.resources.color_spaces.get::<Object<'a>>(name) {
            self.inherited(place);
            return self.color(&space, place, depth + 1);
        }
        // The short names of pictures inside a content stream.
        match name {
            b"G" => self.device(Space::Gray, place, depth),
            b"RGB" => self.device(Space::Rgb, place, depth),
            b"CMYK" => self.device(Space::Cmyk, place, depth),
            _ => {
                self.unread = true;
                Ink::Other
            }
        }
    }

    fn color(&mut self, space: &Object<'_>, place: &Place<'_, 'a>, depth: usize) -> Ink {
        if depth > 8 {
            self.unread = true;
            return Ink::Other;
        }
        let items = match space {
            Object::Name(name) => return self.named_color(name, place, depth),
            Object::Array(items) => items,
            _ => {
                self.unread = true;
                return Ink::Other;
            }
        };
        let parts: Vec<Object<'_>> = items.filter_iter::<Object<'_>>().take(6).collect();
        let Some(Object::Name(kind)) = parts.first() else {
            self.unread = true;
            return Ink::Other;
        };
        let kind: &[u8] = kind;
        let under = match kind {
            b"ICCBased" => {
                match parts.get(1) {
                    Some(Object::Stream(stream)) => self.icc(stream),
                    _ => self.unread = true,
                }
                return Ink::Other;
            }
            b"CalGray" | b"CalRGB" | b"Lab" => return Ink::Other,
            b"Indexed" | b"I" | b"Pattern" => parts.get(1),
            b"Separation" => {
                let named = matches!(parts.get(1), Some(Object::Name(_)));
                self.tint(&parts, usize::from(named), place);
                parts.get(2)
            }
            b"DeviceN" => {
                self.inks(&parts, place);
                parts.get(2)
            }
            name if parts.len() == 1 => return self.named_color(name, place, depth),
            _ => None,
        };
        match under {
            Some(under) => self.color(under, place, depth + 1),
            // A pattern need not have anything under it.
            None => {
                self.unread |= kind != b"Pattern";
                Ink::Other
            }
        }
    }

    /// The colour says what this many inks look like in other colours, by a function that gives a
    /// number for each of those.
    fn tint(&mut self, parts: &[Object<'_>], inks: usize, place: &Place<'_, 'a>) {
        let others = parts.get(2).and_then(|space| self.others(space, place, 0));
        let right = match (others, parts.get(3)) {
            (Some(others), Some(function)) if inks > 0 => {
                self.is_function(function, inks, others, 0)
            }
            _ => false,
        };
        // When there was no time to look at all of it, nobody knows whether it is right.
        if !right && self.operations > 0 {
            self.fail("6.2.3.4", "6.2.4.4", "/ColorSpace");
        }
    }

    /// How many numbers a colour has in the space that inks are changed to. `None` for a space
    /// that can't be used for that: ISO 32000 leaves out patterns, lists of colours and other inks.
    fn others(&mut self, space: &Object<'_>, place: &Place<'_, 'a>, depth: usize) -> Option<usize> {
        let (kind, alone) = match space {
            Object::Name(name) => (name.clone(), true),
            Object::Array(items) => {
                let kind = items.filter_iter::<Object<'_>>().next();
                let Some(Object::Name(name)) = kind else {
                    return None;
                };
                (name, items.raw_iter().nth(1).is_none())
            }
            _ => return None,
        };
        match kind.as_ref() {
            b"DeviceGray" | b"DeviceRGB" | b"DeviceCMYK" => components(space),
            b"Pattern" => None,
            // Every other name alone is one that the page gives to a space.
            name if alone => {
                let named = place.resources.color_spaces.get::<Object<'a>>(name)?;
                self.inherited(place);
                if depth >= 8 {
                    return None;
                }
                self.others(&named, place, depth + 1)
            }
            b"CalGray" | b"CalRGB" | b"ICCBased" => components(space),
            b"Lab" => Some(3),
            _ => None,
        }
    }

    /// It is a function from this many numbers to that many, of a kind that ISO 32000 has, and with
    /// all that this kind needs. What a program does, and what the samples say, is not looked at.
    fn is_function(
        &mut self,
        function: &Object<'_>,
        inputs: usize,
        outputs: usize,
        depth: usize,
    ) -> bool {
        // A few functions can lead to each other in very many ways, so each one counts.
        self.operations = self.operations.saturating_sub(1);
        if self.operations == 0 || (self.operations.is_multiple_of(1024) && self.stopped()) {
            self.unread = true;
            return false;
        }
        let (dict, stream) = match function {
            Object::Dict(dict) => (dict, None),
            Object::Stream(stream) => (stream.dict(), Some(stream)),
            _ => return false,
        };
        let Some(domain) = ranges(dict, b"Domain", inputs) else {
            return false;
        };
        // Those with a stream have to say what comes out of them. The others may.
        let ends = if dict.contains_key(b"Range") {
            ranges(dict, b"Range", outputs).is_some()
        } else {
            stream.is_none()
        };
        if !ends {
            return false;
        }
        match (number(dict, b"FunctionType"), stream) {
            (Some(0.0), Some(stream)) => {
                // These may go from a higher to a lower number.
                let may = |key: &[u8], count: usize| {
                    !dict.contains_key(key) || numbers(dict, key, count).is_some()
                };
                let Some(least) = least_samples(dict, inputs, outputs) else {
                    return false;
                };
                // What is between two samples is on a line, or on a curve.
                let order = !dict.contains_key(b"Order")
                    || matches!(number(dict, b"Order"), Some(1.0 | 3.0));
                if !order || !may(b"Encode", 2 * inputs) || !may(b"Decode", 2 * outputs) {
                    return false;
                }
                // Samples that can't be read are no pass, but nobody knows that some are missing.
                let size = self.size_of_samples(stream);
                size.is_none_or(|size| size as u128 >= least)
            }
            (Some(2.0), None) => {
                // An end that is not there is one number, 0 or 1.
                let end = |key: &[u8]| {
                    if dict.contains_key(key) {
                        numbers(dict, key, outputs).is_some()
                    } else {
                        outputs == 1
                    }
                };
                let power = number(dict, b"N").filter(|power| power.is_finite());
                let (&[low, high], Some(power)) = (domain.as_slice(), power) else {
                    return false;
                };
                // Zero has no power below zero, and what is below zero has only whole powers.
                (power >= 0.0 || low > 0.0 || high < 0.0)
                    && (power.fract() == 0.0 || low >= 0.0)
                    && end(b"C0")
                    && end(b"C1")
            }
            (Some(3.0), None) => depth < 8 && self.is_joined(dict, &domain, outputs, depth),
            (Some(4.0), Some(_)) => true,
            _ => false,
        }
    }

    /// How many bytes the samples are when they are unpacked. A colour is used many times, but its
    /// samples are unpacked only once.
    fn size_of_samples(&mut self, stream: &Stream<'_>) -> Option<usize> {
        let id = stream.obj_id();
        if let Some(size) = self.samples.get(&id) {
            return *size;
        }
        let size = self.decode(stream).map(|data| data.len());
        self.samples.insert(id, size);
        size
    }

    /// The functions that this one is made of are right, and it says where each one begins.
    fn is_joined(&mut self, dict: &Dict<'_>, domain: &[f64], outputs: usize, depth: usize) -> bool {
        let (&[low, high], Some(list)) = (domain, dict.get::<Array<'_>>(b"Functions")) else {
            return false;
        };
        let count = list.raw_iter().count();
        if count == 0 || numbers(dict, b"Encode", 2 * count).is_none() {
            return false;
        }
        let Some(bounds) = numbers(dict, b"Bounds", count - 1) else {
            return false;
        };
        // Each function has a part of the numbers, which begins at its bound and ends before the
        // next one. Only the last part has its end too, so its bound can be the end itself.
        let inside = bounds.first().is_none_or(|first| low < *first)
            && bounds.last().is_none_or(|last| *last <= high);
        if !inside || !bounds.is_sorted_by(|one, next| one < next) {
            return false;
        }
        let functions: Vec<Object<'_>> = list.filter_iter::<Object<'_>>().collect();
        functions.len() == count
            && functions
                .iter()
                .all(|function| self.is_function(function, 1, outputs, depth + 1))
    }

    /// The names of a colour with many inks.
    fn inks(&mut self, parts: &[Object<'_>], place: &Place<'_, 'a>) {
        let Some(Object::Array(names)) = parts.get(1) else {
            self.unread = true;
            return;
        };
        let names: Vec<Name<'_>> = names.filter_iter::<Name<'_>>().collect();
        self.tint(parts, names.len(), place);
        let most = if self.part == 1 { 8 } else { 32 };
        if names.len() > most {
            self.fail("6.1.12", "6.1.13", "/DeviceN");
        }
        let colorants = match parts.get(4) {
            Some(Object::Dict(more)) => more.get::<Dict<'_>>(b"Colorants"),
            _ => None,
        };
        let plain = |n: &Name<'_>| {
            matches!(
                n.as_ref(),
                b"Cyan" | b"Magenta" | b"Yellow" | b"Black" | b"None" | b"All"
            )
        };
        let told = |n: &Name<'_>| colorants.as_ref().is_some_and(|c| c.contains_key(n));
        if !names.iter().all(|n| plain(n) || told(n)) {
            self.fail("", "6.2.4.4", "/Colorants");
        }
    }

    fn icc(&mut self, stream: &Stream<'_>) {
        if !self.profiles.insert(stream.obj_id()) {
            return;
        }
        let Some(data) = self.decode(stream) else {
            return;
        };
        let part = self.part;
        if !Profile::read(&data).is_some_and(|p| p.fits(stream, part)) {
            self.fail("6.2.3.2", "6.2.4.2", "/ICCBased");
        }
    }

    /// Something is drawn with this colour.
    fn paint(&mut self, ink: Ink) {
        let Ink::Device(space) = ink else { return };
        let covered = match space {
            Space::Gray => self.intent.is_some(),
            space => self.intent == Some(space),
        };
        if !covered {
            let name = match space {
                Space::Gray => "/DeviceGray",
                Space::Rgb => "/DeviceRGB",
                Space::Cmyk => "/DeviceCMYK",
            };
            self.fail("6.2.3.3", "6.2.4.3", name);
        }
    }

    fn rendering(&mut self, intent: &[u8]) {
        let known: [&[u8]; 4] = [
            b"RelativeColorimetric",
            b"AbsoluteColorimetric",
            b"Perceptual",
            b"Saturation",
        ];
        if !known.contains(&intent) {
            self.fail("6.2.9", "6.2.6", "rendering intent");
        }
    }

    // Every object of the file, whatever leads to it.

    fn object(&mut self, object: &Object<'a>, depth: usize) {
        if depth > self.limits.max_depth {
            self.unread = true;
            return;
        }
        match object {
            Object::Name(name) => self.name(name),
            Object::String(text) => {
                let most = if self.part == 1 { 65_535 } else { 32_767 };
                if text.as_bytes().len() > most {
                    self.fail("6.1.12", "6.1.13", "string");
                }
            }
            Object::Array(items) => {
                let mut count = 0;
                for item in items.raw_iter() {
                    count += 1;
                    if let MaybeRef::NotRef(item) = item {
                        self.object(&item, depth + 1);
                    }
                }
                if count > 8191 {
                    self.fail("6.1.12", "", "array");
                }
            }
            Object::Dict(dict) => self.dict(dict, depth),
            Object::Stream(stream) => {
                self.dict(stream.dict(), depth);
                self.stream(stream);
            }
            Object::Null(_) | Object::Boolean(_) | Object::Number(_) => {}
        }
    }

    fn name(&mut self, name: &[u8]) {
        if name.len() > 127 {
            self.fail("6.1.12", "6.1.13", "name");
        }
    }

    fn dict(&mut self, dict: &Dict<'a>, depth: usize) {
        if dict.len() > 4095 {
            self.fail("6.1.12", "", "dictionary");
        }
        for (key, value) in dict.entries() {
            self.name(&key);
            if let MaybeRef::NotRef(value) = value {
                self.object(&value, depth + 1);
            }
        }
        // Parts of the structure of a document have an S and a P too.
        let untyped = !dict.contains_key(b"Type") && !dict.contains_key(b"P");
        if untyped || is(dict, b"Type", b"Action") {
            if let Some(kind) = dict.get::<Name<'a>>(b"S") {
                self.action(dict, &kind);
            }
        }
        let widget = is(dict, b"Subtype", b"Widget");
        if dict.contains_key(b"AA") {
            if is(dict, b"Type", b"Page") {
                self.fail("", "6.5.2", "/Page /AA");
            } else if is(dict, b"Type", b"Catalog") {
                self.fail("6.6.2", "6.5.2", "/Catalog /AA");
            } else {
                self.fail("6.6.2", "6.4.1", "/AA");
            }
        }
        if widget && dict.contains_key(b"A") {
            self.fail("6.9", "6.4.1", "/Widget /A");
        }
        if dict.contains_key(b"Metadata") {
            if let Some(stream) = dict.get::<Stream<'a>>(b"Metadata") {
                let packet = stream.dict();
                if !is(packet, b"Type", b"Metadata") || !is(packet, b"Subtype", b"XML") {
                    self.fail("6.7.2", "6.6.2.1", "/Metadata /Type /Subtype");
                }
                if packet.contains_key(b"Filter") {
                    self.fail("6.7.2", "", "/Metadata /Filter");
                }
            } else {
                self.fail("6.7.2", "6.6.2.1", "/Metadata");
            }
        }
        let group = dict.get::<Dict<'a>>(b"Group");
        if group.is_some_and(|g| is(&g, b"S", b"Transparency")) {
            self.fail("6.4", "", "/Group /Transparency");
        }
        if is(dict, b"Type", b"Page") && dict.contains_key(b"PresSteps") {
            self.fail("", "6.10", "/PresSteps");
        }
        if dict.contains_key(b"EF") {
            self.fail("6.1.11", "", "/EF");
            self.files.push(dict.clone());
        }
        if self.part == 3 && dict.contains_key(b"AF") {
            self.naming.push(dict.clone());
        }
    }

    /// The files that belong to a part of the document. Only some of its parts can have any.
    fn associated(&mut self, root: &Dict<'a>) {
        let naming = std::mem::take(&mut self.naming);
        if naming.is_empty() {
            return;
        }
        let mut owners = self.owners(root);
        owners.extend(&self.used_properties);
        let mut elsewhere = 0;
        for owner in &naming {
            if owners.contains(&identity(owner)) {
                self.link(owner);
            } else {
                elsewhere += 1;
                self.fail("", "6.8", "/AF");
            }
        }
        tracing::debug!(
            naming = naming.len(),
            elsewhere,
            owners = owners.len(),
            "looked for the parts that attached files belong to"
        );
    }

    /// The files in the list of something that may have one.
    fn link(&mut self, owner: &Dict<'_>) {
        self.belong(all_dicts(owner.get::<Array<'_>>(b"AF")));
    }

    /// Something that may have files has these. Each one is a file, and it is inside this document.
    fn belong(&mut self, files: Option<Vec<Dict<'_>>>) {
        let inside = |file: &Dict<'_>| {
            let data = file.get::<Dict<'_>>(b"EF");
            data.is_some_and(|data| !streams(&data).is_empty())
        };
        match files {
            Some(files) if files.iter().all(inside) => {
                self.linked.extend(files.iter().map(identity));
            }
            _ => self.fail("", "6.8", "/AF"),
        }
    }

    /// A part of a page is marked as one that files belong to. They are in the properties, which
    /// have a name or are written there themselves, or the name is that of the files.
    fn marked(&mut self, properties: &Object<'_>, place: &Place<'_, 'a>) {
        if self.part != 3 {
            return;
        }
        match properties {
            Object::Name(name) => {
                let named = place.resources.properties.get::<Object<'a>>(name);
                if named.is_some() {
                    self.inherited(place);
                }
                match named {
                    Some(Object::Dict(list)) if list.contains_key(b"AF") => {
                        self.used_properties.insert(identity(&list));
                    }
                    Some(Object::Dict(file)) => self.belong(Some(vec![file])),
                    Some(Object::Array(files)) => {
                        let files = all_dicts(Some(files));
                        self.belong(files.filter(|files| !files.is_empty()));
                    }
                    _ => self.belong(None),
                }
            }
            Object::Dict(list) => self.link(list),
            _ => self.belong(None),
        }
    }

    /// The parts of the document that files can belong to: the document, its pages and their
    /// notes, the pictures and forms that these lead to, and the parts of its structure. What
    /// nothing leads to is not among them. The lists of properties are found where they are used.
    fn owners(&self, root: &Dict<'a>) -> HashSet<Id> {
        let mut owners = HashSet::from([identity(root)]);
        let mut drawings: Vec<Stream<'a>> = Vec::new();
        let mut named: Vec<Resources<'a>> = Vec::new();
        for page in self.doc.raw_pdf().pages().iter() {
            let raw = page.raw();
            owners.insert(identity(raw));
            named.push(page.resources().clone());
            drawings.extend(raw.get::<Stream<'a>>(b"Thumb"));
            for note in dicts(raw.get::<Array<'a>>(b"Annots")) {
                owners.insert(identity(&note));
                let looks = note.get::<Dict<'a>>(b"AP").unwrap_or_default();
                for key in looks.keys() {
                    match looks.get::<Object<'a>>(&key) {
                        Some(Object::Stream(look)) => drawings.push(look),
                        Some(Object::Dict(states)) => drawings.extend(streams(&states)),
                        _ => {}
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        while !self.stopped() {
            if let Some(drawing) = drawings.pop() {
                let dict = drawing.dict();
                let is_image = is(dict, b"Subtype", b"Image");
                let is_known = is_image || is(dict, b"Subtype", b"Form");
                if is_known && owners.insert(identity(dict)) {
                    if is_image {
                        drawings.extend(dict.get::<Stream<'a>>(b"SMask"));
                        drawings.extend(dict.get::<Stream<'a>>(b"Mask"));
                    } else {
                        named.extend(resources_of(dict));
                    }
                }
            } else if let Some(list) = named.pop() {
                if !seen.insert(lists(&list)) {
                    continue;
                }
                drawings.extend(streams(&list.x_objects));
                // The letters of a font can be drawings.
                let fonts = inner_dicts(&list.fonts);
                named.extend(fonts.iter().filter_map(resources_of));
                let mut settings = inner_dicts(&list.ext_g_states);
                for key in list.patterns.keys() {
                    match list.patterns.get::<Object<'a>>(&key) {
                        Some(Object::Stream(tile)) => named.extend(resources_of(tile.dict())),
                        Some(Object::Dict(pattern)) => {
                            settings.extend(pattern.get::<Dict<'a>>(b"ExtGState"));
                        }
                        _ => {}
                    }
                }
                let masks = settings
                    .iter()
                    .filter_map(|s| s.get::<Dict<'a>>(b"SMask"))
                    .filter_map(|mask| mask.get::<Stream<'a>>(b"G"));
                drawings.extend(masks);
            } else {
                break;
            }
        }
        let below = |part: &Dict<'a>| match part.get::<Object<'a>>(b"K") {
            Some(Object::Dict(one)) => vec![one],
            Some(Object::Array(list)) => dicts(Some(list)),
            _ => Vec::new(),
        };
        let tree = root.get::<Dict<'a>>(b"StructTreeRoot");
        let mut open = tree.as_ref().map(below).unwrap_or_default();
        while let Some(part) = open.pop() {
            if self.stopped() {
                break;
            }
            // A part of the structure can also name marked content or an object of a page.
            let typed = !part.contains_key(b"Type") || is(&part, b"Type", b"StructElem");
            if typed && part.contains_key(b"S") && owners.insert(identity(&part)) {
                open.extend(below(&part));
            }
        }
        owners
    }

    fn action(&mut self, dict: &Dict<'a>, kind: &[u8]) {
        let forbidden = match kind {
            b"JavaScript" | b"Launch" | b"Sound" | b"Movie" | b"ResetForm" | b"ImportData"
            | b"Hide" | b"SetOCGState" | b"Rendition" | b"Trans" | b"GoTo3DView" | b"SetState"
            | b"NOP" => true,
            b"GoToE" => self.part == 1,
            b"Named" => dict.get::<Name<'a>>(b"N").is_some_and(|n| {
                !matches!(
                    n.as_ref(),
                    b"NextPage" | b"PrevPage" | b"FirstPage" | b"LastPage"
                )
            }),
            _ => false,
        };
        if forbidden {
            let kind = String::from_utf8_lossy(kind);
            self.fail("6.6.1", "6.5.1", &format!("/{kind}"));
        }
    }

    fn stream(&mut self, stream: &Stream<'a>) {
        let dict = stream.dict();
        if [&b"F"[..], b"FFilter", b"FDecodeParms"]
            .iter()
            .any(|key| dict.contains_key(key))
        {
            self.fail("6.1.7", "6.1.7.1", "stream /F");
        }
        for (filter, parameters) in filters(dict) {
            let right = match filter.as_ref() {
                b"ASCIIHexDecode" | b"ASCII85Decode" | b"FlateDecode" | b"RunLengthDecode"
                | b"CCITTFaxDecode" | b"JBIG2Decode" | b"DCTDecode" => true,
                b"JPXDecode" => self.part != 1,
                // Only when it does nothing.
                b"Crypt" => {
                    let name = parameters.and_then(|p| p.get::<Name<'a>>(b"Name"));
                    self.part != 1 && name.is_none_or(|n| *n == *b"Identity")
                }
                _ => false,
            };
            if !right {
                let known: [&[u8]; 3] = [b"LZWDecode", b"JPXDecode", b"Crypt"];
                let known = known.into_iter().find(|k| **k == *filter);
                let known = String::from_utf8_lossy(known.unwrap_or(b"Filter"));
                self.fail("6.1.10", "6.1.7.2", &format!("/{known}"));
            }
        }
        if is(dict, b"Type", b"ObjStm") || is(dict, b"Type", b"XRef") {
            self.fail("6.1.4", "", "/ObjStm");
        }
        if is(dict, b"Subtype", b"Image") {
            self.picture(dict);
        } else if is(dict, b"Subtype", b"PS") {
            self.fail("6.2.7", "6.2.9", "/PS");
        } else if is(dict, b"Subtype", b"Form") {
            let script = dict.contains_key(b"PS") || is(dict, b"Subtype2", b"PS");
            if script || dict.contains_key(b"OPI") {
                self.fail("6.2.5", "6.2.9", "/Form");
            }
            if dict.contains_key(b"Ref") {
                self.fail("6.2.6", "6.2.9", "/Ref");
            }
        }
    }

    fn picture(&mut self, dict: &Dict<'a>) {
        for key in ["Alternates", "OPI"] {
            if dict.contains_key(key) {
                self.fail("6.2.4", "6.2.8", &format!("/{key}"));
            }
        }
        if dict.get::<bool>(b"Interpolate") == Some(true) {
            self.fail("6.2.4", "6.2.8", "/Interpolate");
        }
        if let Some(intent) = dict.get::<Name<'a>>(b"Intent") {
            self.rendering(&intent);
        }
        // Here it is the key itself, while a graphics state may say that there is none.
        if dict.contains_key(b"SMask") || number(dict, b"SMaskInData").is_some_and(|n| n != 0.0) {
            self.fail("6.4", "", "/SMask");
        }
    }

    fn catalog(&mut self, root: &Dict<'a>) {
        if let Some(names) = root.get::<Dict<'a>>(b"Names") {
            if names.contains_key(b"JavaScript") {
                self.fail("6.6.1", "6.5.1", "/Names /JavaScript");
            }
            if names.contains_key(b"EmbeddedFiles") {
                self.fail("6.1.11", "", "/EmbeddedFiles");
            }
            if names.contains_key(b"AlternatePresentations") {
                self.fail("", "6.10", "/AlternatePresentations");
            }
        }
        if let Some(form) = root.get::<Dict<'a>>(b"AcroForm") {
            if form.get::<bool>(b"NeedAppearances") == Some(true) {
                self.fail("6.9", "6.4.1", "/NeedAppearances");
            }
            if form.contains_key(b"XFA") {
                self.fail("", "6.4.2", "/XFA");
            }
        }
        if root.get::<bool>(b"NeedsRendering") == Some(true) {
            self.fail("", "6.4.2", "/NeedsRendering");
        }
        if root.contains_key(b"Requirements") {
            self.fail("", "6.11", "/Requirements");
        }
        let rights = root.get::<Dict<'a>>(b"Perms");
        if rights.is_some_and(|p| p.keys().any(|k| !matches!(k.as_ref(), b"UR3" | b"DocMDP"))) {
            self.fail("", "6.1.12", "/Perms");
        }
        let Some(layers) = root.get::<Dict<'a>>(b"OCProperties") else {
            return;
        };
        self.fail("6.1.13", "", "/OCProperties");
        let groups = self.references(layers.get::<Array<'a>>(b"OCGs"));
        let more = dicts(layers.get::<Array<'a>>(b"Configs"));
        let mut names = HashSet::new();
        for layers in layers.get::<Dict<'a>>(b"D").into_iter().chain(more) {
            let name = layers.get::<Text<'a>>(b"Name");
            let name = name.map(|n| n.as_bytes().to_vec()).unwrap_or_default();
            if name.is_empty() || !names.insert(name) {
                self.fail("", "6.9", "/OCProperties /Name");
            }
            if layers.contains_key(b"AS") {
                self.fail("", "6.9", "/OCProperties /AS");
            }
            if let Some(order) = layers.get::<Array<'a>>(b"Order") {
                if !groups.is_subset(&self.references(Some(order))) {
                    self.fail("", "6.9", "/OCProperties /Order");
                }
            }
        }
    }

    /// The numbers of the objects in a list, and in the lists in it.
    fn references(&mut self, list: Option<Array<'a>>) -> HashSet<ObjectIdentifier> {
        let xref = self.doc.raw_pdf().xref();
        let mut found = HashSet::new();
        let mut open: Vec<(Array<'a>, usize)> = list.into_iter().map(|l| (l, 0)).collect();
        while let Some((list, depth)) = open.pop() {
            if depth > self.limits.max_depth {
                self.unread = true;
                break;
            }
            for item in list.raw_iter() {
                match item {
                    MaybeRef::Ref(id) => {
                        let id = ObjectIdentifier::from(id);
                        // A list with a number of its own, but only once: it can be in itself.
                        if found.insert(id) {
                            open.extend(xref.get::<Array<'a>>(id).map(|l| (l, depth + 1)));
                        }
                    }
                    MaybeRef::NotRef(Object::Array(inner)) => open.push((inner, depth + 1)),
                    MaybeRef::NotRef(_) => {}
                }
            }
        }
        found
    }

    // What is drawn.

    fn pages(&mut self) {
        for page in self.doc.raw_pdf().pages().iter() {
            if self.stopped() {
                return;
            }
            for area in [page.media_box(), page.crop_box()] {
                let sides = [area.x1 - area.x0, area.y1 - area.y0];
                if sides.iter().any(|s| !(3.0..=14_400.0).contains(&s.abs())) {
                    self.fail("", "6.1.13", "page size");
                }
            }
            let raw = page.raw();
            let place = Place {
                resources: page.resources(),
                own: true,
                depth: 0,
            };
            self.transparent = false;
            let group = raw.get::<Dict<'a>>(b"Group");
            let blended = group.and_then(|g| g.get::<Object<'a>>(b"CS"));
            if let Some(space) = &blended {
                let ink = self.color(space, &place, 0);
                self.paint(ink);
            }
            let state = self.start(&place);
            let data = self.contents(raw);
            self.run(&data, &place, state);
            if let Some(list) = raw.get::<Array<'a>>(b"Annots") {
                for note in list.filter_iter::<Dict<'a>>() {
                    self.annotation(&note, &place);
                }
            }
            if self.transparent && blended.is_none() && self.intent.is_none() {
                self.fail("", "6.2.10", "/Page /Group");
            }
        }
    }

    fn start(&mut self, place: &Place<'_, 'a>) -> State {
        let ink = self.device(Space::Gray, place, 0);
        State {
            fill: ink,
            stroke: ink,
            mode: 0,
            font: None,
        }
    }

    fn contents(&mut self, page: &Dict<'a>) -> Vec<u8> {
        let streams = match page.get::<Object<'a>>(b"Contents") {
            Some(Object::Stream(stream)) => vec![stream],
            Some(Object::Array(list)) => list.filter_iter::<Stream<'a>>().collect(),
            _ => Vec::new(),
        };
        let mut data = Vec::new();
        for stream in streams {
            data.extend(self.decode(&stream).unwrap_or_default());
            data.push(b'\n');
        }
        data
    }

    /// Something is named that the stream itself has no list for.
    fn inherited(&mut self, place: &Place<'_, 'a>) {
        if !place.own {
            self.fail("", "6.2.2", "/Resources");
        }
    }

    fn run(&mut self, data: &[u8], place: &Place<'_, 'a>, mut state: State) {
        if place.depth > self.limits.max_xobject_depth {
            self.unread = true;
            return;
        }
        let data = [data, b"\n", END].concat();
        let mut operations = UntypedIter::new(&data);
        let mut saved = Vec::new();
        let mut ended = false;
        while let Some(operation) = operations.next() {
            self.operations = self.operations.saturating_sub(1);
            if self.operations == 0 || (self.operations.is_multiple_of(1024) && self.stopped()) {
                break;
            }
            let operator: &[u8] = operation.operator;
            let last = operation.operands().last();
            let name = match last {
                Some(Object::Name(name)) => Some(name),
                _ => None,
            };
            match operator {
                b"q" => {
                    saved.push(state);
                    if saved.len() > 28 {
                        self.fail("6.1.12", "6.1.13", "q");
                    }
                }
                b"Q" => state = saved.pop().unwrap_or(state),
                b"g" => state.fill = self.device(Space::Gray, place, 0),
                b"G" => state.stroke = self.device(Space::Gray, place, 0),
                b"rg" => state.fill = self.device(Space::Rgb, place, 0),
                b"RG" => state.stroke = self.device(Space::Rgb, place, 0),
                b"k" => state.fill = self.device(Space::Cmyk, place, 0),
                b"K" => state.stroke = self.device(Space::Cmyk, place, 0),
                b"cs" | b"CS" => {
                    if let Some(name) = name {
                        let ink = self.named_color(name, place, 0);
                        if operator == b"cs" {
                            state.fill = ink;
                        } else {
                            state.stroke = ink;
                        }
                    }
                }
                b"scn" | b"SCN" => {
                    if let Some(name) = name {
                        self.pattern(name, place);
                    }
                }
                b"f" | b"F" | b"f*" => self.paint(state.fill),
                b"S" | b"s" => self.paint(state.stroke),
                b"B" | b"B*" | b"b" | b"b*" => {
                    self.paint(state.fill);
                    self.paint(state.stroke);
                }
                b"Tr" => {
                    if let Some(Object::Number(mode)) = last {
                        state.mode = mode.as_i64();
                    }
                }
                b"Tf" => {
                    state.font = match operation.operands().next() {
                        Some(Object::Name(name)) => {
                            let font = place.resources.get_font(name);
                            if font.is_some() {
                                self.inherited(place);
                            }
                            font.map(|font| self.font(font, place))
                        }
                        _ => None,
                    };
                    self.unread |= state.font.is_none();
                }
                b"Tj" | b"TJ" | b"'" | b"\"" => {
                    if let Some(shown) = last {
                        self.show(shown, &state);
                    }
                }
                b"gs" => match name.and_then(|n| place.resources.get_ext_g_state(n)) {
                    Some(settings) => {
                        self.inherited(place);
                        self.settings(&settings, place, &mut state);
                    }
                    None => self.unread = true,
                },
                b"ri" => {
                    if let Some(name) = name {
                        self.rendering(name);
                    }
                }
                b"Do" => match name.and_then(|n| place.resources.get_x_object(n)) {
                    Some(stream) => {
                        self.inherited(place);
                        self.draw(&stream, place, state);
                    }
                    None => self.unread = true,
                },
                b"sh" => match name.and_then(|n| place.resources.get_shading(n)) {
                    Some(shading) => {
                        self.inherited(place);
                        self.shading(&shading, place);
                    }
                    None => self.unread = true,
                },
                b"BI" => {
                    if let Some(Object::Stream(stream)) = last {
                        self.inline(stream.dict());
                        self.image(stream.dict(), place, state);
                    }
                }
                b"BDC" | b"BMC" | b"MP" | b"DP" => {
                    let mut operands = operation.operands();
                    let files =
                        matches!(operands.next(), Some(Object::Name(tag)) if **tag == *b"AF");
                    match operands.next() {
                        _ if !files => {}
                        Some(properties) if operator == b"BDC" => self.marked(properties, place),
                        // Files belong to a part of the page, not to a point, and it names them.
                        _ if self.part == 3 => self.fail("", "6.8", "/AF"),
                        _ => {}
                    }
                }
                END => ended = true,
                b"w" | b"J" | b"j" | b"M" | b"d" | b"i" | b"cm" | b"m" | b"l" | b"c" | b"v"
                | b"y" | b"h" | b"re" | b"n" | b"W" | b"W*" | b"BT" | b"ET" | b"Tc" | b"Tw"
                | b"Tz" | b"TL" | b"Ts" | b"Td" | b"TD" | b"Tm" | b"T*" | b"d0" | b"d1" | b"SC"
                | b"sc" | b"EMC" | b"BX" | b"EX" => {}
                _ => self.fail("6.2.10", "6.2.2", "operator"),
            }
        }
        self.unread |= !ended;
    }

    fn settings(&mut self, dict: &Dict<'a>, place: &Place<'_, 'a>, state: &mut State) {
        if dict.contains_key(b"TR") {
            self.fail("6.2.8", "6.2.5", "/TR");
        }
        if dict.contains_key(b"TR2") && !is(dict, b"TR2", b"Default") {
            self.fail("6.2.8", "6.2.5", "/TR2");
        }
        if dict.contains_key(b"HTP") {
            self.fail("", "6.2.5", "/HTP");
        }
        let screen = dict.get::<Object<'a>>(b"HT");
        if let Some((screen, _)) = screen.as_ref().and_then(dict_or_stream) {
            let kind = number(screen, b"HalftoneType");
            if screen.contains_key(b"HalftoneName") || !matches!(kind, Some(1.0 | 5.0)) {
                self.fail("", "6.2.5", "/HT");
            }
        }
        if let Some(intent) = dict.get::<Name<'a>>(b"RI") {
            self.rendering(&intent);
        }
        for key in ["CA", "ca"] {
            if number(dict, key.as_bytes()).is_some_and(|value| value != 1.0) {
                self.transparent = true;
                self.fail("6.4", "", &format!("/{key}"));
            }
        }
        let modes: Vec<Name<'a>> = match dict.get::<Object<'a>>(b"BM") {
            Some(Object::Name(mode)) => vec![mode],
            Some(Object::Array(modes)) => modes.filter_iter::<Name<'a>>().collect(),
            _ => Vec::new(),
        };
        for mode in modes {
            match mode.as_ref() {
                b"Normal" | b"Compatible" => {}
                b"Multiply" | b"Screen" | b"Overlay" | b"Darken" | b"Lighten" | b"ColorDodge"
                | b"ColorBurn" | b"HardLight" | b"SoftLight" | b"Difference" | b"Exclusion"
                | b"Hue" | b"Saturation" | b"Color" | b"Luminosity" => {
                    self.transparent = true;
                    self.fail("6.4", "", "/BM");
                }
                _ => self.fail("6.4", "6.2.10", "/BM"),
            }
        }
        if dict.contains_key(b"SMask") && !is(dict, b"SMask", b"None") {
            self.transparent = true;
            self.fail("6.4", "", "/ExtGState /SMask");
            let mask = dict.get::<Dict<'a>>(b"SMask");
            if let Some(group) = mask.and_then(|m| m.get::<Stream<'a>>(b"G")) {
                let start = self.start(place);
                self.form(&group, place, start);
            }
        }
        let font = dicts(dict.get::<Array<'a>>(b"Font"));
        if let Some(font) = font.into_iter().next() {
            state.font = Some(self.font(font, place));
        }
    }

    fn draw(&mut self, stream: &Stream<'a>, place: &Place<'_, 'a>, state: State) {
        if is(stream.dict(), b"Subtype", b"Image") {
            self.transparent |= stream.dict().get::<Stream<'a>>(b"SMask").is_some();
            self.image(stream.dict(), place, state);
        } else if is(stream.dict(), b"Subtype", b"Form") {
            self.form(stream, place, state);
        }
    }

    /// The rules for pictures that are no objects of their own.
    fn inline(&mut self, dict: &Dict<'_>) {
        let smooth = dict.get::<bool>(b"Interpolate").or(dict.get::<bool>(b"I"));
        if smooth == Some(true) {
            self.fail("6.2.4", "6.2.8", "/Interpolate");
        }
        let lzw = |key: &[u8]| {
            let filters: Vec<Name<'_>> = match dict.get::<Object<'_>>(key) {
                Some(Object::Name(name)) => vec![name],
                Some(Object::Array(names)) => names.filter_iter::<Name<'_>>().collect(),
                _ => Vec::new(),
            };
            let long = |name: &Name<'_>| matches!(name.as_ref(), b"LZW" | b"LZWDecode");
            filters.iter().any(long)
        };
        if lzw(b"Filter") || lzw(b"F") {
            self.fail("6.1.10", "6.1.7.2", "/LZWDecode");
        }
        if let Some(intent) = dict.get::<Name<'_>>(b"Intent") {
            self.rendering(&intent);
        }
    }

    fn image(&mut self, dict: &Dict<'_>, place: &Place<'_, 'a>, state: State) {
        let stencil = dict.get::<bool>(b"ImageMask").or(dict.get::<bool>(b"IM"));
        if stencil == Some(true) {
            self.paint(state.fill);
            return;
        }
        let space = dict.get::<Object<'_>>(b"ColorSpace");
        match space.or_else(|| dict.get::<Object<'_>>(b"CS")) {
            Some(space) => {
                let ink = self.color(&space, place, 0);
                self.paint(ink);
            }
            // A JPEG 2000 picture can have its colours in itself.
            None => self.unread = true,
        }
    }

    fn form(&mut self, stream: &Stream<'a>, place: &Place<'_, 'a>, state: State) {
        let dict = stream.dict();
        let own = dict.get::<Dict<'a>>(b"Resources");
        let is_own = own.is_some();
        let resources = own.map_or_else(|| place.resources.clone(), Resources::new);
        let id = identity(dict);
        if self.active.contains(&id) {
            self.unread = true;
            return;
        }
        let key = (id, lists(&resources), state);
        if let Some(&transparent) = self.forms.get(&key) {
            self.transparent |= transparent;
            return;
        }
        self.active.insert(id);
        let before = std::mem::take(&mut self.transparent);
        let place = Place {
            resources: &resources,
            own: is_own,
            depth: place.depth + 1,
        };
        let group = dict.get::<Dict<'a>>(b"Group");
        self.transparent = group.as_ref().is_some_and(|g| is(g, b"S", b"Transparency"));
        if let Some(space) = group.and_then(|g| g.get::<Object<'a>>(b"CS")) {
            let ink = self.color(&space, &place, 0);
            self.paint(ink);
        }
        if let Some(data) = self.decode(stream) {
            self.run(&data, &place, state);
        }
        self.active.remove(&id);
        self.forms.insert(key, self.transparent);
        self.transparent |= before;
    }

    fn pattern(&mut self, name: &Name<'_>, place: &Place<'_, 'a>) {
        let Some(pattern) = place.resources.get_pattern(name) else {
            self.unread = true;
            return;
        };
        self.inherited(place);
        match &pattern {
            Object::Stream(tile) => {
                let start = self.start(place);
                self.form(tile, place, start);
            }
            Object::Dict(dict) => {
                if let Some(shading) = dict.get::<Object<'a>>(b"Shading") {
                    self.shading(&shading, place);
                }
                if let Some(settings) = dict.get::<Dict<'a>>(b"ExtGState") {
                    let mut state = self.start(place);
                    self.settings(&settings, place, &mut state);
                }
            }
            _ => self.unread = true,
        }
    }

    fn shading(&mut self, shading: &Object<'a>, place: &Place<'_, 'a>) {
        let space = dict_or_stream(shading).and_then(|(d, _)| d.get::<Object<'a>>(b"ColorSpace"));
        match space {
            Some(space) => {
                let ink = self.color(&space, place, 0);
                self.paint(ink);
            }
            None => self.unread = true,
        }
    }

    fn annotation(&mut self, note: &Dict<'a>, place: &Place<'_, 'a>) {
        let kind = note.get::<Name<'a>>(b"Subtype");
        let kind: &[u8] = kind.as_deref().unwrap_or_default();
        let allowed = match kind {
            b"Text" | b"Link" | b"FreeText" | b"Line" | b"Square" | b"Circle" | b"Highlight"
            | b"Underline" | b"Squiggly" | b"StrikeOut" | b"Stamp" | b"Ink" | b"Popup"
            | b"Widget" | b"PrinterMark" | b"TrapNet" => true,
            b"Polygon" | b"PolyLine" | b"Caret" | b"FileAttachment" | b"Watermark" | b"Redact" => {
                self.part != 1
            }
            _ => false,
        };
        if !allowed {
            self.fail("6.5.2", "6.3.1", "/Annot /Subtype");
        }
        if kind != b"Popup" {
            const HIDDEN: i64 = 1 | 2 | 32;
            const TOGGLED: i64 = 256;
            let flags = number(note, b"F").unwrap_or(0.0) as i64;
            let never = if self.part == 1 {
                HIDDEN
            } else {
                HIDDEN | TOGGLED
            };
            if flags & 4 == 0 || flags & never != 0 {
                self.fail("6.5.3", "6.3.2", "/Annot /F");
            }
        }
        if number(note, b"CA").is_some_and(|value| value != 1.0) {
            self.transparent = true;
            self.fail("6.5.3", "", "/Annot /CA");
        }
        if self.part == 1 {
            let colored = [b"C".as_slice(), b"IC"].iter().any(|key| {
                note.get::<Array<'a>>(key)
                    .is_some_and(|c| c.raw_iter().next().is_some())
            });
            if colored && self.intent != Some(Space::Rgb) {
                self.fail("6.5.3", "", "/Annot /C");
            }
        }
        let Some(looks) = note.get::<Dict<'a>>(b"AP") else {
            let sides = note.get::<Array<'a>>(b"Rect");
            let sides: Vec<f64> = sides
                .iter()
                .flat_map(|r| r.filter_iter::<Number>())
                .map(|n| n.as_f64())
                .collect();
            let empty = matches!(sides[..], [a, b, c, d] if a == c && b == d);
            if !empty && !matches!(kind, b"Popup" | b"Link") {
                let one = if kind == b"Widget" { "6.9" } else { "" };
                self.fail(one, "6.3.3", "/Annot /AP");
            }
            return;
        };
        let normal = looks.get::<Object<'a>>(b"N");
        if looks.keys().any(|key| *key != *b"N") || normal.is_none() {
            self.fail("6.5.3", "6.3.3", "/AP");
        }
        let start = self.start(place);
        match &normal {
            Some(Object::Stream(look)) => self.form(look, place, start),
            Some(Object::Dict(states)) => {
                if kind != b"Widget" {
                    self.fail("6.5.3", "6.3.3", "/AP /N");
                }
                for key in states.keys() {
                    if let Some(look) = states.get::<Stream<'a>>(&key) {
                        self.form(&look, place, start);
                    }
                }
            }
            _ => {}
        }
    }

    // Letters.

    fn font(&mut self, dict: Dict<'a>, place: &Place<'_, 'a>) -> usize {
        let id = identity(&dict);
        if let Some(&at) = self.known_fonts.get(&id) {
            // A letter that is written with its own font.
            self.unread |= self.active.contains(&id);
            return at;
        }
        let at = self.fonts.len();
        self.known_fonts.insert(id, at);
        let composite = is(&dict, b"Subtype", b"Type0");
        let cmap = dict.get::<Name<'a>>(b"Encoding").filter(|_| composite);
        let units = cmap.and_then(|name| Units::of(&name));
        let spaces = if !composite {
            vec![Codes::all(1)]
        } else {
            match dict.get::<Object<'a>>(b"Encoding") {
                Some(Object::Name(name)) if name.starts_with(b"Identity-") => vec![Codes::all(2)],
                Some(Object::Stream(cmap)) if self.unicode => {
                    let data = self.decode(&cmap).unwrap_or_default();
                    let map = CMap::read(&data);
                    // One that is built on another does not say all of it.
                    if map.is_part || cmap.dict().contains_key(b"UseCMap") {
                        Vec::new()
                    } else {
                        map.spaces
                    }
                }
                _ => Vec::new(),
            }
        };
        self.fonts.push(Font {
            dict: dict.clone(),
            visible: false,
            shown: false,
            unmapped: false,
            units,
            spaces,
            codes: BTreeSet::new(),
        });
        if let Some(letters) = dict.get::<Dict<'a>>(b"CharProcs") {
            let own = dict.get::<Dict<'a>>(b"Resources");
            let is_own = own.is_some();
            let resources = own.map_or_else(|| place.resources.clone(), Resources::new);
            let place = Place {
                resources: &resources,
                own: is_own,
                depth: place.depth + 1,
            };
            // The colour of a letter is checked where the text is shown.
            let state = State {
                fill: Ink::Other,
                stroke: Ink::Other,
                mode: 0,
                font: None,
            };
            self.active.insert(id);
            for key in letters.keys() {
                if let Some(letter) = letters.get::<Stream<'a>>(&key) {
                    if let Some(data) = self.decode(&letter) {
                        self.run(&data, &place, state);
                    }
                }
            }
            self.active.remove(&id);
        }
        at
    }

    fn show(&mut self, shown: &Object<'_>, state: &State) {
        if matches!(state.mode, 0 | 2 | 4 | 6) {
            self.paint(state.fill);
        }
        if matches!(state.mode, 1 | 2 | 5 | 6) {
            self.paint(state.stroke);
        }
        let Some(font) = state.font.and_then(|at| self.fonts.get_mut(at)) else {
            return;
        };
        font.visible |= state.mode != 3;
        if !self.unicode {
            return;
        }
        match shown {
            Object::String(text) => font.take(text.as_bytes()),
            Object::Array(items) => {
                for text in items.filter_iter::<Text<'_>>() {
                    font.take(text.as_bytes());
                }
            }
            _ => {}
        }
    }

    /// The program of a font is in the file, and what the file says about it fits together.
    fn program(&mut self, font: &Font<'a>) {
        // Nobody sees its letters, so nobody needs their shapes.
        if !font.visible {
            return;
        }
        let dict = &font.dict;
        let kind = dict.get::<Name<'a>>(b"Subtype");
        let kind: &[u8] = kind.as_deref().unwrap_or_default();
        let typed = is(dict, b"Type", b"Font");
        let named = kind == b"Type3" || dict.contains_key(b"BaseFont");
        if !typed || !named {
            self.fail("6.3.2", "6.2.11.2", "/Font");
        }
        match kind {
            b"Type3" => {}
            b"Type0" => self.composite(dict),
            b"Type1" | b"MMType1" | b"TrueType" => {
                self.embedded(dict);
                self.widths(dict);
                let about = dict.get::<Dict<'a>>(b"FontDescriptor").unwrap_or_default();
                if kind == b"TrueType" {
                    self.encoding(dict, &about);
                } else if is_subset(dict) && !about.contains_key(b"CharSet") {
                    self.fail("6.3.5", "", "/CharSet");
                }
            }
            _ => self.fail("6.3.2", "6.2.11.2", "/Font /Subtype"),
        }
    }

    fn widths(&mut self, dict: &Dict<'a>) {
        let ends = (number(dict, b"FirstChar"), number(dict, b"LastChar"));
        let widths = dict.get::<Array<'a>>(b"Widths");
        let right = match (ends, widths) {
            ((Some(first), Some(last)), Some(widths)) => {
                widths.raw_iter().count() as f64 == last - first + 1.0
            }
            _ => false,
        };
        if !right {
            self.fail("6.3.2", "6.2.11.2", "/Widths");
        }
    }

    fn encoding(&mut self, dict: &Dict<'a>, about: &Dict<'a>) {
        let flags = number(about, b"Flags").unwrap_or(0.0) as i64;
        let symbols = (flags & 4) != 0;
        let encoding = dict.get::<Object<'a>>(b"Encoding");
        let right = if symbols {
            encoding.is_none()
        } else {
            let base = match encoding {
                Some(Object::Name(name)) => Some(name),
                Some(Object::Dict(dict)) => dict.get::<Name<'a>>(b"BaseEncoding"),
                _ => None,
            };
            base.is_some_and(|n| matches!(n.as_ref(), b"MacRomanEncoding" | b"WinAnsiEncoding"))
        };
        if !right {
            self.fail("6.3.7", "6.2.11.6", "/Encoding");
        }
    }

    fn composite(&mut self, dict: &Dict<'a>) {
        let Some(letters) = descendant(dict) else {
            self.fail("6.3.2", "6.2.11.2", "/DescendantFonts");
            return;
        };
        self.embedded(&letters);
        let info = letters.get::<Dict<'a>>(b"CIDSystemInfo");
        if info.is_none() {
            self.fail("6.3.3.1", "6.2.11.3.1", "/CIDSystemInfo");
        }
        let order = info.as_ref().and_then(collection);
        match dict.get::<Object<'a>>(b"Encoding") {
            Some(Object::Name(name)) => {
                if !among(CMAPS, &name) {
                    self.fail("6.3.3.3", "6.2.11.3.3", "/Encoding");
                }
                if order_of(&name).is_some_and(|needed| order != Some(needed)) {
                    self.fail("6.3.3.1", "6.2.11.3.1", "/CIDSystemInfo");
                }
            }
            Some(Object::Stream(cmap)) => {
                let theirs = match cmap.dict().get::<Object<'a>>(b"CIDSystemInfo") {
                    Some(Object::Dict(dict)) => Some(dict),
                    Some(Object::Array(list)) => dicts(Some(list)).into_iter().next(),
                    _ => None,
                };
                if let (Some(ours), Some(theirs)) = (info, theirs) {
                    let same = |key: &[u8]| {
                        let text = |dict: &Dict<'a>| {
                            dict.get::<Text<'a>>(key).map(|t| t.as_bytes().to_vec())
                        };
                        text(&ours).is_some() && text(&ours) == text(&theirs)
                    };
                    let level = |dict: &Dict<'a>| number(dict, b"Supplement").unwrap_or(0.0);
                    let covered = level(&ours) >= level(&theirs);
                    if !same(b"Registry") || !same(b"Ordering") || !covered {
                        self.fail("6.3.3.1", "6.2.11.3.1", "/CIDSystemInfo");
                    }
                } else {
                    self.unread = true;
                }
            }
            _ => self.fail("6.3.3.3", "6.2.11.3.3", "/Encoding"),
        }
        if is(&letters, b"Subtype", b"CIDFontType2") {
            let map = letters.get::<Object<'a>>(b"CIDToGIDMap");
            let right = match &map {
                Some(Object::Name(name)) => **name == *b"Identity",
                Some(Object::Stream(_)) => true,
                _ => false,
            };
            if !right {
                self.fail("6.3.3.2", "6.2.11.3.2", "/CIDToGIDMap");
            }
        }
        let about = letters.get::<Dict<'a>>(b"FontDescriptor");
        if is_subset(&letters) && !about.is_some_and(|a| a.contains_key(b"CIDSet")) {
            self.fail("6.3.5", "", "/CIDSet");
        }
    }

    fn embedded(&mut self, dict: &Dict<'a>) {
        let program = dict.get::<Dict<'a>>(b"FontDescriptor").and_then(|about| {
            [&b"FontFile"[..], b"FontFile2", b"FontFile3"]
                .into_iter()
                .find_map(|key| about.get::<Stream<'a>>(key).map(|program| (key, program)))
        });
        let Some((key, program)) = program else {
            self.fail("6.3.4", "6.2.11.4.1", "/FontFile");
            return;
        };
        let kind = program.dict().get::<Name<'a>>(b"Subtype");
        let kind: &[u8] = kind.as_deref().unwrap_or_default();
        // Each kind of font has its own kinds of programs.
        let font = dict.get::<Name<'a>>(b"Subtype");
        let font: &[u8] = font.as_deref().unwrap_or_default();
        let has_tables = matches!(font, b"TrueType" | b"CIDFontType2");
        let known = match (key, kind) {
            (b"FontFile", _) => matches!(font, b"Type1" | b"MMType1"),
            (b"FontFile2", _) => has_tables,
            (_, b"Type1C") => matches!(font, b"Type1" | b"MMType1"),
            (_, b"CIDFontType0C") => font == b"CIDFontType0",
            (_, b"OpenType") => self.part != 1,
            _ => false,
        };
        if !known {
            let what = format!("/{} /Subtype", String::from_utf8_lossy(key));
            self.fail("6.3.2", "6.2.11.2", &what);
        }
        if !self.programs.insert(program.obj_id()) {
            return;
        }
        let Some(data) = self.decode(&program) else {
            return;
        };
        let right = match key {
            b"FontFile" => {
                let length = |key: &[u8]| number(program.dict(), key);
                let lengths = [length(b"Length1"), length(b"Length2"), length(b"Length3")];
                programs::type1(&data, lengths)
            }
            b"FontFile2" => programs::sfnt(&data) == Some(Outlines::TrueType),
            _ if kind == b"OpenType" => match programs::sfnt(&data) {
                Some(Outlines::TrueType) => has_tables,
                Some(Outlines::Cff) => !has_tables,
                None => false,
            },
            _ => programs::cff(&data),
        };
        if !right {
            self.fail("6.3.4", "6.2.11.4.1", "/FontFile");
        }
    }

    /// Every letter that is shown can be read as text.
    fn meanings(&mut self, font: &Font<'a>) {
        let dict = &font.dict;
        let map = match dict.get::<Object<'a>>(b"ToUnicode") {
            Some(Object::Stream(stream)) => match self.decode(&stream) {
                Some(data) => Some(CMap::read(&data)),
                None => return,
            },
            Some(_) => {
                self.unread = true;
                return;
            }
            None => None,
        };
        if map.as_ref().is_some_and(|map| map.broken) {
            self.fail("", "6.2.11.7.2", "/ToUnicode");
            return;
        }
        let composite = is(dict, b"Subtype", b"Type0");
        // Bytes that the font has no code for are no letters that anybody can read.
        if font.unmapped {
            self.fail("", "6.2.11.7.2", "/Encoding");
            return;
        }
        // What the codes of these collections mean is known without the file.
        let info = descendant(dict).and_then(|d| d.get::<Dict<'a>>(b"CIDSystemInfo"));
        let order = info.as_ref().and_then(collection).filter(|_| composite);
        let encoding = dict.get::<Name<'a>>(b"Encoding");
        let listed = order.is_some() && encoding.and_then(|name| order_of(&name)) == order;
        if composite && font.spaces.is_empty() && !listed {
            if map.is_none() && order.is_none() {
                self.fail("", "6.2.11.7.2", "/ToUnicode");
                return;
            }
            // The codes are not known, so nobody can say which of them the map has to have.
            self.unread = true;
        }
        // Its codes are not known, so all that the map says has to be right.
        if listed && map.as_ref().is_some_and(|map| !map.is_sound()) {
            self.fail("", "6.2.11.7.2", "/ToUnicode");
            return;
        }
        // Its bytes are cut into codes by a table that is not here, so nobody can say whether they
        // are codes at all, or codes that the map of the font has.
        if listed && font.units.is_none() && font.shown {
            self.unread = true;
        }
        let is_part = map.as_ref().is_some_and(|map| map.is_part);
        for &(size, code) in &font.codes {
            let known = map.as_ref().and_then(|map| map.meaning(size, code));
            let known = match known {
                None if listed => Some(true),
                // The collection has a meaning for it, but which letter of it this is was not
                // looked up here. Or the rest of the map is in another one.
                None if order.is_some() || is_part => None,
                None if composite => Some(false),
                None => by_name(dict, code),
                known => known,
            };
            match known {
                Some(true) => {}
                Some(false) => {
                    self.fail("", "6.2.11.7.2", "/ToUnicode");
                    return;
                }
                None => self.unread = true,
            }
        }
    }

    // Files inside the file.

    fn attached(&mut self, nested: usize) {
        if self.part == 1 {
            return;
        }
        for file in std::mem::take(&mut self.files) {
            if !file.contains_key(b"F") || !file.contains_key(b"UF") {
                self.fail("", "6.8", "/Filespec /F /UF");
            }
            if self.part == 3 {
                if file.get::<Name<'a>>(b"AFRelationship").is_none() {
                    self.fail("", "6.8", "/AFRelationship");
                }
                if !self.linked.contains(&identity(&file)) {
                    self.fail("", "6.8", "/AF");
                }
            }
            let data = file.get::<Dict<'a>>(b"EF").unwrap_or_default();
            let mut streams = Vec::new();
            for key in data.keys() {
                match data.get::<Stream<'a>>(&key) {
                    Some(stream) => streams.push(stream),
                    None => self.fail("", "6.8", "/EF"),
                }
            }
            if streams.is_empty() {
                self.fail("", "6.8", "/EF");
            }
            let mut seen = HashSet::new();
            for stream in streams {
                if !seen.insert(stream.obj_id()) {
                    continue;
                }
                if self.part == 3 {
                    let kind = stream.dict().get::<Name<'a>>(b"Subtype");
                    if !kind.is_some_and(|kind| is_media_type(&kind)) {
                        self.fail("", "6.8", "/EmbeddedFile /Subtype");
                    }
                } else {
                    self.inner(&stream, nested);
                }
            }
        }
    }

    /// A file inside a file of part 2 is an archive of part 1 or 2 itself.
    fn inner(&mut self, stream: &Stream<'a>, nested: usize) {
        if nested >= MOST_NESTED {
            self.unread = true;
            return;
        }
        let Some(data) = self.decode(stream) else {
            return;
        };
        let passed = match Document::open(data, self.limits) {
            Ok(doc) => match check(&doc, self.stop, nested + 1) {
                Check::Passed(profile) => !profile.starts_with('3'),
                Check::Violations(_) => false,
                Check::Incomplete => {
                    self.unread = true;
                    return;
                }
            },
            Err(_) => false,
        };
        if !passed {
            self.fail("", "6.8", "/EmbeddedFile");
        }
    }
}

impl Font<'_> {
    fn take(&mut self, mut text: &[u8]) {
        if text.is_empty() {
            return;
        }
        self.shown = true;
        if let Some(units) = self.units {
            self.unmapped |= !units.holds(text);
            return;
        }
        while !text.is_empty() && !self.spaces.is_empty() {
            let found = (1..=text.len().min(4)).find(|&n| {
                let code = &text[..n];
                self.spaces.iter().any(|space| space.holds(code))
            });
            match found.and_then(|n| code(&text[..n])) {
                Some(code) => {
                    self.codes.insert(code);
                }
                None => self.unmapped = true,
            }
            text = &text[found.unwrap_or(1)..];
        }
    }
}

/// Nothing when there is no list, or when something else is in it.
fn all_dicts(list: Option<Array<'_>>) -> Option<Vec<Dict<'_>>> {
    let list = list?;
    let count = list.raw_iter().count();
    let found = dicts(Some(list));
    (found.len() == count).then_some(found)
}

fn dicts(list: Option<Array<'_>>) -> Vec<Dict<'_>> {
    match list {
        Some(list) => list.filter_iter::<Dict<'_>>().collect(),
        None => Vec::new(),
    }
}

/// What a dictionary has under any of its names, where that is a stream.
fn streams<'a>(dict: &Dict<'a>) -> Vec<Stream<'a>> {
    dict.keys()
        .filter_map(|key| dict.get::<Stream<'a>>(&key))
        .collect()
}

/// The same for dictionaries.
fn inner_dicts<'a>(dict: &Dict<'a>) -> Vec<Dict<'a>> {
    dict.keys()
        .filter_map(|key| dict.get::<Dict<'a>>(&key))
        .collect()
}

fn resources_of<'a>(dict: &Dict<'a>) -> Option<Resources<'a>> {
    dict.get::<Dict<'a>>(b"Resources").map(Resources::new)
}

fn descendant<'a>(font: &Dict<'a>) -> Option<Dict<'a>> {
    dicts(font.get::<Array<'a>>(b"DescendantFonts"))
        .into_iter()
        .next()
}

/// A type and a kind of it, as RFC 2045 writes them, without parameters.
fn is_media_type(name: &[u8]) -> bool {
    let token = |part: &[u8]| {
        let plain = |b: &u8| b.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?=".contains(b);
        !part.is_empty() && part.iter().all(plain)
    };
    let slash = name.iter().position(|b| *b == b'/');
    slash.is_some_and(|at| token(&name[..at]) && token(&name[at + 1..]))
}

/// The collections of letters whose meaning is known without the file.
const ORDERS: [&[u8]; 4] = [b"GB1", b"CNS1", b"Japan1", b"Korea1"];

/// Which of them a font has.
fn collection(info: &Dict<'_>) -> Option<&'static [u8]> {
    let text = |key: &[u8]| info.get::<Text<'_>>(key).map(|t| t.as_bytes().to_vec());
    let order =
        text(b"Ordering").filter(|_| text(b"Registry").as_deref() == Some(&b"Adobe"[..]))?;
    ORDERS.into_iter().find(|known| **known == *order)
}

/// Which of them the codes of a CMap of ISO 32000 lead to. None for the two that change nothing.
fn order_of(cmap: &[u8]) -> Option<&'static [u8]> {
    if !among(CMAPS, cmap) || cmap.starts_with(b"Identity-") {
        return None;
    }
    let begins = |with: &[&[u8]]| with.iter().any(|start| cmap.starts_with(start));
    let order: &[u8] = if begins(&[b"GB", b"UniGB"]) {
        b"GB1"
    } else if begins(&[b"B5pc", b"HKscs", b"ETen", b"CNS", b"UniCNS"]) {
        b"CNS1"
    } else if begins(&[b"KSC", b"UniKS"]) {
        b"Korea1"
    } else {
        b"Japan1"
    };
    Some(order)
}

/// Six capitals and a plus stand before the name of a font that has only some of its letters.
fn is_subset(font: &Dict<'_>) -> bool {
    let name = font.get::<Name<'_>>(b"BaseFont");
    name.is_some_and(|n| {
        n.get(6) == Some(&b'+') && n[..6].iter().all(|letter| letter.is_ascii_uppercase())
    })
}

/// Whether the name that a font gives this code says which letter it is.
fn by_name(font: &Dict<'_>, code: u32) -> Option<bool> {
    let whole = |name: &Name<'_>| {
        matches!(
            name.as_ref(),
            b"WinAnsiEncoding" | b"MacRomanEncoding" | b"MacExpertEncoding"
        )
    };
    match font.get::<Object<'_>>(b"Encoding")? {
        Object::Name(name) => whole(&name).then_some(true),
        Object::Dict(encoding) => {
            let mut at = 0;
            let mut found = None;
            let list = encoding.get::<Array<'_>>(b"Differences");
            for item in list.iter().flat_map(|l| l.filter_iter::<Object<'_>>()) {
                match item {
                    Object::Number(number) => at = number.as_i64(),
                    Object::Name(name) => {
                        if at == i64::from(code) {
                            found = Some(is_letter(&name));
                        }
                        at += 1;
                    }
                    _ => {}
                }
            }
            found.unwrap_or_else(|| {
                let base = encoding.get::<Name<'_>>(b"BaseEncoding");
                base.is_some_and(|b| whole(&b)).then_some(true)
            })
        }
        _ => None,
    }
}

/// `None` for a name that may or may not be in the list of Adobe, which has thousands.
fn is_letter(name: &[u8]) -> Option<bool> {
    let hex = |rest: &[u8]| {
        rest.iter()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
    };
    let letter = |code: &[u8]| {
        let code = std::str::from_utf8(code).ok();
        let code = code.and_then(|code| u32::from_str_radix(code, 16).ok());
        code.and_then(char::from_u32).is_some_and(is_real)
    };
    match name {
        // One letter or more, each with four digits.
        [b'u', b'n', b'i', rest @ ..] if !rest.is_empty() && hex(rest) => {
            let (letters, more) = rest.as_chunks::<4>();
            return Some(more.is_empty() && letters.iter().all(|code| letter(code)));
        }
        // One letter, which can have zeros before it.
        [b'u', rest @ ..] if (4..=6).contains(&rest.len()) && hex(rest) => {
            return Some(letter(rest));
        }
        _ => {}
    }
    if matches!(name, [one] if one.is_ascii_alphabetic()) || among(LETTERS, name) {
        return Some(true);
    }
    // All of its names are of letters and digits, and none is only a number.
    let stem = name.iter().position(u8::is_ascii_digit).unwrap_or(0);
    let numbered = matches!(
        &name[..stem],
        b"g" | b"G" | b"c" | b"C" | b"gid" | b"cid" | b"glyph"
    ) && name[stem..].iter().all(u8::is_ascii_digit);
    let other = numbered || !name.iter().all(u8::is_ascii_alphanumeric);
    other.then_some(false)
}

/// The filters of a stream with what they are told.
fn filters<'a>(dict: &Dict<'a>) -> Vec<(Name<'a>, Option<Dict<'a>>)> {
    match dict.get::<Object<'a>>(b"Filter") {
        Some(Object::Name(name)) => vec![(name, dict.get::<Dict<'a>>(b"DecodeParms"))],
        Some(Object::Array(names)) => {
            let told: Vec<Object<'a>> = match dict.get::<Array<'a>>(b"DecodeParms") {
                Some(told) => told.filter_iter::<Object<'a>>().collect(),
                None => Vec::new(),
            };
            let mut told = told.into_iter();
            let names: Vec<Name<'a>> = names.filter_iter::<Name<'a>>().collect();
            let pairs = names.into_iter().map(|name| match told.next() {
                Some(Object::Dict(told)) => (name, Some(told)),
                _ => (name, None),
            });
            pairs.collect()
        }
        _ => Vec::new(),
    }
}

/// Facts about the profile that depend on the file it is in.
impl Profile {
    /// Its version is one that this part knows, and it has as many colours as the stream says.
    fn fits(&self, stream: &Stream<'_>, part: u8) -> bool {
        let count = match &self.space {
            b"GRAY" => 1.0,
            b"RGB " | b"Lab " => 3.0,
            b"CMYK" => 4.0,
            _ => return false,
        };
        let known = matches!(&self.class, b"scnr" | b"mntr" | b"prtr" | b"spac");
        let newest = if part == 1 { 2 } else { 4 };
        known && self.major <= newest && number(stream.dict(), b"N") == Some(count)
    }

    fn is_output(&self) -> bool {
        matches!(&self.class, b"mntr" | b"prtr")
    }

    fn space(&self) -> Option<Space> {
        match &self.space {
            b"GRAY" => Some(Space::Gray),
            b"RGB " => Some(Space::Rgb),
            b"CMYK" => Some(Space::Cmyk),
            _ => None,
        }
    }
}

/// The numbers in this list, when there are as many as this and nothing else is in it.
fn numbers(dict: &Dict<'_>, key: &[u8], count: usize) -> Option<Vec<f64>> {
    let list = dict.get::<Array<'_>>(key)?;
    if list.raw_iter().take(count + 1).count() != count {
        return None;
    }
    let numbers = list.filter_iter::<Number>().map(|n| n.as_f64());
    let numbers: Vec<f64> = numbers.filter(|n| n.is_finite()).collect();
    (numbers.len() == count).then_some(numbers)
}

/// How many bytes the samples of a function with this many inputs and outputs are at least. They
/// follow each other without a gap. `None` when it does not say that rightly.
fn least_samples(dict: &Dict<'_>, inputs: usize, outputs: usize) -> Option<u128> {
    let bits = match number(dict, b"BitsPerSample")? {
        bits @ (1.0 | 2.0 | 4.0 | 8.0 | 12.0 | 16.0 | 24.0 | 32.0) => bits as u128,
        _ => return None,
    };
    let mut all = bits.checked_mul(outputs as u128)?;
    for size in numbers(dict, b"Size", inputs)? {
        if !(1.0..=u64::MAX as f64).contains(&size) || size.fract() != 0.0 {
            return None;
        }
        all = all.checked_mul(size as u128)?;
    }
    Some(all.div_ceil(8))
}

/// The same for pairs of numbers, when each one goes from a lower to a higher number.
fn ranges(dict: &Dict<'_>, key: &[u8], pairs: usize) -> Option<Vec<f64>> {
    let numbers = numbers(dict, key, 2 * pairs)?;
    let rises = |[low, high]: &[f64; 2]| low <= high;
    numbers
        .as_chunks::<2>()
        .0
        .iter()
        .all(rises)
        .then_some(numbers)
}

/// How many numbers a colour of this space has. `None` for one that can't stand for the colours of
/// a device: ISO 32000 leaves out Lab, Indexed and Pattern.
fn components(space: &Object<'_>) -> Option<usize> {
    let items: Vec<Object<'_>> = match space {
        Object::Name(_) => vec![space.clone()],
        Object::Array(items) => items.filter_iter::<Object<'_>>().take(3).collect(),
        _ => return None,
    };
    let Object::Name(kind) = items.first()? else {
        return None;
    };
    match kind.as_ref() {
        b"DeviceGray" | b"CalGray" | b"Separation" => Some(1),
        b"DeviceRGB" | b"CalRGB" => Some(3),
        b"DeviceCMYK" => Some(4),
        b"ICCBased" => match items.get(1)? {
            Object::Stream(stream) => match number(stream.dict(), b"N")? {
                1.0 => Some(1),
                3.0 => Some(3),
                4.0 => Some(4),
                _ => None,
            },
            _ => None,
        },
        b"DeviceN" => match items.get(1)? {
            Object::Array(names) => Some(names.raw_iter().count()),
            _ => None,
        },
        _ => None,
    }
}

const DC: &str = "http://purl.org/dc/elements/1.1/";
const PDF: &str = "http://ns.adobe.com/pdf/1.3/";
const XMP: &str = "http://ns.adobe.com/xap/1.0/";
const XML: &str = "http://www.w3.org/XML/1998/namespace";

/// How something is written in the packet.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Value {
    Plain,
    Date,
    /// Once for each language, and once for everybody.
    Languages,
    List,
}

/// The element, or something it says about itself, is of this kind.
fn has(node: &roxmltree::Node<'_, '_>, space: &str) -> bool {
    node.is_element()
        && (node.tag_name().namespace() == Some(space)
            || node.attributes().any(|a| a.namespace() == Some(space)))
}

/// The names in what an instruction for a program says: `begin="" id=""`.
fn said_by(mut text: &str) -> Vec<&str> {
    let mut names = Vec::new();
    while let Some((name, rest)) = text.split_once('=') {
        names.push(name.trim());
        let rest = rest.trim_start();
        let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            break;
        };
        let Some((_, after)) = rest[1..].split_once(quote) else {
            break;
        };
        text = after;
    }
    names
}

/// What the packet says of the file itself under this name, and how often it does.
fn values(xml: &roxmltree::Document<'_>, space: &str, name: &str, kind: Value) -> Vec<String> {
    let text = |node: roxmltree::Node<'_, '_>| -> String {
        let parts = node.descendants().filter(|n| n.is_text());
        parts.filter_map(|n| n.text()).collect()
    };
    let plain = matches!(kind, Value::Plain | Value::Date);
    let mut found = Vec::new();
    for about in descriptions(xml) {
        if let Some(value) = about.attribute((space, name)).filter(|_| plain) {
            found.push(value.into());
        }
        for node in about.children().filter(|n| n.has_tag_name((space, name))) {
            if plain {
                found.push(text(node));
                continue;
            }
            let list = if kind == Value::List { "Seq" } else { "Alt" };
            let lists = node.children().filter(|n| n.has_tag_name((RDF, list)));
            for item in lists.flat_map(|l| l.children()) {
                let everybody = item.attribute((XML, "lang")) == Some("x-default");
                if item.has_tag_name((RDF, "li")) && (kind == Value::List || everybody) {
                    found.push(text(item));
                }
            }
        }
    }
    found
}

/// Seconds from a date of a PDF or of its metadata. Both may end early.
fn moment(text: &str) -> Option<i64> {
    let text = text.trim().trim_start_matches("D:");
    // The time zone begins with a sign that is not one between the parts of a date.
    let from = text.find('T').unwrap_or_else(|| text.len().min(8));
    let zone = text.get(from..)?.find(['Z', '+', '-']).map(|at| from + at);
    let (time, zone) = text.split_at_checked(zone.unwrap_or(text.len()))?;
    let digits = |text: &str| -> String { text.chars().filter(char::is_ascii_digit).collect() };
    // A part of a second is not in the older form.
    let time = digits(time.split('.').next()?);
    let part = |from: usize, to: usize, missing: u32| match time.get(from..to) {
        Some(part) => part.parse().ok(),
        None => Some(missing),
    };
    let year: i32 = time.get(..4)?.parse().ok()?;
    let day = chrono::NaiveDate::from_ymd_opt(year, part(4, 6, 1)?, part(6, 8, 1)?)?;
    let at = day.and_hms_opt(part(8, 10, 0)?, part(10, 12, 0)?, part(12, 14, 0)?)?;
    let away = digits(zone);
    let away = |from: usize| -> i64 {
        let part = away.get(from..from + 2);
        part.and_then(|p| p.parse().ok()).unwrap_or(0)
    };
    let away = (away(0) * 60 + away(2)) * if zone.starts_with('-') { -60 } else { 60 };
    Some(at.and_utc().timestamp() - away)
}

// The maps from codes to letters.

/// Codes of one length, from the lowest to the highest value of each byte.
struct Codes {
    low: Vec<u8>,
    high: Vec<u8>,
}

impl Codes {
    fn all(size: usize) -> Self {
        Self {
            low: vec![0; size],
            high: vec![255; size],
        }
    }

    fn holds(&self, code: &[u8]) -> bool {
        let mut bytes = code.iter().zip(self.low.iter().zip(&self.high));
        code.len() == self.low.len() && bytes.all(|(b, (low, high))| (low..=high).contains(&b))
    }
}

fn code(bytes: &[u8]) -> Option<(u8, u32)> {
    let size = u8::try_from(bytes.len())
        .ok()
        .filter(|n| (1..=4).contains(n))?;
    let code = bytes.iter().fold(0, |code, b| (code << 8) | u32::from(*b));
    Some((size, code))
}

#[derive(Clone)]
enum Meaning {
    /// The text of the first code. The last unit goes up with the code. `None` is no text.
    From(Option<Rc<[u16]>>),
    /// Whether each code has a text.
    Each(Rc<[bool]>),
}

/// Codes that follow each other.
#[derive(Clone)]
struct Span {
    to: u32,
    /// The code that `meaning` begins with. The start of the span can be cut off.
    base: u32,
    meaning: Meaning,
}

struct CMap {
    spaces: Vec<Codes>,
    /// By the length and the first code. No two of them have the same code.
    spans: BTreeMap<(u8, u32), Span>,
    /// It is not written as a map is.
    broken: bool,
    /// It is built on another one.
    is_part: bool,
}

/// A text in UTF-16 with at least one letter, and only with letters.
fn text_of(bytes: &[u8]) -> Option<Rc<[u16]>> {
    let (pairs, rest) = bytes.as_chunks::<2>();
    let units: Rc<[u16]> = pairs.iter().map(|b| u16::from_be_bytes(*b)).collect();
    (rest.is_empty() && is_text(&units)).then_some(units)
}

fn is_text(units: &[u16]) -> bool {
    let mut letters = char::decode_utf16(units.iter().copied());
    !units.is_empty() && letters.all(|letter| letter.is_ok_and(is_real))
}

/// It says something. Zero and the two marks for the order of bytes don't.
fn is_real(letter: char) -> bool {
    !matches!(letter, '\0' | '\u{FEFF}' | '\u{FFFE}')
}

/// The last unit of `text` goes up from `least` to `most`, and what comes out is always a text.
/// `text` is one itself, so what stands before its last unit is right.
fn stays_text(text: &[u16], least: u32, most: u32) -> bool {
    let Some((&last, before)) = text.split_last() else {
        return false;
    };
    let unit = |further: u32| {
        let further = u16::try_from(further).ok()?;
        last.checked_add(further)
    };
    let (Some(low), Some(high)) = (unit(least), unit(most)) else {
        return false;
    };
    // The second half of a pair stays one.
    if matches!(before.last(), Some(0xD800..=0xDBFF)) {
        return low >= 0xDC00 && high <= 0xDFFF;
    }
    let free = |from: u16, to: u16| high < from || low > to;
    free(0, 0) && free(0xD800, 0xDFFF) && free(0xFEFF, 0xFEFF) && free(0xFFFE, 0xFFFE)
}

impl CMap {
    fn read(data: &[u8]) -> Self {
        let mut map = Self {
            spaces: Vec::new(),
            spans: BTreeMap::new(),
            broken: false,
            is_part: false,
        };
        let mut tokens = Tokens { data, at: 0 };
        while let Some(token) = tokens.next() {
            let whole = match token {
                Token::Word(b"begincodespacerange") => map.read_spaces(&mut tokens),
                Token::Word(b"beginbfchar") => map.read_letters(&mut tokens),
                Token::Word(b"beginbfrange") => map.read_ranges(&mut tokens),
                Token::Word(b"usecmap") => {
                    map.is_part = true;
                    Some(())
                }
                _ => Some(()),
            };
            map.broken |= whole.is_none();
        }
        map
    }

    /// `None` when the list is not whole, as in the next two.
    fn read_spaces(&mut self, tokens: &mut Tokens<'_>) -> Option<()> {
        loop {
            let low = match tokens.next()? {
                Token::Hex(low) => low?,
                Token::Word(b"endcodespacerange") => return Some(()),
                _ => return None,
            };
            let Token::Hex(high) = tokens.next()? else {
                return None;
            };
            let high = high?;
            let follows = low.iter().zip(&high).all(|(low, high)| low <= high);
            if low.len() != high.len() || !(1..=4).contains(&low.len()) || !follows {
                return None;
            }
            self.spaces.push(Codes { low, high });
        }
    }

    fn read_letters(&mut self, tokens: &mut Tokens<'_>) -> Option<()> {
        loop {
            let from = match tokens.next()? {
                Token::Hex(from) => code(&from?)?,
                Token::Word(b"endbfchar") => return Some(()),
                _ => return None,
            };
            let text = match tokens.next()? {
                Token::Hex(text) => text.and_then(|text| text_of(&text)),
                Token::Word(b"endbfchar") => return None,
                // The name of a letter is no text here.
                _ => None,
            };
            self.insert(from, from.1, Meaning::From(text));
        }
    }

    fn read_ranges(&mut self, tokens: &mut Tokens<'_>) -> Option<()> {
        loop {
            let from = match tokens.next()? {
                Token::Hex(from) => code(&from?)?,
                Token::Word(b"endbfrange") => return Some(()),
                _ => return None,
            };
            let Token::Hex(to) = tokens.next()? else {
                return None;
            };
            let to = code(&to?)?;
            let meaning = match tokens.next()? {
                Token::Hex(text) => Meaning::From(text.and_then(|text| text_of(&text))),
                Token::Open => {
                    let mut each = Vec::new();
                    loop {
                        each.push(match tokens.next()? {
                            Token::Close => break,
                            Token::Hex(text) => text.is_some_and(|t| text_of(&t).is_some()),
                            Token::Word(b"endbfrange") => return None,
                            _ => false,
                        });
                    }
                    Meaning::Each(each.into())
                }
                _ => return None,
            };
            if from.0 != to.0 || from.1 > to.1 {
                return None;
            }
            self.insert(from, to.1, meaning);
        }
    }

    /// What is said later counts, and leaves the rest of an earlier span as it was.
    fn insert(&mut self, (size, from): (u8, u32), to: u32, meaning: Meaning) {
        let before = self.spans.range_mut(..(size, from)).next_back();
        if let Some((_, span)) = before.filter(|(key, span)| key.0 == size && span.to >= from) {
            let rest = span.clone();
            span.to = from - 1;
            if rest.to > to {
                self.spans.insert((size, to + 1), rest);
            }
        }
        while let Some((&key, _)) = self.spans.range((size, from)..=(size, to)).next() {
            let rest = self.spans.remove(&key).filter(|span| span.to > to);
            if let Some(rest) = rest {
                self.spans.insert((size, to + 1), rest);
            }
        }
        let base = from;
        self.spans.insert((size, from), Span { to, base, meaning });
    }

    /// Everything that it has is a text, from the first code of each span to the last.
    fn is_sound(&self) -> bool {
        self.spans.iter().all(|(&(_, from), span)| {
            let (least, most) = (from - span.base, span.to - span.base);
            match &span.meaning {
                Meaning::From(text) => text
                    .as_ref()
                    .is_some_and(|text| stays_text(text, least, most)),
                Meaning::Each(each) => each
                    .get(least as usize..=most as usize)
                    .is_some_and(|each| each.iter().all(|is| *is)),
            }
        })
    }

    /// Whether this code has a text, or `None` when the map does not know it.
    fn meaning(&self, size: u8, code: u32) -> Option<bool> {
        let (&(length, _), span) = self.spans.range(..=(size, code)).next_back()?;
        if length != size || code > span.to {
            return None;
        }
        let further = code - span.base;
        match &span.meaning {
            Meaning::From(None) => Some(false),
            Meaning::From(Some(text)) => {
                let (last, before) = text.split_last()?;
                let last = u16::try_from(further)
                    .ok()
                    .and_then(|n| last.checked_add(n));
                Some(last.is_some_and(|last| is_text(&[before, &[last]].concat())))
            }
            Meaning::Each(each) => each.get(further as usize).copied(),
        }
    }
}

enum Token<'d> {
    /// `None` when it is no whole number of bytes.
    Hex(Option<Vec<u8>>),
    Open,
    Close,
    Word(&'d [u8]),
}

/// The words of a CMap, as far as they are needed here.
struct Tokens<'d> {
    data: &'d [u8],
    at: usize,
}

impl<'d> Iterator for Tokens<'d> {
    type Item = Token<'d>;

    fn next(&mut self) -> Option<Token<'d>> {
        let special = |b: u8| b.is_ascii_whitespace() || b"\0()<>[]{}%/".contains(&b);
        loop {
            let first = *self.data.get(self.at)?;
            self.at += 1;
            let rest = &self.data[self.at..];
            match first {
                b'%' => {
                    let line = rest.iter().position(|b| matches!(b, b'\r' | b'\n'));
                    self.at += line.unwrap_or(rest.len());
                }
                b'[' => return Some(Token::Open),
                b']' => return Some(Token::Close),
                b'<' if rest.first() == Some(&b'<') => self.at += 1,
                b'<' => {
                    let end = rest.iter().position(|b| *b == b'>')?;
                    self.at += end + 1;
                    let bytes = rest[..end].iter().filter(|b| !b.is_ascii_whitespace());
                    let digits = bytes.map(|b| char::from(*b).to_digit(16).map(|d| d as u8));
                    let digits: Option<Vec<u8>> = digits.collect();
                    return Some(Token::Hex(digits.and_then(|digits| {
                        let (pairs, rest) = digits.as_chunks::<2>();
                        let bytes = pairs.iter().map(|[high, low]| (high << 4) | low);
                        rest.is_empty().then(|| bytes.collect())
                    })));
                }
                b'(' => {
                    let (mut open, mut escaped) = (1, false);
                    let end = rest.iter().position(|b| {
                        match b {
                            _ if escaped => escaped = false,
                            b'\\' => escaped = true,
                            b'(' => open += 1,
                            b')' => open -= 1,
                            _ => {}
                        }
                        open == 0
                    });
                    self.at += end? + 1;
                }
                b if special(b) && b != b'/' => {}
                _ => {
                    let from = self.at - 1;
                    let end = rest.iter().position(|b| special(*b));
                    self.at += end.unwrap_or(rest.len());
                    return Some(Token::Word(&self.data[from..self.at]));
                }
            }
        }
    }
}
