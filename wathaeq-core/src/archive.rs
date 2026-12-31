// SPDX-License-Identifier: MPL-2.0
//! PDF/A checks. The app has its own, and asks a local veraPDF, with its complete ISO profiles, as
//! well where one is installed. The result says whose it is.
//! An unsupported profile, an interrupted check or one without an answer is never a pass.
mod native;
mod programs;

use crate::{Document, EditSession, Error, Limits, PdfBuilder, PdfVal as V, Result};
use hayro_syntax::object::{Dict, Stream};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    Passed(String),
    Violations(Vec<String>),
    /// Something could not be checked, or the check was stopped.
    Incomplete,
}

impl Check {
    /// For the log: what it is, and never what is in it.
    fn word(&self) -> &'static str {
        match self {
            Self::Passed(_) => "passed",
            Self::Violations(_) => "violations",
            Self::Incomplete => "incomplete",
        }
    }

    fn rules(&self) -> usize {
        match self {
            Self::Violations(rules) => rules.len(),
            _ => 0,
        }
    }
}

/// Who checked a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validator {
    /// The check of this app. It has most rules, but not all of them.
    BuiltIn,
    /// A veraPDF that is installed on this computer, with every rule.
    VeraPdf,
}

impl Validator {
    pub fn name(self) -> &'static str {
        match self {
            Self::BuiltIn => "Wathaeq",
            Self::VeraPdf => "veraPDF",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Validation {
    pub result: Check,
    pub by: Validator,
}

const PDFA: &str = "http://www.aiim.org/pdfa/ns/id/";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

/// The parts of a packet that say something of the file itself. None when it has no envelope.
fn descriptions<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
) -> Vec<roxmltree::Node<'a, 'input>> {
    let root = xml.root_element();
    let is_rdf = |n: &roxmltree::Node<'_, '_>| n.has_tag_name((RDF, "RDF"));
    let mut packets = std::iter::once(root).chain(root.children()).filter(is_rdf);
    let (Some(rdf), None) = (packets.next(), packets.next()) else {
        return Vec::new();
    };
    let all = rdf.children();
    all.filter(|n| n.has_tag_name((RDF, "Description")))
        .collect()
}

/// The part and the level that the file says it keeps to. Each has to be there once.
fn profile(doc: &Document) -> Option<String> {
    let xref = doc.raw_pdf().xref();
    let root = xref.get::<Dict<'_>>(xref.root_id())?;
    let metadata = root.get::<Stream<'_>>(b"Metadata")?;
    let bytes = crate::preflight::drawing_data(&metadata, doc.limits())?;
    let xml = roxmltree::Document::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
    let abouts = descriptions(&xml);
    let field = |name: &str| {
        let mut said = Vec::new();
        for about in &abouts {
            said.extend(about.attribute((PDFA, name)));
            let own = about.children().filter(|n| n.has_tag_name((PDFA, name)));
            said.extend(own.map(|n| n.text().unwrap_or_default()));
        }
        match said[..] {
            [one] => Some(one),
            _ => None,
        }
    };
    // Each of the two is one of its own values, so that no other pair can look like a profile.
    let profile = match (field("part")?, field("conformance")?) {
        ("1", "B" | "b") => "1b",
        ("2", "B" | "b") => "2b",
        ("2", "U" | "u") => "2u",
        ("3", "B" | "b") => "3b",
        ("3", "U" | "u") => "3u",
        _ => return None,
    };
    Some(profile.into())
}

fn report(bytes: &[u8], flavour: &str, success: bool) -> Option<Check> {
    let xml = roxmltree::Document::parse(std::str::from_utf8(bytes).ok()?).ok()?;
    let find = |tag: &str| {
        let mut nodes = xml.descendants().filter(|n| n.has_tag_name(tag));
        let node = nodes.next()?;
        nodes.next().is_none().then_some(node)
    };
    let r = find("validationReport")?;
    let d = find("details")?;
    let b = find("batchSummary")?;
    let v = find("validationReports")?;
    let expected = format!("PDF/A-{flavour} validation profile");
    if !xml.root_element().has_tag_name("report")
        || find("job")? != r.parent()?
        || d.parent()? != r
        || r.attribute("profileName")? != expected
        || r.attribute("jobEndStatus")? != "normal"
        || b.attribute("totalJobs")? != "1"
        || v.attribute("failedJobs")? != "0"
        || [
            "failedToParse",
            "encrypted",
            "outOfMemory",
            "veraExceptions",
        ]
        .iter()
        .any(|k| b.attribute(*k) != Some("0"))
        || d.attribute("passedRules")?.parse::<usize>().ok()? == 0
        || d.attribute("passedChecks")?.parse::<usize>().ok()? == 0
    {
        return None;
    }
    let mut failures = Vec::new();
    for n in r
        .descendants()
        .filter(|n| n.has_tag_name("rule") && n.attribute("status") == Some("failed"))
    {
        let clause = n.attribute("clause")?;
        let object = n
            .children()
            .find(|c| c.has_tag_name("object"))
            .and_then(|c| c.text())
            .unwrap_or("PDF");
        failures.push(format!("{clause} ({object})"));
    }
    if !failures.is_empty() {
        return Some(Check::Violations(failures));
    }
    if success
        && r.attribute("isCompliant")? == "true"
        && v.attribute("compliant")? == "1"
        && v.attribute("nonCompliant")? == "0"
        && d.attribute("failedRules")? == "0"
        && d.attribute("failedChecks")? == "0"
        && !r
            .descendants()
            .any(|n| n.attribute("status") == Some("failed"))
    {
        return Some(Check::Passed(flavour.into()));
    }
    None
}

// No command shell, user-selected PDF paths, network service or temporary plaintext.
// An administrator may point to the CLI JAR in a local veraPDF installation.
pub fn verapdf_available() -> bool {
    matches!(validator(), Oracle::Ready(_))
}

/// veraPDF is set up here, but its program or Java is not where it should be. Nothing passes then.
pub fn verapdf_broken() -> bool {
    matches!(validator(), Oracle::Broken)
}

/// The other program, as it is on this computer.
enum Oracle {
    /// Nobody asked for it.
    Missing,
    /// It is set up, and can't run as it is. That is told, and is not the same as no program.
    Broken,
    Ready(Box<Command>),
}

fn validator() -> Oracle {
    let jar = match std::env::var_os("WATHAEQ_VERAPDF_JAR") {
        Some(jar) => PathBuf::from(jar),
        None => {
            let beside = std::env::current_exe().map(|app| app.with_file_name("verapdf.jar"));
            match beside {
                Ok(jar) if jar.is_file() => jar,
                _ => return Oracle::Missing,
            }
        }
    };
    if !jar.is_absolute() || !jar.is_file() {
        return Oracle::Broken;
    }
    java(&jar).map_or(Oracle::Broken, |command| Oracle::Ready(command.into()))
}

fn java(jar: &Path) -> Option<Command> {
    let java = std::env::var_os("JAVA_HOME")
        .map(|dir| {
            PathBuf::from(dir)
                .join("bin")
                .join(if cfg!(windows) { "java.exe" } else { "java" })
        })
        .filter(|p| p.is_absolute() && p.is_file())
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(if cfg!(windows) { "java.exe" } else { "java" }))
                .find(|path| path.is_file())
        })?;
    let mut command = Command::new(java);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
        .args(["-Xmx512m", "-Djava.awt.headless=true", "-jar"])
        .arg(jar);
    Some(command)
}

/// `None` when veraPDF is not installed. One that is and does not start leaves the check open.
fn run_verapdf(data: &[u8], flavour: &str, stop: &AtomicBool) -> Option<Check> {
    let mut command = match validator() {
        Oracle::Missing => return None,
        Oracle::Broken => {
            tracing::warn!("veraPDF is set up, but the program or Java is not there");
            return Some(Check::Incomplete);
        }
        Oracle::Ready(command) => command,
    };
    let started = command
        .args(["--format", "xml", "--flavour", flavour])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match started {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!(kind = ?err.kind(), "veraPDF did not start");
            return Some(Check::Incomplete);
        }
    };
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    const MAX: u64 = 8 * 1024 * 1024;
    let result = std::thread::scope(|scope| {
        let writer = scope.spawn(move || input.write_all(data));
        let reader = scope.spawn(move || {
            let mut xml = Vec::new();
            output.take(MAX + 1).read_to_end(&mut xml).ok()?;
            (xml.len() <= MAX as usize).then_some(xml)
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None)
                    if !stop.load(Ordering::Relaxed)
                        && started.elapsed() < Duration::from_secs(120) =>
                {
                    std::thread::sleep(Duration::from_millis(40))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        };
        writer.join().ok()?.ok()?;
        let bytes = reader.join().ok()??;
        report(&bytes, flavour, status.success())
    });
    Some(result.unwrap_or(Check::Incomplete))
}

/// The check of this app alone. It needs no other program.
#[tracing::instrument(skip_all, fields(pages = doc.page_count()))]
pub fn validate_builtin(doc: &Document, stop: &AtomicBool) -> Check {
    let started = Instant::now();
    let result = native::check(doc, stop, 0);
    tracing::info!(
        source = Validator::BuiltIn.name(),
        result = result.word(),
        rules = result.rules(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "PDF/A validation finished"
    );
    result
}

/// The check of veraPDF alone. `None` when it is not installed, or when the file does not say which
/// profile it should be checked with.
#[tracing::instrument(skip_all, fields(pages = doc.page_count()))]
pub fn validate_verapdf(doc: &Document, stop: &AtomicBool) -> Option<Check> {
    if doc.security_report().encryption.encrypted {
        return None;
    }
    let flavour = profile(doc)?;
    let started = Instant::now();
    let mut result = run_verapdf(doc.raw_pdf().data().as_ref(), &flavour, stop)?;
    if stop.load(Ordering::Relaxed) {
        result = Check::Incomplete;
    }
    tracing::info!(
        source = Validator::VeraPdf.name(),
        %flavour,
        result = result.word(),
        rules = result.rules(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "PDF/A validation finished"
    );
    Some(result)
}

/// Both checks, as far as they are there. A file passes when each of them passes it.
#[tracing::instrument(skip_all, fields(pages = doc.page_count()))]
pub fn validate(doc: &Document, stop: &AtomicBool) -> Validation {
    let own = validate_builtin(doc, stop);
    let theirs = if stop.load(Ordering::Relaxed) {
        None
    } else {
        validate_verapdf(doc, stop)
    };
    if stop.load(Ordering::Relaxed) {
        return Validation {
            result: Check::Incomplete,
            by: Validator::BuiltIn,
        };
    }
    combined(own, theirs)
}

/// What two checks say together. What one finds is not taken back by the other, and what one of
/// them could not check is open.
fn combined(own: Check, theirs: Option<Check>) -> Validation {
    let Some(theirs) = theirs else {
        return Validation {
            result: own,
            by: Validator::BuiltIn,
        };
    };
    if matches!(own, Check::Passed(_)) != matches!(theirs, Check::Passed(_)) {
        tracing::warn!(
            built_in = own.word(),
            verapdf = theirs.word(),
            "PDF/A validators disagree"
        );
    }
    let (result, by) = match (own, theirs) {
        (Check::Violations(own), Check::Violations(mut rules)) => {
            rules.extend(own);
            rules.sort();
            rules.dedup();
            (Check::Violations(rules), Validator::VeraPdf)
        }
        (own @ Check::Violations(_), _) => (own, Validator::BuiltIn),
        (_, theirs @ Check::Violations(_)) => (theirs, Validator::VeraPdf),
        (Check::Incomplete, _) => (Check::Incomplete, Validator::BuiltIn),
        (Check::Passed(_), theirs) => (theirs, Validator::VeraPdf),
    };
    Validation { result, by }
}

pub fn check(doc: &Document, stop: &AtomicBool) -> Check {
    validate(doc, stop).result
}

fn problem() -> Error {
    Error::InvalidPdf("archive conversion could not be verified".into())
}

fn finish(b: &mut PdfBuilder, limits: Limits) -> Result<Vec<u8>> {
    b.set_version(1, 7);
    b.set_info_id(None);
    // ICC v2 matrix/TRC profile, valid with the PDF/A-2 output intent.
    let profile = include_bytes!("../icc/sRGB-v2-magic.icc").to_vec();
    let icc = b.try_add_object(V::Stream {
        dict: vec![(b"N".to_vec(), V::Int(3))],
        data: profile,
    })?;
    let intent = b.try_add_object(V::Dict(vec![
        (b"Type".to_vec(), V::name(b"OutputIntent")),
        (b"S".to_vec(), V::name(b"GTS_PDFA1")),
        (
            b"OutputConditionIdentifier".to_vec(),
            V::Str(b"sRGB".to_vec()),
        ),
        (b"DestOutputProfile".to_vec(), V::obj_ref(icc)),
    ]))?;
    let xml = r#"<?xpacket begin="﻿" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:pdfaid="http://www.aiim.org/pdfa/ns/id/">
<pdfaid:part>2</pdfaid:part><pdfaid:conformance>B</pdfaid:conformance>
</rdf:Description></rdf:RDF></x:xmpmeta>
<?xpacket end="w"?>"#;
    let meta = b.try_add_object(V::Stream {
        dict: vec![
            (b"Type".to_vec(), V::name(b"Metadata")),
            (b"Subtype".to_vec(), V::name(b"XML")),
        ],
        data: xml.as_bytes().to_vec(),
    })?;
    let root = b.get_object_mut(b.catalog_id()).ok_or_else(problem)?;
    root.dict_remove(b"Version");
    root.dict_set(b"Metadata", V::obj_ref(meta));
    root.dict_set(b"OutputIntents", V::Array(vec![V::obj_ref(intent)]));
    b.finish_with_id(limits, Some(crate::protect::random::<16>()?))
}

pub struct Archive {
    pub bytes: Vec<u8>,
    /// A fixed page appearance was necessary for unsupported source resources.
    pub rendered: bool,
    /// Whose check it passed.
    pub by: Validator,
}

fn verified(
    bytes: Vec<u8>,
    limits: Limits,
    pages: usize,
    stop: &AtomicBool,
) -> Result<Option<(Vec<u8>, Validator)>> {
    let doc = Document::open(bytes, limits)?;
    if doc.page_count() != pages {
        return Err(problem());
    }
    // A file that fails here need not wait for the other program.
    let own = validate_builtin(&doc, stop);
    if stop.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    // What the app finds or can't read in the original is not in the pictures of the pages.
    if !matches!(own, Check::Passed(_)) {
        return Ok(None);
    }
    let found = combined(own, validate_verapdf(&doc, stop));
    match found.result {
        Check::Passed(level) if level == "2b" => {
            Ok(Some((doc.raw_pdf().data().as_ref().to_vec(), found.by)))
        }
        Check::Violations(_) => Ok(None),
        _ => Err(problem()),
    }
}

/// Retain the original vector resources where possible. If those cannot meet
/// 2b, use the complete rendered appearances and a subsetted search layer.
#[tracing::instrument(skip_all, fields(pages = edit.page_count()))]
pub fn convert(
    edit: &EditSession,
    allow_decrypt: bool,
    stop: &AtomicBool,
    render: &dyn Fn(&Document, usize) -> Result<crate::DecodedImage>,
) -> Result<Archive> {
    tracing::info!(
        operation = "export",
        format = "pdfa-2b",
        pages = edit.page_count(),
        "archive export started"
    );
    let limits = edit.limits();
    let bytes = edit.export_copy(allow_decrypt, &|b| {
        crate::shrink::unsign(b);
        crate::security::prepare_archive(b, limits)?;
        if stop.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        finish(b, limits)
    })?;
    if let Some((bytes, by)) = verified(bytes, limits, edit.page_count(), stop)? {
        return Ok(Archive {
            bytes,
            rendered: false,
            by,
        });
    }
    let doc = edit.live_document()?;
    let mut b = PdfBuilder::new();
    let tree = b.try_alloc_id()?;
    let mut kids = Vec::new();
    let mut search_layers = Vec::new();
    let mut font: Option<crate::overlay::form_text::TextFont> = None;
    let mut remaining = limits.max_total_decompressed_bytes;
    for page in doc.pages() {
        if stop.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let image = render(&doc, page.index)?;
        let cost = image.raw_jpeg.as_ref().map_or_else(
            || {
                image
                    .pixels
                    .len()
                    .saturating_add(image.alpha.as_ref().map_or(0, Vec::len))
            },
            Vec::len,
        );
        remaining = remaining.checked_sub(cost).ok_or_else(problem)?;
        let id = b.try_embed_image_xobject(&image)?;
        let (w, h) = (page.width, page.height);
        let mut resources = V::Dict(vec![(
            b"XObject".to_vec(),
            V::Dict(vec![(b"PageImage".to_vec(), V::obj_ref(id))]),
        )]);
        let mut content = format!("q\n{w} 0 0 {h} 0 0 cm\n/PageImage Do\nQ\n");
        let image_end = content.len();
        let text = doc.page_text(page.index)?;
        if cfg!(feature = "write-text")
            && !text.truncated
            && !text.unknown_letters
            && !text.text.trim().is_empty()
        {
            let face = match &mut font {
                Some(face) => face,
                slot => slot.insert(crate::overlay::form_text::TextFont::new(
                    &mut b,
                    crate::shaping::ARABIC_FONT,
                )?),
            };
            let mut start = 0;
            for s in text.text.split_inclusive('\n') {
                let index = text.glyphs.partition_point(|g| g.byte_end <= start);
                start += s.len();
                if let Some(g) = text.glyphs.get(index).filter(|g| g.byte_start < start) {
                    let r = g.rect;
                    if let Ok(line) = face.line(
                        &mut b,
                        s.trim(),
                        r.h.clamp(4., 72.).into(),
                        r.x.into(),
                        (h - r.y - r.h).into(),
                    ) {
                        content.push_str(&line.replacen("BT\n", "BT\n3 Tr\n", 1));
                    }
                }
            }
            resources.dict_set(b"Font", face.resources());
        }
        let stream = b.try_add_object(V::Stream {
            dict: vec![],
            data: content.into_bytes(),
        })?;
        let id = b.try_add_object(V::Dict(vec![
            (b"Type".to_vec(), V::name(b"Page")),
            (b"Parent".to_vec(), V::obj_ref(tree)),
            (b"MediaBox".to_vec(), V::rect(0., 0., w.into(), h.into())),
            (b"Resources".to_vec(), resources),
            (b"Contents".to_vec(), V::obj_ref(stream)),
        ]))?;
        search_layers.push((id, stream, image_end));
        kids.push(V::obj_ref(id));
    }
    if let Some(face) = font {
        face.finish(&mut b)?;
    }
    b.set_object(
        tree,
        V::Dict(vec![
            (b"Type".to_vec(), V::name(b"Pages")),
            (b"Count".to_vec(), V::Int(kids.len() as i64)),
            (b"Kids".to_vec(), V::Array(kids)),
        ]),
    );
    let catalog = b.try_add_object(V::Dict(vec![
        (b"Type".to_vec(), V::name(b"Catalog")),
        (b"Pages".to_vec(), V::obj_ref(tree)),
    ]))?;
    b.set_catalog_id(catalog);
    let (bytes, by) = match verified(finish(&mut b, limits)?, limits, edit.page_count(), stop)? {
        Some(done) => done,
        None => {
            // A font subset can itself be unsuitable for archival use. Keep the
            // same complete page appearances and verify the image-only file anew.
            for (page, stream, end) in search_layers {
                let Some(V::Stream { data, .. }) = b.get_object_mut(stream) else {
                    return Err(problem());
                };
                data.truncate(end);
                let resource = b.get_object_mut(page).ok_or_else(problem)?;
                let mut resources = resource.dict_remove(b"Resources").ok_or_else(problem)?;
                resources.dict_remove(b"Font");
                resource.dict_set(b"Resources", resources);
            }
            verified(finish(&mut b, limits)?, limits, edit.page_count(), stop)?
                .ok_or_else(problem)?
        }
    };
    Ok(Archive {
        bytes,
        rendered: true,
        by,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_passes_only_when_every_check_that_is_there_passes_it() {
        use Validator::{BuiltIn, VeraPdf};
        let passed = || Check::Passed("2b".into());
        let broken =
            |rules: &[&str]| Check::Violations(rules.iter().map(|r| (*r).into()).collect());
        for (own, theirs, result, by) in [
            // Without the other program the app answers alone.
            (passed(), None, passed(), BuiltIn),
            (broken(&["6.4"]), None, broken(&["6.4"]), BuiltIn),
            (Check::Incomplete, None, Check::Incomplete, BuiltIn),
            // One that is there has to answer, and its silence is no pass of the app.
            (passed(), Some(passed()), passed(), VeraPdf),
            (passed(), Some(broken(&["6.1"])), broken(&["6.1"]), VeraPdf),
            (
                passed(),
                Some(Check::Incomplete),
                Check::Incomplete,
                VeraPdf,
            ),
            (broken(&["6.4"]), Some(passed()), broken(&["6.4"]), BuiltIn),
            (
                broken(&["6.4", "6.1"]),
                Some(broken(&["6.1", "6.3"])),
                broken(&["6.1", "6.3", "6.4"]),
                VeraPdf,
            ),
            (
                broken(&["6.4"]),
                Some(Check::Incomplete),
                broken(&["6.4"]),
                BuiltIn,
            ),
            (
                Check::Incomplete,
                Some(passed()),
                Check::Incomplete,
                BuiltIn,
            ),
            (
                Check::Incomplete,
                Some(broken(&["6.1"])),
                broken(&["6.1"]),
                VeraPdf,
            ),
            (
                Check::Incomplete,
                Some(Check::Incomplete),
                Check::Incomplete,
                BuiltIn,
            ),
        ] {
            let what = format!("{own:?} and {theirs:?}");
            assert_eq!(combined(own, theirs), Validation { result, by }, "{what}");
        }
    }

    #[test]
    fn only_a_complete_matching_report_can_pass() {
        let output = r#"<report><jobs><job>
          <validationReport profileName="PDF/A-2u validation profile" jobEndStatus="normal" isCompliant="true">
          <details passedRules="150" passedChecks="345" failedRules="0" failedChecks="0"/>
          </validationReport></job></jobs>
          <batchSummary totalJobs="1" failedToParse="0" encrypted="0" outOfMemory="0" veraExceptions="0">
          <validationReports compliant="1" nonCompliant="0" failedJobs="0"/></batchSummary></report>"#;
        assert_eq!(
            report(output.as_bytes(), "2u", true),
            Some(Check::Passed("2u".into()))
        );
        assert!(report(output.as_bytes(), "2b", true).is_none());
        assert!(report(output.as_bytes(), "2u", false).is_none());
        for field in [
            "failedRules",
            "failedChecks",
            "failedJobs",
            "nonCompliant",
            "veraExceptions",
            "outOfMemory",
            "failedToParse",
            "encrypted",
        ] {
            let bad = output.replace(&format!(r#"{field}="0""#), &format!(r#"{field}="1""#));
            assert!(report(bad.as_bytes(), "2u", true).is_none(), "{field}");
        }
        assert!(report(&output.as_bytes()[..100], "2u", true).is_none());
    }
}
