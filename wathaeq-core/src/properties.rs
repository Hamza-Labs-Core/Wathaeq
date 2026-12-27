// SPDX-License-Identifier: MPL-2.0
//! Document information, catalog XMP and fonts.
use crate::error::{Error, Result};
use crate::pages::EditSession;
use crate::writer::{inspect_pdf_base_xref, PdfBuilder, PdfVal};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, Stream, String as PdfString};
use std::collections::BTreeSet;

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const DC: &str = "http://purl.org/dc/elements/1.1/";
const PDF: &str = "http://ns.adobe.com/pdf/1.3/";
const XMP: &str = "http://ns.adobe.com/xap/1.0/";

/// Editable document information.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct Fields {
    /// Document title.
    pub title: String,
    /// Author or authors.
    pub author: String,
    /// Description.
    pub subject: String,
    /// Keywords separated by commas or semicolons.
    pub keywords: String,
}

impl std::fmt::Debug for Fields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Fields { .. }")
    }
}

/// Details of a font resource.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct Font {
    /// Base font name.
    pub name: String,
    /// PDF subtype, including the descendant for composite fonts.
    pub kind: String,
    /// Encoding or CMap.
    pub encoding: String,
    /// The PDF supplies glyphs.
    pub embedded: bool,
    /// Six-letter subset tag present.
    pub subset: bool,
}

/// Information about the open file.
pub struct Properties {
    /// Current editable values.
    pub fields: Fields,
    /// Application that created the original document.
    pub creator: String,
    /// PDF converter.
    pub producer: String,
    /// Creation timestamp as stored.
    pub created: String,
    /// Modification timestamp as stored.
    pub modified: String,
    /// Original size in bytes.
    pub bytes: usize,
    /// All distinct font resources.
    pub fonts: BTreeSet<Font>,
    /// Signature or byte range present, without asserting validity.
    pub signed: bool,
    /// Permissions and metadata allow changes.
    pub editable: bool,
}

fn name(d: &Dict<'_>, key: &[u8]) -> Option<String> {
    d.get::<Name<'_>>(key).map(|n| n.as_str().to_owned())
}

fn font(d: &Dict<'_>, fallback: &str) -> Option<Font> {
    let mut kind = name(d, b"Subtype")?;
    let child = d
        .get::<Array<'_>>(b"DescendantFonts")
        .and_then(|a| a.iter::<Dict<'_>>().next());
    let face = child.as_ref().unwrap_or(d);
    if let Some(c) = &child {
        if let Some(sub) = name(c, b"Subtype") {
            kind.push_str(&format!(" / {sub}"));
        }
    }
    let desc = face.get::<Dict<'_>>(b"FontDescriptor");
    let base = name(d, b"BaseFont")
        .or_else(|| name(face, b"BaseFont"))
        .or_else(|| desc.as_ref().and_then(|x| name(x, b"FontName")))
        .or_else(|| name(d, b"Name"))
        .unwrap_or_else(|| fallback.to_owned());
    let subset = base.as_bytes().get(6) == Some(&b'+')
        && base.as_bytes()[..6].iter().all(u8::is_ascii_uppercase);
    let embedded = face.contains_key(b"CharProcs")
        || desc.is_some_and(|x| {
            x.contains_key(b"FontFile")
                || x.contains_key(b"FontFile2")
                || x.contains_key(b"FontFile3")
        });
    let encoding = name(d, b"Encoding")
        .or_else(|| {
            d.get::<Dict<'_>>(b"Encoding").map(|x| {
                let mut enc = name(&x, b"BaseEncoding").unwrap_or_else(|| "Custom".into());
                if x.contains_key(b"Differences") {
                    enc.push_str(" + Differences");
                }
                enc
            })
        })
        .or_else(|| {
            d.get::<Stream<'_>>(b"Encoding")
                .map(|s| name(s.dict(), b"CMapName").unwrap_or_else(|| "CMap".into()))
        })
        .unwrap_or_else(|| "—".into());
    Some(Font {
        name: base,
        kind,
        encoding,
        embedded,
        subset,
    })
}

fn invalid() -> Error {
    Error::InvalidPdf("cannot safely update document metadata".into())
}

pub(crate) fn read_xml(xml: &str) -> Result<roxmltree::Document<'_>> {
    roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 100_000,
            ..Default::default()
        },
    )
    .map_err(|_| invalid())
}

fn value(doc: &roxmltree::Document<'_>, ns: &str, key: &str) -> Option<String> {
    for desc in doc
        .descendants()
        .filter(|n| n.has_tag_name((RDF, "Description")))
    {
        if let Some(v) = desc.attribute((ns, key)) {
            return Some(v.into());
        }
        if let Some(n) = desc.children().find(|n| n.has_tag_name((ns, key))) {
            let items: Vec<_> = n
                .descendants()
                .filter(|i| i.has_tag_name((RDF, "li")))
                .collect();
            if let Some(i) = items.iter().find(|i| {
                i.attribute(("http://www.w3.org/XML/1998/namespace", "lang")) == Some("x-default")
            }) {
                return Some(i.text().unwrap_or_default().into());
            }
            if !items.is_empty() {
                return Some(
                    items
                        .iter()
                        .filter_map(|i| i.text())
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            return Some(n.text().unwrap_or_default().into());
        }
    }
    None
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\r', "&#13;")
}

pub(crate) fn rewrite(xml: &str, f: &Fields) -> Result<String> {
    let doc = read_xml(xml)?;
    let rdf = doc
        .descendants()
        .find(|n| n.has_tag_name((RDF, "RDF")))
        .ok_or_else(invalid)?;
    let target = |ns: Option<&str>, key: &str| {
        matches!(
            (ns, key),
            (Some(DC), "title" | "creator" | "description" | "subject") | (Some(PDF), "Keywords")
        )
    };
    let mut cuts = Vec::new();
    for d in rdf
        .children()
        .filter(|n| n.has_tag_name((RDF, "Description")))
    {
        for a in d.attributes().filter(|a| target(a.namespace(), a.name())) {
            cuts.push(a.range());
        }
        for n in d
            .children()
            .filter(|n| target(n.tag_name().namespace(), n.tag_name().name()))
        {
            cuts.push(n.range());
        }
    }
    // Copy the untouched ranges once, even for packets with many repeated fields.
    let mut out = String::with_capacity(xml.len());
    let mut at = 0;
    for r in cuts {
        out.push_str(&xml[at..r.start]);
        at = r.end;
    }
    out.push_str(&xml[at..]);
    let keywords = f
        .keywords
        .split([',', ';', '،', '؛'])
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| format!("<rdf:li>{}</rdf:li>", escape(k)))
        .collect::<String>();
    let desc = format!(
        r#"<rdf:Description xmlns:rdf="{RDF}" xmlns:dc="{DC}" xmlns:pdf="{PDF}" rdf:about="">
<dc:title><rdf:Alt><rdf:li xml:lang="x-default">{}</rdf:li></rdf:Alt></dc:title>
<dc:creator><rdf:Seq><rdf:li>{}</rdf:li></rdf:Seq></dc:creator>
<dc:description><rdf:Alt><rdf:li xml:lang="x-default">{}</rdf:li></rdf:Alt></dc:description>
<pdf:Keywords>{}</pdf:Keywords><dc:subject><rdf:Bag>{keywords}</rdf:Bag></dc:subject>
</rdf:Description>"#,
        escape(&f.title),
        escape(&f.author),
        escape(&f.subject),
        escape(&f.keywords)
    );
    let range = rdf.range();
    if xml[range.clone()].ends_with("/>") {
        let tag = xml[range.clone()][1..]
            .split([' ', '\n', '\t', '\r', '/'])
            .next()
            .ok_or_else(invalid)?;
        out.replace_range(range.end - 2..range.end, &format!(">{desc}</{tag}>"));
    } else {
        let end = out.len() - (xml.len() - range.end);
        let pos = out[..end].rfind("</").ok_or_else(invalid)?;
        out.insert_str(pos, &desc);
    }
    read_xml(&out)?;
    Ok(out)
}

// Each indirect object is visited once by the xref iterator. Also inspect inline
// objects, including signature values and resource dictionaries inside forms.
fn inspect(obj: &Object<'_>, depth: usize, fonts: &mut BTreeSet<Font>, signed: &mut bool) {
    if depth == 0 {
        return;
    }
    let d = match obj {
        Object::Dict(d) => d,
        Object::Stream(s) => s.dict(),
        Object::Array(a) => {
            for item in a.raw_iter() {
                if let MaybeRef::NotRef(inner) = item {
                    inspect(&inner, depth - 1, fonts, signed);
                }
            }
            return;
        }
        _ => return,
    };
    let ty = name(d, b"Type");
    *signed |=
        matches!(ty.as_deref(), Some("Sig" | "DocTimeStamp")) || d.contains_key(b"ByteRange");
    if ty.as_deref() == Some("Font")
        && !d.contains_key(b"CIDSystemInfo")
        && d.contains_key(b"BaseFont")
    {
        if let Some(f) = font(d, "—") {
            fonts.insert(f);
        }
    }
    if let Some(list) = d.get::<Dict<'_>>(b"Font") {
        for (key, _) in list.entries() {
            if let Some(f) = list
                .get::<Dict<'_>>(key.as_ref())
                .and_then(|d| font(&d, &String::from_utf8_lossy(key.as_ref())))
            {
                fonts.insert(f);
            }
        }
    }
    for (_, item) in d.entries() {
        if let MaybeRef::NotRef(inner) = item {
            inspect(&inner, depth - 1, fonts, signed);
        }
    }
}

impl EditSession {
    pub(crate) fn xmp(&self) -> Result<Option<String>> {
        let x = self.base_document().raw_pdf().xref();
        let cat = x.get::<Dict<'_>>(x.root_id()).ok_or_else(invalid)?;
        if !cat.contains_key(b"Metadata") {
            return Ok(None);
        }
        let stream = cat.get::<Stream<'_>>(b"Metadata").ok_or_else(invalid)?;
        let (bytes, _) = crate::preflight::decode_stream_bounded(
            &stream,
            self.limits,
            self.limits.max_stream_bytes.min(8 * 1024 * 1024),
            None,
            true,
            None,
        )
        .map_err(|_| invalid())?;
        String::from_utf8(bytes.ok_or_else(invalid)?)
            .map(Some)
            .map_err(|_| invalid())
    }

    /// Read information from the file, including XMP-only values and pending changes.
    pub fn properties(&self) -> Properties {
        let base = self.base_document();
        let pdf = base.raw_pdf();
        let report = base.security_report();
        let info = inspect_pdf_base_xref(pdf, self.limits)
            .ok()
            .and_then(|i| i.info_ref)
            .and_then(|id| pdf.xref().get::<Dict<'_>>(id));
        let packet = self.xmp();
        let xml = packet
            .as_ref()
            .ok()
            .and_then(|s| s.as_deref())
            .and_then(|s| read_xml(s).ok());
        let get = |key: &[u8], ns: &str, local: &str| {
            info.as_ref()
                .and_then(|d| d.get::<PdfString<'_>>(key))
                .map(|s| {
                    crate::security::decode_pdf_string_bounded(
                        s.as_bytes(),
                        self.limits.max_string_bytes,
                    )
                })
                .or_else(|| xml.as_ref().and_then(|x| value(x, ns, local)))
        };
        let fields = self
            .current
            .properties
            .as_deref()
            .cloned()
            .unwrap_or_else(|| Fields {
                title: get(b"Title", DC, "title").unwrap_or_default(),
                author: get(b"Author", DC, "creator").unwrap_or_default(),
                subject: get(b"Subject", DC, "description").unwrap_or_default(),
                keywords: get(b"Keywords", PDF, "Keywords")
                    .or_else(|| xml.as_ref().and_then(|x| value(x, DC, "subject")))
                    .unwrap_or_default(),
            });
        let mut fonts = BTreeSet::new();
        let mut signed = !report.signatures.is_empty();
        for idx in self.active_source_indices() {
            for obj in self.sources[idx]
                .raw_pdf()
                .objects()
                .into_iter()
                .take(self.limits.max_objects)
            {
                inspect(&obj, self.limits.max_depth, &mut fonts, &mut signed);
            }
        }
        let editable = self.ensure_base_editable("change properties").is_ok()
            && report.encryption.binding().is_none_or(|p| p & 8 != 0)
            && packet.is_ok()
            && (matches!(packet, Ok(None))
                || xml
                    .as_ref()
                    .is_some_and(|x| x.descendants().any(|n| n.has_tag_name((RDF, "RDF")))));
        Properties {
            fields,
            fonts,
            signed,
            editable,
            bytes: self.base_bytes.len(),
            creator: get(b"Creator", XMP, "CreatorTool").unwrap_or_default(),
            producer: get(b"Producer", PDF, "Producer").unwrap_or_default(),
            created: get(b"CreationDate", XMP, "CreateDate").unwrap_or_default(),
            modified: get(b"ModDate", XMP, "ModifyDate").unwrap_or_default(),
        }
    }

    /// Stage one undoable edit. Signed files require explicit consent.
    pub fn set_properties(&mut self, fields: Fields, confirmed: bool) -> Result<()> {
        let old = self.properties();
        if !old.editable || (old.signed && !confirmed) {
            return Err(invalid());
        }
        if fields == old.fields {
            return Ok(());
        }
        for s in [
            &fields.title,
            &fields.author,
            &fields.subject,
            &fields.keywords,
        ] {
            if s.encode_utf16().count() * 2 + 2 > self.limits.max_string_bytes {
                return Err(invalid());
            }
        }
        if let Some(xml) = self.xmp()? {
            rewrite(&xml, &fields)?;
        }
        self.push_undo_checkpoint();
        self.current.properties = Some(std::sync::Arc::new(fields));
        Ok(())
    }

    pub(crate) fn write_properties(
        &self,
        b: &mut PdfBuilder,
        cat: u32,
        info: Option<PdfVal>,
        fields: &Fields,
    ) -> Result<u32> {
        let mut info = info.unwrap_or_else(|| PdfVal::Dict(vec![]));
        for (key, v) in [
            ("Title", &fields.title),
            ("Author", &fields.author),
            ("Subject", &fields.subject),
            ("Keywords", &fields.keywords),
        ] {
            info.dict_set(key.as_bytes(), PdfVal::text_str(v));
        }
        if let Some(xml) = self.xmp()? {
            let id = b.try_add_object(PdfVal::Stream {
                dict: vec![
                    (b"Type".to_vec(), PdfVal::name(b"Metadata")),
                    (b"Subtype".to_vec(), PdfVal::name(b"XML")),
                ],
                data: rewrite(&xml, fields)?.into_bytes(),
            })?;
            b.get_object_mut(cat)
                .ok_or_else(invalid)?
                .dict_set(b"Metadata", PdfVal::obj_ref(id));
        }
        b.try_add_object(info)
    }
}
