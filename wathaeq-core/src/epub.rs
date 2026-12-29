// SPDX-License-Identifier: MPL-2.0
//! Offline EPUB 2/3 reading. Only the OPF manifest can supply chapter images.
use crate::create::flow::{Flow, Info, Style};
use crate::publication::{invalid, limit, traced, unpack, Files, MAX_ENTRIES};
use crate::{BookmarkSpec, ImageFormat, Limits, Result};
use percent_encoding::percent_decode_str;
use roxmltree::{Document as Xml, Node};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

pub use crate::export::export_epub;

fn source(bytes: &[u8]) -> Result<Cow<'_, str>> {
    if bytes.len() > 8 << 20 {
        return Err(limit());
    }
    let input = std::str::from_utf8(bytes)
        .map_err(|_| invalid())?
        .trim_start_matches('\u{feff}');
    // Older XHTML commonly declares a public DTD. Discard the declaration
    // without reading it. Never admit an internal subset or expand entities.
    if let Some((before, rest)) = input.split_once("<!DOCTYPE") {
        let (declaration, after) = rest.split_once('>').ok_or_else(invalid)?;
        if declaration.contains(['[', '<']) {
            return Err(invalid());
        }
        Ok(Cow::Owned(format!("{before}{after}")))
    } else {
        Ok(Cow::Borrowed(input))
    }
}
fn xml(input: &str) -> Result<Xml<'_>> {
    crate::publication::xml(input, 150_000)
}
fn child<'a, 'b>(node: Node<'a, 'b>, tag: &str) -> Result<Node<'a, 'b>> {
    node.children()
        .find(|n| n.has_tag_name(tag))
        .ok_or_else(invalid)
}
fn label(node: Node<'_, '_>, limits: Limits) -> Result<String> {
    let mut text = String::new();
    for value in node
        .descendants()
        .filter(|n| n.is_text())
        .filter_map(|n| n.text())
    {
        if text.len() + value.len() > limits.max_string_bytes {
            return Err(limit());
        }
        text.push_str(value);
    }
    Ok(text.trim().into())
}
fn local(base: &str, href: &str) -> Result<Option<String>> {
    if href.len() > 2048 {
        return Err(limit());
    }
    if href.starts_with("//")
        || href
            .split(['/', '#', '?'])
            .next()
            .is_some_and(|part| part.contains(':'))
    {
        return Ok(None);
    }
    let (path, fragment) = href.split_once('#').unwrap_or((href, ""));
    let path = percent_decode_str(path.split('?').next().unwrap_or_default())
        .decode_utf8()
        .map_err(|_| invalid())?;
    if path.starts_with('/') || path.contains(['\\', ':', '\0', '#']) {
        return Err(invalid());
    }
    let mut dest = base.to_owned();
    if !path.is_empty() {
        let mut parts: Vec<_> = base.split('/').collect();
        parts.pop();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop().ok_or_else(invalid)?;
                }
                _ => parts.push(part),
            }
        }
        dest = parts.join("/");
    }
    if !fragment.is_empty() {
        dest.push('#');
        dest.push_str(
            &percent_decode_str(fragment)
                .decode_utf8()
                .map_err(|_| invalid())?,
        );
    }
    if dest.len() > 2048 {
        return Err(limit());
    }
    Ok(Some(dest))
}
fn get<'a>(files: &'a Files, path: &str) -> Result<Cow<'a, str>> {
    source(files.get(path).ok_or_else(invalid)?)
}
struct Link {
    title: String,
    depth: usize,
    target: String,
}
fn navigation(files: &Files, path: &str, ncx: bool, limits: Limits) -> Result<Vec<Link>> {
    let text = get(files, path)?;
    let tree = xml(&text)?;
    let root = tree
        .descendants()
        .find(|n| {
            if ncx {
                n.has_tag_name("navMap")
            } else {
                n.has_tag_name("nav")
                    && n.attributes().any(|a| {
                        a.name() == "type" && a.value().split_whitespace().any(|v| v == "toc")
                    })
            }
        })
        .ok_or_else(invalid)?;
    // Validate the whole TOC before walking any label's descendants. Empty
    // labels and ignored destinations still consume the candidate budget.
    let item = if ncx { "navPoint" } else { "a" };
    let level = if ncx { "navPoint" } else { "ol" };
    let mut candidates = Vec::new();
    for node in root.descendants().filter(|n| n.has_tag_name(item)) {
        if candidates.len() >= limits.max_outline_items {
            return Err(limit());
        }
        // Bound actual nesting even when links occur outside lists. Only
        // lists (or NCX points) determine the resulting PDF outline level.
        let mut levels = 0usize;
        for (depth, ancestor) in node.ancestors().take_while(|&n| n != root).enumerate() {
            if depth >= limits.max_depth {
                return Err(limit());
            }
            if ancestor.has_tag_name(level) {
                levels += 1;
            }
        }
        candidates.push((node, levels.saturating_sub(1)));
    }
    let mut links = Vec::new();
    for (node, depth) in candidates {
        let (name, href) = if ncx {
            (
                child(node, "navLabel")?,
                child(node, "content")?.attribute("src"),
            )
        } else {
            (node, node.attribute("href"))
        };
        let Some(href) = href else { continue };
        let Some(target) = local(path, href)? else {
            continue;
        };
        let title = label(name, limits)?;
        if title.is_empty() {
            continue;
        }
        links.push(Link {
            title,
            depth,
            target,
        });
    }
    Ok(links)
}
struct Chapter<'a> {
    files: &'a Files,
    images: &'a HashSet<String>,
    path: &'a str,
    limits: Limits,
    flow: &'a mut Flow,
}

impl Chapter<'_> {
    fn walk(&mut self, n: Node<'_, '_>, mut style: Style, depth: usize) -> Result<()> {
        if depth > self.limits.max_depth {
            return Err(limit());
        }
        if n.is_text() {
            self.flow.text(style, n.text().unwrap_or_default());
            return Ok(());
        }
        if !n.is_element() {
            return Ok(());
        }
        let tag = n.tag_name().name();
        if matches!(
            tag,
            "script" | "style" | "template" | "object" | "iframe" | "head" | "audio" | "video"
        ) || n.has_attribute("hidden")
        {
            return Ok(());
        }
        let block = matches!(
            tag,
            "p" | "div"
                | "section"
                | "article"
                | "aside"
                | "header"
                | "footer"
                | "li"
                | "ul"
                | "ol"
                | "blockquote"
                | "pre"
                | "tr"
                | "table"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "br"
                | "hr"
                | "figure"
                | "figcaption"
        );
        if block {
            self.flow.flush()?
        }
        if let Some(id) = n.attribute("id") {
            if id.len() > 1024 {
                return Err(limit());
            }
            self.flow.anchor(format!("{}#{id}", self.path))?;
        }
        style.rtl = match n.attribute("dir") {
            Some("rtl") => Some(true),
            Some("ltr") => Some(false),
            _ => style.rtl,
        };
        match tag {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                style.heading = usize::from(tag.as_bytes()[1] - b'0')
            }
            "strong" | "b" | "th" => style.bold = true,
            "i" | "em" => style.italic = true,
            "blockquote" => style.quote = true,
            "pre" | "code" => style.code = true,
            "li" => self.flow.text(style, "- "),
            "img" | "image" => {
                if let Some(src) = n.attributes().find(|a| matches!(a.name(), "src" | "href")) {
                    if let Some(key) =
                        local(self.path, src.value())?.filter(|k| self.images.contains(k))
                    {
                        let data = self.files.get(&key).ok_or_else(invalid)?;
                        if !matches!(
                            ImageFormat::detect(data),
                            Some(ImageFormat::Png | ImageFormat::Jpeg)
                        ) {
                            return Err(invalid());
                        }
                        return self.flow.image(data);
                    }
                }
                if let Some(alt) = n.attribute("alt") {
                    self.flow.text(style, alt)
                }
                return Ok(());
            }
            _ => {}
        }
        let mut index = 0;
        for child in n.children() {
            if child.has_tag_name("td") || child.has_tag_name("th") {
                if index > 0 {
                    self.flow.text(style, " | ")
                }
                index += 1;
            }
            if tag == "ol" && child.has_tag_name("li") {
                self.flow.flush()?;
                index += 1;
                self.flow.text(style, &format!("{index}. "));
                for part in child.children() {
                    self.walk(part, style, depth + 1)?
                }
                self.flow.flush()?;
            } else {
                self.walk(child, style, depth + 1)?
            }
        }
        if block {
            self.flow.flush()?
        }
        Ok(())
    }
}

/// Return ordinary PDF bytes, ready for Document::open or EditSession::open.
pub fn open_to_pdf(bytes: &[u8], limits: Limits) -> Result<Vec<u8>> {
    traced("epub", "open", || read(bytes, limits.clamped()))
}
fn read(bytes: &[u8], limits: Limits) -> Result<Vec<u8>> {
    let files = unpack(bytes, limits)?;
    if files
        .get("mimetype")
        .is_some_and(|v| v.as_slice() != b"application/epub+zip")
    {
        return Err(invalid());
    }
    let container = get(&files, "META-INF/container.xml")?;
    let root = xml(&container)?;
    let path = root
        .descendants()
        .find(|n| {
            n.has_tag_name("rootfile")
                && n.attribute("media-type")
                    .is_none_or(|v| v == "application/oebps-package+xml")
        })
        .and_then(|n| n.attribute("full-path"))
        .ok_or_else(invalid)?;
    let text = get(&files, path)?;
    let package = xml(&text)?;
    let root = package.root_element();
    if !root.has_tag_name("package")
        || !matches!(
            root.attribute("version").and_then(|v| v.split('.').next()),
            Some("2" | "3")
        )
    {
        return Err(invalid());
    }
    let meta = child(root, "metadata")?;
    let value = |tag: &str| {
        meta.children()
            .find(|n| n.has_tag_name(tag))
            .map(|n| label(n, limits))
            .transpose()
            .map(Option::unwrap_or_default)
    };
    let spine = child(root, "spine")?;
    let mut flow = Flow::new(limits)?;
    flow.info = Info {
        title: value("title")?,
        author: value("creator")?,
        language: value("language")?,
        rtl: match spine.attribute("page-progression-direction") {
            Some("rtl") => Some(true),
            Some("ltr") => Some(false),
            _ => None,
        },
    };
    let mut items = HashMap::new();
    let mut images = HashSet::new();
    let mut nav = None;
    let mut ncx = None;
    for item in child(root, "manifest")?
        .children()
        .filter(|n| n.has_tag_name("item"))
    {
        let id = item.attribute("id").ok_or_else(invalid)?;
        let Some(href) = local(path, item.attribute("href").ok_or_else(invalid)?)? else {
            continue;
        };
        let kind = item.attribute("media-type").ok_or_else(invalid)?;
        if item
            .attribute("properties")
            .is_some_and(|p| p.split_whitespace().any(|v| v == "nav"))
        {
            nav = Some(href.clone())
        }
        match kind {
            "application/x-dtbncx+xml" if spine.attribute("toc").is_none_or(|v| v == id) => {
                ncx = Some(href.clone())
            }
            "image/png" | "image/jpeg" => {
                images.insert(href.clone());
            }
            _ => {}
        }
        if items.insert(id, (href, kind)).is_some() || items.len() > MAX_ENTRIES {
            return Err(invalid());
        }
    }
    let links = match (nav, ncx) {
        (Some(path), _) => navigation(&files, &path, false, limits)?,
        (_, Some(path)) => navigation(&files, &path, true, limits)?,
        _ => vec![],
    };
    let mut budget = limits.max_total_decompressed_bytes.min(32 << 20);
    for item in spine.children().filter(|n| n.has_tag_name("itemref")) {
        let (path, kind) = items
            .get(item.attribute("idref").ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        flow.anchor(path.clone())?;
        if images.contains(path) {
            flow.image(files.get(path).ok_or_else(invalid)?)?;
        } else {
            if !matches!(
                *kind,
                "application/xhtml+xml" | "text/html" | "image/svg+xml"
            ) {
                return Err(invalid());
            }
            let text = get(&files, path)?;
            budget = budget.checked_sub(text.len()).ok_or_else(limit)?;
            let tree = xml(&text)?;
            let root = tree.root_element();
            let mut chapter = Chapter {
                files: &files,
                images: &images,
                path,
                limits,
                flow: &mut flow,
            };
            chapter.walk(root, Style::default(), 0)?;
        }
        flow.end_chapter()?;
    }
    let marks = links
        .into_iter()
        .filter_map(|l| {
            let path = l.target.split('#').next()?;
            let page = *flow
                .anchors
                .get(&l.target)
                .or_else(|| flow.anchors.get(path))?;
            Some(BookmarkSpec {
                page,
                title: l.title,
                depth: l.depth,
            })
        })
        .collect();
    flow.finish(marks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use std::fmt::Write as _;

    fn toc(markup: &str, ncx: bool, limits: Limits) -> Result<Vec<Link>> {
        let doc = if ncx {
            format!("<ncx><navMap>{markup}</navMap></ncx>")
        } else {
            format!(
                r#"<nav xmlns:epub="http://www.idpf.org/2007/ops" epub:type="toc">{markup}</nav>"#
            )
        };
        let files = Files::from([("nav".to_owned(), doc.into_bytes())]);
        navigation(&files, "nav", ncx, limits)
    }

    #[test]
    fn empty_nested_links_obey_depth_without_list_markup() {
        let limits = Limits {
            max_depth: 4,
            ..Limits::attachment()
        };
        let nested = format!("{}{}", "<a href='c.xhtml'>".repeat(5), "</a>".repeat(5));
        assert!(matches!(
            toc(&nested, false, limits),
            Err(Error::BudgetExceeded(_))
        ));
    }

    #[test]
    fn every_toc_candidate_counts_before_filtering() {
        let limits = Limits {
            max_outline_items: 2,
            ..Limits::attachment()
        };
        for (ncx, item) in [
            (false, "<a href='c.xhtml'/>"),
            (false, "<a/>"),
            (
                true,
                "<navPoint><navLabel/><content src='c.xhtml'/></navPoint>",
            ),
        ] {
            assert!(toc(&item.repeat(2), ncx, limits).unwrap().is_empty());
            assert!(matches!(
                toc(&item.repeat(3), ncx, limits),
                Err(Error::BudgetExceeded(_))
            ));
        }
    }

    #[test]
    fn toc_keeps_list_depth_and_query_strings() {
        let links = toc(
            "<ol><li><a href='c.xhtml?q=x=y'>One</a><ol><li><a href='d.xhtml'>Two</a></li></ol></li></ol>",
            false, Limits::attachment()
        ).unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].target, "c.xhtml");
        assert_eq!((links[0].depth, links[1].depth), (0, 1));
    }

    #[test]
    fn xml_limits_attributes_per_tag_and_skips_quoted_values_and_text() {
        let mut attrs = String::new();
        for i in 0..4095 {
            write!(attrs, " a{i}='v'").unwrap();
        }
        let tag = format!(r#"<a{attrs} href = "file?q=1=2>3"/>"#);
        let text = "=".repeat(4097);
        xml(&format!("<root>{tag}{text}{tag}</root>")).unwrap();
        assert!(matches!(
            xml(&format!("<root><a{attrs} b='>' c='v'/></root>")),
            Err(Error::BudgetExceeded(_))
        ));
    }

    #[test]
    fn xml_counts_default_and_prefixed_namespaces_only_on_real_tags() {
        let mut attrs = String::from(" xmlns='urn:default' xmlns-extra='v'");
        for i in 0..63 {
            write!(attrs, " xmlns:p{i} = 'urn:example:{i}'").unwrap();
        }
        let over = format!("<a{attrs} xmlns:extra='urn:extra'/>");
        let skipped = format!("<!--{over}--><![CDATA[{over}]]><?note {over}?>");
        xml(&format!("<root>{skipped}<a{attrs}/></root>")).unwrap();
        assert!(matches!(
            xml(&format!("<root>{skipped}{over}</root>")),
            Err(Error::BudgetExceeded(_))
        ));
    }
}
