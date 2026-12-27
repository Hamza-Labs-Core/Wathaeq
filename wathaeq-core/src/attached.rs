// SPDX-License-Identifier: MPL-2.0
//! The files inside a PDF: a name each can safely be saved under, what it really is, and its
//! bytes. Nothing here ever opens or runs one.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::preflight::{decode_stream_bounded, has_unknown_filter, StreamDecodeErr};
use hayro_syntax::object::{Dict, Object, ObjectIdentifier, Stream};
use hayro_syntax::Filter;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

/// Longest name without its ending, in bytes. Every system allows 255 with the ending and the
/// number that sets two files of one name apart.
const LONGEST_NAME: usize = 160;
const LONGEST_ENDING: usize = 40;
/// The largest attached file.
const LARGEST: usize = 256 * 1024 * 1024;
/// Text packs up to this much. Unlike pages, a file is only read when someone asks for it.
const MOST_PACKED: usize = 1_100;

/// What a file is that can do something to the computer when it is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    Program,
    Script,
    Installer,
    Shortcut,
    /// An Office file with macros.
    Macros,
    DiskImage,
    /// Changes the settings of the system.
    Settings,
    WebPage,
}

// What Outlook blocks, as published on
// https://support.microsoft.com/en-us/outlook/blocked-attachments-in-outlook, without its own
// mailboxes (.pst) and temporary files (.tmp), and what matters on macOS and Linux.
const PROGRAMS: &str =
    "exe com scr pif cpl dll ocx sys drv efi app jar class jnlp apk ipa run bin \
    elf appimage gadget xll mde accde hta swf crx xpi vsix msc xbap shs prg fxp pcd plg vsw";
const SCRIPTS: &str =
    "bat cmd ps1 ps1xml ps2 ps2xml psm1 psd1 psdm1 psc1 psc2 pssc cdxml msh msh1 \
    msh2 mshxml msh1xml msh2xml vb vbs vbe vbp bas js jse mjs ws wsb wsf wsh wsc sct htc asp aspx \
    sh bash zsh fish csh ksh command tool terminal workflow action scpt scptd applescript \
    osascript py pyc pyo pyw pyz pyzw pl rb php lua ahk au3 chm its hlp hpj cnt one job";
const INSTALLERS: &str =
    "msi msp mst msu msix msixbundle appx appxbundle appinstaller application \
    appref-ms pkg mpkg deb rpm snap flatpak flatpakref vsto diagcab diagcfg diagpkg cab isp ins";
const SHORTCUTS: &str = "lnk xnk url website desktop webloc inetloc fileloc scf shb library-ms \
    search-ms searchconnector-ms appcontent-ms asx rdp iqy oqy rqy dqy slk mad maf mag mam maq mar \
    mas mat mau mav maw";
const MACROS: &str = "docm dotm xlsm xltm xlsb xlam xla pptm potm ppam ppsm ppa sldm mdb accdb \
    accda accdr ade adp mda mdt mdw mdz vsmacros odb";
const DISK_IMAGES: &str = "iso img dmg vhd vhdx vmdk udf wim toast cdr sparseimage sparsebundle";
const SETTINGS: &str = "reg inf mobileconfig settingcontent-ms theme themepack deskthemepack cer \
    crt der grp mcf ops osd prf bgi udl webpnp printerexport";
const WEB_PAGES: &str = "html htm xhtml xht shtml mht mhtml svg svgz";

/// Endings that people take for harmless documents and pictures.
const FAMILIAR: &[&str] = &[
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf", "txt", "csv",
    "md", "jpg", "jpeg", "png", "gif", "bmp", "tif", "tiff", "webp", "heic", "mp3", "mp4", "mov",
    "avi", "wav", "eml", "msg",
];

/// The last ending of `name`, in small letters.
fn ending(name: &str) -> Option<String> {
    let (_, end) = name.rsplit_once('.')?;
    Some(end.trim().to_lowercase())
}

fn risk_of_name(name: &str) -> Option<Risk> {
    let end = ending(name)?;
    [
        (PROGRAMS, Risk::Program),
        (SCRIPTS, Risk::Script),
        (INSTALLERS, Risk::Installer),
        (SHORTCUTS, Risk::Shortcut),
        (MACROS, Risk::Macros),
        (DISK_IMAGES, Risk::DiskImage),
        (SETTINGS, Risk::Settings),
        (WEB_PAGES, Risk::WebPage),
    ]
    .iter()
    .find(|(ends, _)| ends.split_whitespace().any(|known| known == end))
    .map(|(_, risk)| *risk)
}

/// `report.pdf.exe`: people see the first ending and miss the last.
fn has_two_endings(name: &str) -> bool {
    let mut parts = name.rsplit('.').map(|part| part.trim().to_lowercase());
    let (Some(last), Some(before), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    // `scan.pdf.2` is a numbered copy.
    let is_ending = !last.is_empty() && !last.bytes().all(|b| b.is_ascii_digit());
    is_ending && last != before && FAMILIAR.contains(&before.as_str())
}

/// Characters that show nothing, or turn the order of the others around.
fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{AD}' | '\u{61C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}' | '\u{E0000}'..='\u{E0FFF}'
        )
}

/// Invisible characters that no honest name has. Arabic and Persian names can have marks of
/// direction and joiners, and pictures of faces have variation selectors.
fn hides_the_ending(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200B}' | '\u{2060}' | '\u{2028}'
            | '\u{2029}' | '\u{E0000}'..='\u{E0FFF}'
    ) || c.is_control()
}

/// Letters that look like a space.
fn is_space(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '\u{2800}' | '\u{3164}' | '\u{115F}' | '\u{1160}' | '\u{FFA0}'
        )
}

fn shorten(text: &str, most: usize) -> &str {
    let mut end = most.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Names that Windows keeps for devices, with any ending.
fn is_reserved(name: &str) -> bool {
    let first = name.split('.').next().unwrap_or_default().trim();
    let first = first.to_uppercase();
    if matches!(
        first.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) {
        return true;
    }
    let mut rest = match first.strip_prefix("COM").or(first.strip_prefix("LPT")) {
        Some(rest) => rest.chars(),
        None => return false,
    };
    matches!(rest.next(), Some('0'..='9' | '¹' | '²' | '³')) && rest.next().is_none()
}

/// A name that is safe on every system and shows its real ending, and whether `raw` hid that.
fn clean_name(raw: &str) -> (String, bool) {
    // Only the name, without the folders before it.
    let last = raw
        .rsplit(['/', '\\'])
        .find(|part| {
            part.chars()
                .any(|c| !is_space(c) && !is_invisible(c) && c != '.')
        })
        .unwrap_or_default();
    let mut hidden = last.trim().chars().any(hides_the_ending);
    let mut name = String::new();
    let mut spaces = 0;
    for c in last.chars() {
        // Before the others: a tab is a space and a control character.
        if is_space(c) {
            spaces += 1;
            continue;
        }
        if is_invisible(c) {
            continue;
        }
        if spaces > 0 && !name.is_empty() {
            name.push(' ');
            // Pushes the ending out of sight.
            hidden |= spaces > 8;
        }
        spaces = 0;
        name.push(match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '-',
            c => c,
        });
    }
    let name = name.trim_matches(['.', ' ']);
    let mut name = match name.rsplit_once('.') {
        Some((stem, end)) if end.len() <= LONGEST_ENDING => {
            let stem = shorten(stem, LONGEST_NAME).trim_end_matches(['.', ' ']);
            format!("{stem}.{}", end.trim())
        }
        _ => shorten(name, LONGEST_NAME)
            .trim_end_matches(['.', ' '])
            .to_string(),
    };
    // Windows leaves these out, so the ending before them counts without being the last thing seen.
    let seen = last.trim_start().chars().rev().find(|c| !is_invisible(*c));
    hidden |= seen.is_some_and(|c| c == '.' || is_space(c)) && name.contains('.');
    if name.is_empty() {
        name = "file".into();
    }
    if is_reserved(&name) {
        name.insert(0, '_');
    }
    (name, hidden)
}

/// What the name of an attached file tells.
pub(crate) struct Named {
    pub name: String,
    pub risk: Option<Risk>,
    /// The name looks like that of another kind of file.
    pub misleading: bool,
}

pub(crate) fn named(raw: &str) -> Named {
    let (name, hidden) = clean_name(raw);
    let risk = risk_of_name(&name);
    Named {
        risk,
        // `report.docx.pdf` is what printing to a PDF makes.
        misleading: hidden || risk.is_some() && has_two_endings(&name),
        name,
    }
}

fn has(bytes: &[u8], what: &[u8]) -> bool {
    let first = what[0];
    let mut rest = bytes;
    while let Some(at) = rest.iter().position(|b| *b == first) {
        rest = &rest[at..];
        if rest.starts_with(what) {
            return true;
        }
        rest = &rest[1..];
    }
    false
}

/// What the bytes are, whatever the name says.
fn risk_of_bytes(bytes: &[u8]) -> Option<Risk> {
    const MACH_O: [[u8; 4]; 6] = [
        [0xFE, 0xED, 0xFA, 0xCE],
        [0xFE, 0xED, 0xFA, 0xCF],
        [0xCE, 0xFA, 0xED, 0xFE],
        [0xCF, 0xFA, 0xED, 0xFE],
        // Also the start of a Java class.
        [0xCA, 0xFE, 0xBA, 0xBE],
        [0xCA, 0xFE, 0xBA, 0xBF],
    ];
    let at = |from: usize, what: &[u8]| bytes.get(from..).is_some_and(|b| b.starts_with(what));
    let is_program = at(0, b"MZ") && bytes.len() >= 64
        || at(0, b"\x7FELF")
        || MACH_O.iter().any(|start| at(0, start));
    if is_program {
        return Some(Risk::Program);
    }
    if at(0, b"#!") {
        return Some(Risk::Script);
    }
    if at(0, b"\x4C\0\0\0\x01\x14\x02\0") {
        return Some(Risk::Shortcut);
    }
    if at(0, b"xar!") {
        return Some(Risk::Installer);
    }
    if at(0x8001, b"CD001") || at(bytes.len().saturating_sub(512), b"koly") || at(0, b"vhdxfile") {
        return Some(Risk::DiskImage);
    }
    let macros: Vec<u8> = "_VBA_PROJECT"
        .bytes()
        .flat_map(|letter| [letter, 0])
        .collect();
    let has_macros = at(0, b"PK\x03\x04")
        && (has(bytes, b"vbaProject.bin") || has(bytes, b"xl/macrosheets/"))
        || at(0, b"\xD0\xCF\x11\xE0") && (has(bytes, &macros) || has_macro_sheet(bytes));
    has_macros.then_some(Risk::Macros)
}

/// Whether an old Excel file lists a sheet with Excel 4 macros.
fn has_macro_sheet(bytes: &[u8]) -> bool {
    bytes.windows(12).any(|b| {
        let &[0x85, 0, low, high, _, _, _, _, state, 1, letters, wide] = b else {
            return false;
        };
        let length = usize::from(u16::from_le_bytes([low, high]));
        let letters = usize::from(letters);
        // With one or two bytes to a letter, and as it was before there was a choice.
        let fits =
            wide < 2 && length == 8 + letters * (1 + usize::from(wide)) || length == 7 + letters;
        state < 3 && (1..32).contains(&letters) && fits
    })
}

/// Whether the bytes can be what the last ending says. What this does not know is taken as true.
fn fits_ending(name: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    let at = |from: usize, what: &[u8]| bytes.get(from..).is_some_and(|b| b.starts_with(what));
    let old_office = at(0, b"\xD0\xCF\x11\xE0");
    match ending(name).unwrap_or_default().as_str() {
        "pdf" => has(&bytes[..bytes.len().min(1024)], b"%PDF-"),
        // With a password they are kept like the old ones.
        "docx" | "xlsx" | "pptx" => at(0, b"PK") || old_office,
        "odt" | "ods" | "odp" | "zip" => at(0, b"PK"),
        "doc" => old_office || at(0, b"{\\rtf"),
        "xls" | "ppt" | "msg" => old_office,
        "rtf" => at(0, b"{\\rtf"),
        "jpg" | "jpeg" => at(0, b"\xFF\xD8\xFF"),
        "png" => at(0, b"\x89PNG"),
        "gif" => at(0, b"GIF8"),
        "bmp" => at(0, b"BM"),
        "tif" | "tiff" => at(0, b"II") || at(0, b"MM"),
        "webp" | "wav" | "avi" => at(0, b"RIFF"),
        "txt" | "csv" | "md" | "eml" => {
            at(0, b"\xFF\xFE") || at(0, b"\xFE\xFF") || !bytes.contains(&0)
        }
        _ => true,
    }
}

/// An attached file, read out of the PDF.
pub struct AttachedFile {
    /// What it was called in the PDF, made safe to save.
    pub name: String,
    pub bytes: Vec<u8>,
    pub risk: Option<Risk>,
    /// The name looks like that of another kind of file.
    pub misleading: bool,
    /// The bytes are not what the ending of the name says.
    pub other_content: bool,
    /// The bytes are fewer than the PDF says, or not those that were packed.
    pub damaged: bool,
}

/// An attached file as it is known without keeping its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedLook {
    /// Its place in [`Document::embedded_files`].
    pub index: usize,
    pub name: String,
    pub risk: Option<Risk>,
    /// See [`AttachedFile::misleading`].
    pub misleading: bool,
    /// See [`AttachedFile::other_content`].
    pub other_content: bool,
}

/// What the bytes of a file tell, for every file that has them under the same ending.
#[derive(Clone, Copy, Default)]
struct Inside {
    size: usize,
    risk: Option<Risk>,
    other: bool,
}

/// Whether the checksum after the packed bytes is that of `bytes`. A stream that ends too early is
/// otherwise read as far as it goes.
fn unpacked_whole(stream: &Stream<'_>, bytes: &[u8]) -> bool {
    let plain = stream.dict().get::<Object<'_>>(b"DecodeParms").is_none();
    if !plain || !matches!(stream.filters().as_slice(), [Filter::FlateDecode]) {
        return true;
    }
    let (mut low, mut high) = (1u32, 0u32);
    for part in bytes.chunks(5_000) {
        for b in part {
            low += u32::from(*b);
            high += low;
        }
        low %= 65_521;
        high %= 65_521;
    }
    let sum = ((high << 16) | low).to_be_bytes();
    let raw = stream.raw_data();
    // Line ends can follow it.
    let end = &raw[raw.len().saturating_sub(8)..];
    end.windows(4).any(|four| four == sum)
}

/// The stream with the bytes of a file, if they are in this PDF at all.
pub(crate) fn stream_of<'a>(filespec: &Dict<'a>) -> Option<Stream<'a>> {
    let ef = filespec.get::<Dict<'_>>(b"EF")?;
    [&b"UF"[..], b"F", b"Unix", b"Mac", b"DOS"]
        .iter()
        .find_map(|key| ef.get::<Stream<'_>>(*key))
        // Kept in another file.
        .filter(|stream| {
            let other = stream.dict().get::<Object<'_>>(b"F");
            !matches!(other, Some(Object::String(_) | Object::Dict(_)))
        })
}

/// Check a proposed output name too, in case the destination changed in the file chooser.
pub fn attachment_warning(name: &str) -> bool {
    let file = named(name);
    file.misleading || file.risk.is_some()
}

impl Document {
    /// Read the attached file at `index` of [`Document::embedded_files`].
    pub fn attached_file(&self, index: usize, cancel: &AtomicBool) -> Result<AttachedFile> {
        self.read_attached(index, LARGEST, cancel)
    }

    /// Look at the attached files that are in this PDF, to save them together. Many can share the
    /// same bytes, which are unpacked once. Together they may take `most` bytes on the disk, and
    /// nothing is unpacked beyond that.
    pub fn look_at_attached(&self, most: usize, cancel: &AtomicBool) -> Result<Vec<AttachedLook>> {
        let too_large = || Error::BudgetExceeded("the attached files are too large".into());
        let mut known: HashMap<(ObjectIdentifier, Option<String>), Inside> = HashMap::new();
        let mut room = most;
        let mut looks = Vec::new();
        for (index, file) in self.embedded_files().iter().enumerate() {
            let Some(id) = file.stream else { continue };
            let key = (id, ending(&file.name));
            let inside = match known.get(&key) {
                Some(inside) => *inside,
                None => {
                    let one = LARGEST.min(room);
                    let inside = match self.read_attached(index, one, cancel) {
                        Ok(read) => Inside {
                            size: read.bytes.len(),
                            risk: read.risk,
                            other: read.other_content,
                        },
                        Err(Error::Cancelled) => return Err(Error::Cancelled),
                        Err(Error::BudgetExceeded(_)) if one < LARGEST => return Err(too_large()),
                        // Said when it is saved. It counts, because it was unpacked that far.
                        Err(Error::BudgetExceeded(_)) => Inside {
                            size: LARGEST,
                            ..Inside::default()
                        },
                        Err(_) => Inside::default(),
                    };
                    known.insert(key, inside);
                    inside
                }
            };
            room = room.checked_sub(inside.size).ok_or_else(too_large)?;
            looks.push(AttachedLook {
                index,
                name: file.name.clone(),
                risk: file.risk.or(inside.risk),
                misleading: file.misleading || file.risk.is_none() && inside.risk.is_some(),
                other_content: inside.other,
            });
        }
        Ok(looks)
    }

    fn read_attached(
        &self,
        index: usize,
        most: usize,
        cancel: &AtomicBool,
    ) -> Result<AttachedFile> {
        let missing = || Error::InvalidPdf("the attached file is not in this PDF".into());
        let file = self.embedded_files().get(index).ok_or_else(missing)?;
        let id = file.stream.ok_or_else(missing)?;
        let stream = self
            .raw_pdf()
            .xref()
            .get::<Stream<'_>>(id)
            .ok_or_else(missing)?;
        if has_unknown_filter(stream.dict()) {
            return Err(Error::InvalidPdf(
                "the attached file is packed in an unknown way".into(),
            ));
        }
        let limits = Limits {
            max_stream_bytes: most,
            max_stream_expansion_ratio: MOST_PACKED,
            ..self.limits()
        };
        let read = decode_stream_bounded(&stream, limits, most, Some(cancel), true, None);
        let (bytes, _) = read.map_err(|err| match err {
            StreamDecodeErr::Cancelled => Error::Cancelled,
            StreamDecodeErr::BudgetExceeded | StreamDecodeErr::ImageTooLarge => {
                Error::BudgetExceeded("the attached file is too large".into())
            }
            StreamDecodeErr::Malformed => Error::InvalidPdf("the attached file is damaged".into()),
        })?;
        let bytes = bytes.ok_or_else(missing)?;
        let told = stream
            .dict()
            .get::<Dict<'_>>(b"Params")
            .and_then(|params| params.get::<i64>(b"Size"))
            .and_then(|size| usize::try_from(size).ok());
        let inside = risk_of_bytes(&bytes);
        Ok(AttachedFile {
            other_content: !fits_ending(&file.name, &bytes),
            name: file.name.clone(),
            risk: file.risk.or(inside),
            misleading: file.misleading || file.risk.is_none() && inside.is_some(),
            damaged: told.is_some_and(|told| told > bytes.len())
                || !unpacked_whole(&stream, &bytes),
            bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_on_every_system() {
        for (raw, clean) in [
            ("تقرير 2026.pdf", "تقرير 2026.pdf"),
            ("../../../etc/passwd", "passwd"),
            ("C:\\Users\\me\\Start Menu\\a.txt", "a.txt"),
            ("folder/", "folder"),
            ("..", "file"),
            ("", "file"),
            (" \u{202E}.. ", "file"),
            ("a.txt:stream.exe", "a.txt-stream.exe"),
            ("what?*<>|\".csv", "what------.csv"),
            ("CON", "_CON"),
            ("nul.txt", "_nul.txt"),
            ("com1 .tar.gz", "_com1 .tar.gz"),
            ("LPT².x", "_LPT².x"),
            ("COM10.txt", "COM10.txt"),
            ("console.log", "console.log"),
            (".profile", "profile"),
            ("setup.exe. . ", "setup.exe"),
            ("a\nb\tc.txt", "a b c.txt"),
        ] {
            assert_eq!(clean_name(raw).0, clean, "{raw:?}");
        }
        for long in ["ط".repeat(900), "😀 ".repeat(900), "a.".repeat(900)] {
            let (name, _) = clean_name(&format!("{long}.docm"));
            assert!(name.len() < 200 && name.ends_with(".docm"), "{name}");
            assert!(clean_name(&long).0.len() < 200);
        }
        // An ending this long is none.
        assert!(clean_name(&format!("a.{}", "b".repeat(900))).0.len() < 200);
    }

    #[test]
    fn hidden_and_double_endings_are_found() {
        let hides = |raw: &str| named(raw).misleading;
        // Shows as "invoiceexe.pdf".
        let turned = named("invoice\u{202E}fdp.exe");
        assert_eq!(turned.name, "invoicefdp.exe");
        assert!(turned.misleading && turned.risk == Some(Risk::Program));
        assert!(hides(&format!("photo.jpg{}.scr", " ".repeat(60))));
        assert!(hides(&format!("photo{}.txt", "\u{2800}".repeat(60))));
        assert!(hides("invoice.pdf.exe") && hides("invoice.PDF .js"));
        assert!(hides("setup.exe.") && hides("notes.txt ") && hides("notes.txt \u{200F}"));
        for honest in [
            "report.pdf",
            "report.docx.pdf",
            "list.csv.txt",
            "archive.tar.gz",
            "v1.2.pdf",
            "scan.pdf.2",
            "a.pdf.pdf",
            "عقد\u{200F}.pdf",
            "می\u{200C}خواهم.docx",
            "two  spaces.txt",
        ] {
            assert!(!hides(honest), "{honest}");
        }
    }

    #[test]
    fn contents_are_compared_with_the_last_ending() {
        for (name, bytes, fits) in [
            ("a.docx.pdf", "%PDF-1.7", true),
            ("a.docx.PDF", "\n%PDF-1.7", true),
            ("a.docx.pdf", "PK\x03\x04", false),
            ("a.pdf.docx", "PK\x03\x04", true),
            ("a.pdf.txt", "hello", true),
            ("a.pdf.txt", "\0\x01", false),
            ("a.pdf.jpg", "GIF89a", false),
            ("a.pdf.sig", "anything", true),
            ("invoice.pdf", "PK\x03\x04", false),
            ("invoice.pdf", "<!DOCTYPE html><script>", false),
            ("invoice.pdf", "", true),
            ("list.csv", "a,b", true),
            ("notes", "anything", true),
        ] {
            assert_eq!(fits_ending(name, bytes.as_bytes()), fits, "{name}");
        }
    }

    #[test]
    fn what_can_run_is_known_by_name_or_by_content() {
        for (name, risk) in [
            ("a.EXE", Some(Risk::Program)),
            ("a.ps1", Some(Risk::Script)),
            ("a.msi", Some(Risk::Installer)),
            ("a.lnk", Some(Risk::Shortcut)),
            ("a.xlsm", Some(Risk::Macros)),
            ("a.dmg", Some(Risk::DiskImage)),
            ("a.reg", Some(Risk::Settings)),
            ("a.html", Some(Risk::WebPage)),
            ("a.docx", None),
            ("exe", None),
        ] {
            assert_eq!(named(name).risk, risk, "{name}");
        }
        let listed = "ade adp apk app appcontent-ms application appref-ms appx asp aspx asx bas bat \
            bgi cab cdxml cer chm cmd cnt com cpl crt csh der diagcab exe fxp gadget grp hlp hpj hta \
            htc img inf ins iso isp its jar jnlp js jse ksh library-ms lnk mad maf mag mam maq mar \
            mas mat mau mav maw mcf mda mdb mde mdt mdw mdz mht mhtml msc msh msh1 msh1xml msh2 \
            msh2xml mshxml msi msp mst msu ops osd pcd pif pl plg prf prg printerexport ps1 ps1xml \
            ps2 ps2xml psc1 psc2 psd1 psdm1 pssc py pyc pyo pyw pyz pyzw reg scf scr sct search-ms \
            settingcontent-ms shb shs theme udl url vb vbe vbp vbs vhd vhdx vsmacros vsw webpnp \
            website ws wsb wsc wsf wsh xbap xll xnk";
        let more =
            "accdr accda diagcfg diagpkg command tool terminal workflow desktop AppImage run \
            deb rpm pkg mpkg dmg sh scpt webloc html svg docm xlsm";
        for end in listed.split_whitespace().chain(more.split_whitespace()) {
            assert!(named(&format!("a.{end}")).risk.is_some(), "{end}");
        }
        for end in "pdf docx xlsx csv txt png jpg zip eml".split(' ') {
            assert_eq!(named(&format!("a.{end}")).risk, None, "{end}");
        }
        let mut disk = vec![0; 0x9000];
        disk[0x8001..0x8006].copy_from_slice(b"CD001");
        let mut old_office = b"\xD0\xCF\x11\xE0____".to_vec();
        old_office.extend("__VBA_PROJECT".bytes().flat_map(|b| [b, 0]));
        let mut program = b"MZ".to_vec();
        program.resize(100, 0);
        // An old Excel file that lists a sheet: its length, place, whether it shows, its kind.
        let sheet = |kind: u8| {
            let mut file = b"\xD0\xCF\x11\xE0____".to_vec();
            file.extend([0x85, 0, 14, 0, 9, 9, 0, 0, 1, kind, 6, 0]);
            file.extend(b"Macro1");
            file
        };
        let cases: [(&[u8], Option<Risk>); 12] = [
            (&sheet(1), Some(Risk::Macros)),
            (&sheet(0), None),
            (b"PK\x03\x04..xl/macrosheets/sheet1.xml", Some(Risk::Macros)),
            (&program, Some(Risk::Program)),
            (b"\x7FELF\x02", Some(Risk::Program)),
            (b"#!/bin/sh\n", Some(Risk::Script)),
            (
                b"PK\x03\x04..word/vbaProjvbaProject.bin",
                Some(Risk::Macros),
            ),
            (&old_office, Some(Risk::Macros)),
            (&disk, Some(Risk::DiskImage)),
            (b"PK\x03\x04..word/document.xml", None),
            (b"MZ is how this note begins", None),
            (b"", None),
        ];
        for (bytes, risk) in cases {
            assert_eq!(risk_of_bytes(bytes), risk);
        }
    }
}
