// SPDX-License-Identifier: MPL-2.0
//! Reuse the editable export's reading order and painted-image pass. Build
//! an EPUB container, keeping only a single chapter's markup in memory.
use super::{escape, read, rtl, Block, Package};
use crate::publication::{invalid, limit, traced, MAX_TOTAL};
use crate::{Document, Error, Result};
use hayro_syntax::object::{Dict, String as PdfString};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::io::Cursor;
use zip::ZipWriter;

const CONTAINER: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="EPUB/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
const XHTML: &str =
    r#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops""#;

fn language(doc: &Document) -> String {
    let xref = doc.raw_pdf().xref();
    xref.get::<Dict<'_>>(xref.root_id())
        .and_then(|d| d.get::<PdfString<'_>>(b"Lang"))
        .map(|s| crate::decode_pdf_string_bounded(s.as_bytes(), 64))
        .filter(|lang| {
            lang.starts_with(|c: char| c.is_ascii_alphabetic())
                && lang.split('-').all(|part| {
                    !part.is_empty()
                        && part.len() <= 8
                        && part.bytes().all(|b| b.is_ascii_alphanumeric())
                })
        })
        .unwrap_or_else(|| (if doc.reads_from_right() { "ar" } else { "und" }).into())
}
fn dir(rtl: bool) -> &'static str {
    if rtl {
        "rtl"
    } else {
        "ltr"
    }
}
fn block(out: &mut String, b: &Block) {
    let table = b.rows.len() > 1 || b.rows[0].len() > 1;
    if table {
        out.push_str("<table>")
    }
    for row in &b.rows {
        if table {
            out.push_str("<tr>")
        }
        for cell in row {
            let tag = if table {
                "td"
            } else if b.heading {
                "h2"
            } else {
                "p"
            };
            write!(
                out,
                r#"<{tag} dir="{}">{}</{tag}>"#,
                dir(rtl(&cell.text)),
                escape(&cell.text)
            )
            .unwrap();
        }
        if table {
            out.push_str("</tr>")
        }
    }
    if table {
        out.push_str("</table>")
    }
}
fn link(nav: &mut String, page: usize, title: &str) {
    write!(
        nav,
        r#"<li><a href="p{page}.xhtml" dir="{}">{}</a></li>"#,
        dir(rtl(title)),
        escape(title)
    )
    .unwrap();
}

/// Export a complete, copy-permitted document as reflowable EPUB 3.
pub fn export_epub(doc: &Document) -> Result<Vec<u8>> {
    traced("epub", "export", || write(doc))
}
fn write(doc: &Document) -> Result<Vec<u8>> {
    crate::pages::ensure_not_truncated(doc, "export to EPUB")?;
    if doc
        .security_report()
        .encryption
        .binding()
        .is_some_and(|p| p & 16 == 0)
    {
        return Err(Error::EncryptionUnsupported("copying is restricted".into()));
    }
    let snapshot = doc.layer_snapshot(crate::LayerIntent::Export, &[])?;
    let doc = snapshot.as_ref().unwrap_or(doc);
    if doc.page_count() == 0 {
        return Err(invalid());
    }
    let mut package = Package {
        zip: ZipWriter::new(Cursor::new(Vec::new())),
        remaining: doc.limits().max_total_decompressed_bytes.min(MAX_TOTAL),
        types: String::new(),
    };
    package.bytes("mimetype", b"application/epub+zip")?;
    package.bytes("META-INF/container.xml", CONTAINER.as_bytes())?;
    let title = escape(
        doc.metadata()
            .title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Wathaeq"),
    );
    let lang = language(doc);
    let direction = dir(doc.reads_from_right());
    let mut contents = String::new();
    for item in doc.outline() {
        if let Some(page) = item
            .page
            .filter(|&p| p < doc.page_count() && !item.title.trim().is_empty())
        {
            link(&mut contents, page + 1, &item.title);
        }
    }
    let from_pages = contents.is_empty();
    let mut manifest = String::new();
    let mut spine = String::new();
    let mut decoded = 0;
    let mut hash = Sha256::new();
    for info in doc.pages() {
        let number = info.index + 1;
        let page = read(doc, *info, &mut decoded, true)?;
        let mut body = String::new();
        let mut heading = None;
        for b in &page.blocks {
            if b.heading && heading.is_none() {
                heading = Some(b.rows[0][0].text.as_str())
            }
            block(&mut body, b);
        }
        for (index, pic) in page.pictures.iter().enumerate() {
            let id = format!("i{number}_{index}");
            let ext = pic.ext;
            let name = format!("{id}.{ext}");
            package.bytes(&format!("EPUB/{name}"), &pic.bytes)?;
            hash.update(&pic.bytes);
            write!(
                manifest,
                r#"<item id="{id}" href="{name}" media-type="image/{ext}"/>"#
            )
            .unwrap();
            write!(
                body,
                r#"<p><img src="{name}" alt="" style="max-width:100%;height:auto"/></p>"#
            )
            .unwrap();
        }
        let fallback = format!("Page {number}");
        let name = heading.unwrap_or(&fallback);
        if from_pages {
            link(&mut contents, number, name)
        }
        let chapter = format!(
            r#"{XHTML} xml:lang="{lang}" lang="{lang}" dir="{}"><head><title>{}</title></head><body>{body}</body></html>"#,
            dir(page.rtl),
            escape(name)
        );
        hash.update(chapter.as_bytes());
        package.bytes(&format!("EPUB/p{number}.xhtml"), chapter.as_bytes())?;
        write!(
            manifest,
            r#"<item id="p{number}" href="p{number}.xhtml" media-type="application/xhtml+xml"/>"#
        )
        .unwrap();
        write!(spine, r#"<itemref idref="p{number}"/>"#).unwrap();
        if manifest.len() + spine.len() + contents.len() > package.remaining {
            return Err(limit());
        }
    }
    let nav = format!(
        r#"{XHTML} xml:lang="{lang}" lang="{lang}" dir="{direction}"><head><title>{title}</title></head><body><nav epub:type="toc" id="toc"><h1>{title}</h1><ol>{contents}</ol></nav></body></html>"#
    );
    package.bytes("EPUB/nav.xhtml", nav.as_bytes())?;
    let author = doc
        .metadata()
        .author
        .as_deref()
        .map(|s| format!("<dc:creator>{}</dc:creator>", escape(s)))
        .unwrap_or_default();
    #[cfg(not(target_arch = "wasm32"))]
    let modified = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    // wasm32-unknown-unknown has no host clock.
    #[cfg(target_arch = "wasm32")]
    let modified = "1970-01-01T00:00:00Z";
    let uid = format!("{:x}", hash.finalize());
    let opf = format!(
        r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="uid" xml:lang="{lang}">
 <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="uid">urn:wathaeq:{uid}</dc:identifier><dc:title>{title}</dc:title><dc:language>{lang}</dc:language>{author}<meta property="dcterms:modified">{modified}</meta></metadata>
 <manifest><item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>{manifest}</manifest>
 <spine page-progression-direction="{direction}">{spine}</spine></package>"#
    );
    package.bytes("EPUB/content.opf", opf.as_bytes())?;
    Ok(package.zip.finish().map_err(|_| invalid())?.into_inner())
}
