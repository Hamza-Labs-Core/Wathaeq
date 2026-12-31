// SPDX-License-Identifier: MPL-2.0
//! The PDF/A check that needs no other program: levels 1b, 2b, 2u, 3b and 3u.
//!
//! It reads the file, its packet of metadata, and everything that a page draws. What it finds is
//! named by the clause of ISO 19005 and the part of the format, never by what the document says.
//! It does not compare the widths in a font with its program, look inside a JPEG 2000 picture or
//! at the schemas of the metadata. veraPDF does, where it is installed.
use super::Check;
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
    /// How the bytes of a text become codes. Empty when that is not known.
    spaces: Vec<Codes>,
    /// The codes that were shown, with their length in bytes.
    codes: BTreeSet<(u8, u32)>,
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
    /// Drawings that were read, and whether they let something through.
    forms: HashMap<(Id, [Id; 7], State), bool>,
    files: Vec<Dict<'a>>,
    linked: HashSet<ObjectIdentifier>,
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
        forms: HashMap::new(),
        files: Vec::new(),
        linked: HashSet::new(),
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
        if stream.dict().contains_key(b"Filter") {
            self.fail("6.7.2", "", "/Metadata /Filter");
        }
        let Some(data) = self.decode(&stream) else {
            return;
        };
        // The packet was read before, for its part and level.
        let Ok(text) = std::str::from_utf8(&data) else {
            return;
        };
        let begin = text.split("<?xpacket").nth(1).unwrap_or_default();
        let begin = begin.split("?>").next().unwrap_or_default();
        if begin.contains("bytes=") || begin.contains("encoding=") {
            self.fail("6.7.5", "6.6.2.1", "xpacket");
        }
        let Ok(xml) = roxmltree::Document::parse(text) else {
            return;
        };
        let level = values(&xml, PDFA, "conformance");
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
        for (key, space, name, date) in [
            ("Title", DC, "title", false),
            ("Author", DC, "creator", false),
            ("Subject", DC, "description", false),
            ("Keywords", PDF, "Keywords", false),
            ("Creator", XMP, "CreatorTool", false),
            ("Producer", PDF, "Producer", false),
            ("CreationDate", XMP, "CreateDate", true),
            ("ModDate", XMP, "ModifyDate", true),
        ] {
            let Some(said) = info.get::<Text<'a>>(key) else {
                continue;
            };
            let said = decode_pdf_string(said.as_bytes());
            let there = values(&xml, space, name);
            let same = match there.as_slice() {
                [one] if date => moment(&said).is_some_and(|m| Some(m) == moment(one)),
                [one] => *one == said,
                // Titles in several languages begin with the one for everybody.
                [first, ..] => name != "creator" && *first == said,
                [] => said.is_empty(),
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
        match place.resources.color_spaces.get::<Object<'a>>(key) {
            Some(other) if depth < 8 => match self.color(&other, place, depth + 1) {
                Ink::Device(_) => Ink::Device(space),
                Ink::Other => Ink::Other,
            },
            _ => Ink::Device(space),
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
            b"Separation" => parts.get(2),
            b"DeviceN" => {
                self.inks(&parts);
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

    /// The names of a colour with many inks.
    fn inks(&mut self, parts: &[Object<'_>]) {
        let Some(Object::Array(names)) = parts.get(1) else {
            self.unread = true;
            return;
        };
        let names: Vec<Name<'_>> = names.filter_iter::<Name<'_>>().collect();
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
            self.fail("", "6.4.1", "/Widget /A");
        }
        let group = dict.get::<Dict<'a>>(b"Group");
        if group.is_some_and(|g| is(&g, b"S", b"Transparency")) {
            self.fail("6.4", "", "/Group /Transparency");
        }
        if is(dict, b"Type", b"Page") && dict.contains_key(b"PresSteps") {
            self.fail("", "6.10", "/PresSteps");
        }
        if dict.get::<Dict<'a>>(b"EF").is_some() {
            self.fail("6.1.11", "", "/EF");
            self.files.push(dict.clone());
        }
        if let Some(MaybeRef::Ref(id)) = dict.get_raw::<Object<'a>>(b"AF") {
            self.linked.insert(id.into());
        }
        if let Some(list) = dict.get::<Array<'a>>(b"AF") {
            let ids = list.raw_iter().filter_map(|item| item.as_obj_ref());
            self.linked.extend(ids.map(ObjectIdentifier::from));
        }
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
        let masked = dict.contains_key(b"SMask") && !is(dict, b"SMask", b"None");
        if masked || number(dict, b"SMaskInData").is_some_and(|n| n != 0.0) {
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
        let groups = references(layers.get::<Array<'a>>(b"OCGs"), 0);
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
                if !groups.is_subset(&references(Some(order), 0)) {
                    self.fail("", "6.9", "/OCProperties /Order");
                }
            }
        }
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
                END => ended = true,
                b"w" | b"J" | b"j" | b"M" | b"d" | b"i" | b"cm" | b"m" | b"l" | b"c" | b"v"
                | b"y" | b"h" | b"re" | b"n" | b"W" | b"W*" | b"BT" | b"ET" | b"Tc" | b"Tw"
                | b"Tz" | b"TL" | b"Ts" | b"Td" | b"TD" | b"Tm" | b"T*" | b"d0" | b"d1" | b"SC"
                | b"sc" | b"MP" | b"DP" | b"BMC" | b"BDC" | b"EMC" | b"BX" | b"EX" => {}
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
        let key = (identity(dict), lists(&resources), state);
        if let Some(&transparent) = self.forms.get(&key) {
            self.transparent |= transparent;
            return;
        }
        self.forms.insert(key, false);
        let before = std::mem::take(&mut self.transparent);
        let place = Place {
            resources: &resources,
            own: is_own,
            depth: place.depth + 1,
        };
        let group = dict.get::<Dict<'a>>(b"Group");
        if let Some(space) = group.and_then(|g| g.get::<Object<'a>>(b"CS")) {
            let ink = self.color(&space, &place, 0);
            self.paint(ink);
        }
        if let Some(data) = self.decode(stream) {
            self.run(&data, &place, state);
        }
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
        if self.part == 1 {
            if number(note, b"CA").is_some_and(|value| value != 1.0) {
                self.fail("6.5.3", "", "/Annot /CA");
            }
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
            return at;
        }
        let at = self.fonts.len();
        self.known_fonts.insert(id, at);
        let spaces = if !is(&dict, b"Subtype", b"Type0") {
            vec![Codes::all(1)]
        } else {
            match dict.get::<Object<'a>>(b"Encoding") {
                Some(Object::Name(name)) if name.starts_with(b"Identity-") => vec![Codes::all(2)],
                Some(Object::Stream(cmap)) if self.unicode => {
                    let data = self.decode(&cmap).unwrap_or_default();
                    CMap::read(&data).spaces
                }
                _ => Vec::new(),
            }
        };
        self.fonts.push(Font {
            dict: dict.clone(),
            visible: false,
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
            for key in letters.keys() {
                if let Some(letter) = letters.get::<Stream<'a>>(&key) {
                    if let Some(data) = self.decode(&letter) {
                        self.run(&data, &place, state);
                    }
                }
            }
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
        match dict.get::<Object<'a>>(b"Encoding") {
            Some(Object::Name(name)) => {
                if !among(CMAPS, &name) {
                    self.fail("6.3.3.3", "6.2.11.3.3", "/Encoding");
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
        if !self.programs.insert(program.obj_id()) {
            return;
        }
        let kind = program.dict().get::<Name<'a>>(b"Subtype");
        let kind: &[u8] = kind.as_deref().unwrap_or_default();
        let known = match kind {
            b"Type1C" | b"CIDFontType0C" => true,
            b"OpenType" => self.part != 1,
            _ => false,
        };
        if key == b"FontFile3" && !known {
            self.fail("6.3.2", "6.2.11.2", "/FontFile3 /Subtype");
        }
        let Some(data) = self.decode(&program) else {
            return;
        };
        let sfnt = [&[0u8, 1, 0, 0][..], b"true", b"ttcf", b"OTTO"]
            .iter()
            .any(|start| data.starts_with(start));
        let right = match key {
            b"FontFile" => data.starts_with(b"%!") || data.first() == Some(&0x80),
            b"FontFile2" => sfnt,
            _ if kind == b"OpenType" => sfnt,
            _ => data.first() == Some(&1),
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
        let composite = is(dict, b"Subtype", b"Type0");
        // What the codes of these collections mean is known without the file.
        let collected = composite && {
            let info = descendant(dict).and_then(|d| d.get::<Dict<'a>>(b"CIDSystemInfo"));
            let order = info.and_then(|i| i.get::<Text<'a>>(b"Ordering"));
            order.is_some_and(|o| matches!(o.as_bytes(), b"GB1" | b"CNS1" | b"Japan1" | b"Korea1"))
        };
        if collected {
            return;
        }
        if composite && font.spaces.is_empty() {
            if map.is_none() {
                self.fail("", "6.2.11.7.2", "/ToUnicode");
                return;
            }
            // The codes are not known, so nobody can say which of them the map has to have.
            self.unread = true;
        }
        for &(size, code) in &font.codes {
            let known = map.as_ref().and_then(|map| map.meaning(size, code));
            let known = match known {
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
                if file.obj_id().is_some_and(|id| !self.linked.contains(&id)) {
                    self.fail("", "6.8", "/AF");
                }
            }
            let Some(data) = file.get::<Dict<'a>>(b"EF") else {
                continue;
            };
            let mut seen = HashSet::new();
            for key in data.keys() {
                let Some(stream) = data.get::<Stream<'a>>(&key) else {
                    continue;
                };
                if !seen.insert(stream.obj_id()) {
                    continue;
                }
                if self.part == 3 {
                    let kind = stream.dict().get::<Name<'a>>(b"Subtype");
                    if !kind.is_some_and(|k| k.contains(&b'/')) {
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
        while !text.is_empty() && !self.spaces.is_empty() {
            let found = (1..=text.len().min(4)).find(|&n| {
                let code = &text[..n];
                self.spaces.iter().any(|space| space.holds(code))
            });
            if let Some(code) = found.and_then(|n| code(&text[..n])) {
                self.codes.insert(code);
            }
            text = &text[found.unwrap_or(1)..];
        }
    }
}

fn dicts(list: Option<Array<'_>>) -> Vec<Dict<'_>> {
    match list {
        Some(list) => list.filter_iter::<Dict<'_>>().collect(),
        None => Vec::new(),
    }
}

fn descendant<'a>(font: &Dict<'a>) -> Option<Dict<'a>> {
    dicts(font.get::<Array<'a>>(b"DescendantFonts"))
        .into_iter()
        .next()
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
    let code = match name {
        [one] => one.is_ascii_alphabetic(),
        [b'u', b'n', b'i', rest @ ..] => rest.len() == 4 && hex(rest),
        [b'u', rest @ ..] => (4..=6).contains(&rest.len()) && hex(rest),
        _ => false,
    };
    if code || among(LETTERS, name) {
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

/// The numbers of the objects in a list, and in the lists in it.
fn references(list: Option<Array<'_>>, depth: usize) -> HashSet<ObjectIdentifier> {
    let mut found = HashSet::new();
    let Some(list) = list.filter(|_| depth < 32) else {
        return found;
    };
    for item in list.raw_iter() {
        match item {
            MaybeRef::Ref(id) => {
                found.insert(id.into());
            }
            MaybeRef::NotRef(Object::Array(inner)) => {
                found.extend(references(Some(inner), depth + 1));
            }
            MaybeRef::NotRef(_) => {}
        }
    }
    found
}

/// The head of an ICC profile.
struct Profile {
    major: u8,
    class: [u8; 4],
    space: [u8; 4],
}

impl Profile {
    fn read(data: &[u8]) -> Option<Self> {
        let four = |at: usize| -> Option<[u8; 4]> { data.get(at..at + 4)?.try_into().ok() };
        if data.len() < 128 || four(36)? != *b"acsp" {
            return None;
        }
        Some(Self {
            major: data[8],
            class: four(12)?,
            space: four(16)?,
        })
    }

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

const PDFA: &str = "http://www.aiim.org/pdfa/ns/id/";
const DC: &str = "http://purl.org/dc/elements/1.1/";
const PDF: &str = "http://ns.adobe.com/pdf/1.3/";
const XMP: &str = "http://ns.adobe.com/xap/1.0/";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

/// The element, or something it says about itself, is of this kind.
fn has(node: &roxmltree::Node<'_, '_>, space: &str) -> bool {
    node.is_element()
        && (node.tag_name().namespace() == Some(space)
            || node.attributes().any(|a| a.namespace() == Some(space)))
}

/// What the packet says under this name: one text, or each one of a list.
fn values(xml: &roxmltree::Document<'_>, space: &str, name: &str) -> Vec<String> {
    let text = |node: roxmltree::Node<'_, '_>| -> String {
        let parts = node.descendants().filter(|n| n.is_text());
        parts.filter_map(|n| n.text()).collect()
    };
    for node in xml.descendants() {
        if let Some(value) = node.attribute((space, name)) {
            return vec![value.into()];
        }
        if node.has_tag_name((space, name)) {
            let items = node.descendants().filter(|n| n.has_tag_name((RDF, "li")));
            let items: Vec<String> = items.map(text).collect();
            return if items.is_empty() {
                vec![text(node)]
            } else {
                items
            };
        }
    }
    Vec::new()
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

enum Meaning {
    /// The text of the first code. The last unit goes up with the code.
    From(Vec<u16>),
    /// Whether each code has a text.
    Each(Vec<bool>),
}

struct CMap {
    spaces: Vec<Codes>,
    /// By the length and the first code of a range: its last code, and what it means.
    ranges: BTreeMap<(u8, u32), (u32, Meaning)>,
}

fn units(bytes: &[u8]) -> Vec<u16> {
    let unit = |pair: &[u8]| pair.iter().fold(0, |unit, b| (unit << 8) | u16::from(*b));
    bytes.chunks(2).map(unit).collect()
}

fn is_text(units: &[u16]) -> bool {
    !units.is_empty() && !units.iter().any(|u| matches!(u, 0 | 0xFEFF | 0xFFFE))
}

impl CMap {
    fn read(data: &[u8]) -> Self {
        let mut map = Self {
            spaces: Vec::new(),
            ranges: BTreeMap::new(),
        };
        let mut tokens = Tokens { data, at: 0 };
        while let Some(token) = tokens.next() {
            match token {
                Token::Word(b"begincodespacerange") => {
                    while let Some(Token::Hex(low)) = tokens.next() {
                        let Some(Token::Hex(high)) = tokens.next() else {
                            break;
                        };
                        if low.len() == high.len() {
                            map.spaces.push(Codes { low, high });
                        }
                    }
                }
                Token::Word(b"beginbfchar") => {
                    while let Some(Token::Hex(from)) = tokens.next() {
                        let text = match tokens.next() {
                            Some(Token::Hex(text)) => units(&text),
                            // The name of a letter.
                            Some(Token::Word(_)) => vec![1],
                            _ => break,
                        };
                        if let Some((size, from)) = code(&from) {
                            let range = (from, Meaning::From(text));
                            map.ranges.insert((size, from), range);
                        }
                    }
                }
                Token::Word(b"beginbfrange") => {
                    while let Some(Token::Hex(from)) = tokens.next() {
                        let Some(Token::Hex(to)) = tokens.next() else {
                            break;
                        };
                        let meaning = match tokens.next() {
                            Some(Token::Hex(text)) => Meaning::From(units(&text)),
                            Some(Token::Open) => {
                                let mut each = Vec::new();
                                while let Some(Token::Hex(text)) = tokens.next() {
                                    each.push(is_text(&units(&text)));
                                }
                                Meaning::Each(each)
                            }
                            _ => break,
                        };
                        if let (Some((size, from)), Some((_, to))) = (code(&from), code(&to)) {
                            map.ranges.insert((size, from), (to, meaning));
                        }
                    }
                }
                _ => {}
            }
        }
        map
    }

    /// Whether this code has a text, or `None` when the map does not know it.
    fn meaning(&self, size: u8, code: u32) -> Option<bool> {
        let (&(length, from), (to, meaning)) = self.ranges.range(..=(size, code)).next_back()?;
        if length != size || code > *to {
            return None;
        }
        let further = code - from;
        match meaning {
            Meaning::From(text) => {
                let mut text = text.clone();
                if let Some(last) = text.last_mut() {
                    *last = last.wrapping_add(further as u16);
                }
                Some(is_text(&text))
            }
            Meaning::Each(each) => each.get(further as usize).copied(),
        }
    }
}

enum Token<'d> {
    Hex(Vec<u8>),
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
                    let digits = rest[..end]
                        .iter()
                        .filter_map(|b| char::from(*b).to_digit(16));
                    let digits: Vec<u8> = digits.map(|d| d as u8).collect();
                    let byte = |pair: &[u8]| (pair[0] << 4) | pair.get(1).copied().unwrap_or(0);
                    return Some(Token::Hex(digits.chunks(2).map(byte).collect()));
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
