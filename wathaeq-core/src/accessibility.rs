// SPDX-License-Identifier: MPL-2.0
//! Inspect and prepare a separate tagged copy. Passing the mechanical checks
//! cannot establish that a description is meaningful or the reading order is correct.
mod scan;
mod structure;

use crate::{
    overlay::contents::page_ids, properties::Fields, EditSession, Error, Limits, PdfBuilder,
    PdfVal as V, Protection, Result,
};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const UA: &str = "http://www.aiim.org/pdfua/ns/id/";
const EMPTY: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"></rdf:RDF></x:xmpmeta>"#;

fn invalid() -> Error {
    Error::InvalidPdf("Cannot update this structure safely / تعذّر تحديث بنية المستند بأمان".into())
}

fn get<'a>(b: &'a PdfBuilder, v: &'a V, key: &[u8]) -> Option<&'a V> {
    match v.dict_get(key)? {
        V::Ref(id, _) => b.get_object(*id),
        value => Some(value),
    }
}
fn name<'a>(v: &'a V, key: &[u8]) -> &'a str {
    match v.dict_get(key) {
        Some(V::Name(s)) => std::str::from_utf8(s).unwrap_or_default(),
        _ => "",
    }
}
fn string(v: &V, key: &[u8]) -> Option<String> {
    match v.dict_get(key) {
        Some(V::Str(s)) => Some(crate::decode_pdf_string_bounded(s, 16384)),
        _ => None,
    }
}
fn level(role: &str) -> Option<u8> {
    match role.as_bytes() {
        [b'H', d @ b'1'..=b'6'] => Some(*d - b'0'),
        _ => None,
    }
}
fn language_ok(value: &str) -> bool {
    let mut parts = value.split('-');
    value.len() <= 64
        && parts.next().is_some_and(|p| {
            (2..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphabetic())
        })
        && parts.all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

pub(crate) fn headings(edit: &EditSession) -> Result<Vec<(usize, u8, String)>> {
    let doc = edit.live_document()?;
    let pages = scan::scan(&doc)?;
    let b = edit.materialize_marks()?.build_whole()?;
    let ids = page_ids(&b)?;
    let tree = structure::read(&b, &ids, &pages, edit.limits())?;
    let mut result = vec![];
    for item in tree.tags {
        if let (Some(p), Some(n)) = (item.page, level(&item.role)) {
            let text = if item.text.trim().is_empty() {
                doc.page_text(p)?
                    .text
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            } else {
                item.text
            };
            if !text.trim().is_empty() {
                result.push((p, n, text))
            }
        }
    }
    if result.is_empty() {
        for (p, page) in pages.iter().enumerate() {
            for run in &page.runs {
                if let Some(n) = level(&run.role) {
                    if !run.text.trim().is_empty() {
                        result.push((p, n, run.text.clone()))
                    }
                }
            }
        }
    }
    Ok(result)
}

/// Each problem gives the action in both interface languages. Page and item numbers start at one.
pub struct Finding {
    pub en: &'static str,
    pub ar: &'static str,
    pub page: Option<usize>,
    pub item: Option<usize>,
}
impl Finding {
    pub fn message(&self, rtl: bool) -> String {
        let mut msg = if rtl { self.ar } else { self.en }.to_string();
        if let Some(p) = self.page {
            msg.push_str(&format!(" · {} {p}", if rtl { "صفحة" } else { "Page" }))
        }
        if let Some(i) = self.item {
            msg.push_str(&format!(" · {} {i}", if rtl { "عنصر" } else { "Item" }))
        }
        msg
    }
}

/// One structure element, proposed tag or field, in reading order. Page indices are zero-based.
pub struct Item {
    id: Option<u32>,
    pub page: Option<usize>,
    pub role: String,
    pub text: String,
    pub description: String,
}

/// A private working copy bound to the exact document checked. No changes reach the original.
pub struct Review {
    b: PdfBuilder,
    ids: Vec<u32>,
    fields: Fields,
    packet: String,
    limits: Limits,
    lock: Option<Protection>,
    editable: bool,
    unresolved: bool,
    items: Vec<Item>,
    pub language: String,
    pub findings: Vec<Finding>,
    pub signed: bool,
    pub proposed: bool,
}

fn part_one(packet: &str) -> bool {
    crate::properties::read_xml(packet).is_ok_and(|d| {
        d.descendants().any(|n| {
            n.attribute((UA, "part")) == Some("1")
                || n.has_tag_name((UA, "part")) && n.text() == Some("1")
        })
    })
}

fn packet(xml: &str, fields: &Fields, identify: bool) -> Result<Vec<u8>> {
    let xml = crate::properties::rewrite(xml, fields)?;
    let doc = crate::properties::read_xml(&xml).map_err(|_| invalid())?;
    let mut cuts = Vec::new();
    for desc in doc
        .descendants()
        .filter(|n| n.has_tag_name((RDF, "Description")))
    {
        if let Some(a) = desc.attribute_node((UA, "part")) {
            cuts.push(a.range())
        }
        cuts.extend(
            desc.children()
                .filter(|n| n.has_tag_name((UA, "part")))
                .map(|n| n.range()),
        );
    }
    let mut out = String::with_capacity(xml.len());
    let mut at = 0;
    for r in cuts {
        if at > r.start {
            return Err(invalid());
        }
        out.push_str(&xml[at..r.start]);
        at = r.end;
    }
    out.push_str(&xml[at..]);
    if identify {
        let doc = crate::properties::read_xml(&out).map_err(|_| invalid())?;
        let rdf = doc
            .descendants()
            .find(|n| n.has_tag_name((RDF, "RDF")))
            .ok_or_else(invalid)?;
        let pos = out[..rdf.range().end].rfind("</").ok_or_else(invalid)?;
        let identification = format!(
            r#"<rdf:Description xmlns:rdf="{RDF}" rdf:about="" xmlns:pdfuaid="{UA}">
<pdfuaid:part>1</pdfuaid:part>
</rdf:Description>"#
        );
        out.insert_str(pos, &identification);
    }
    crate::properties::read_xml(&out).map_err(|_| invalid())?;
    Ok(out.into_bytes())
}

impl EditSession {
    /// Check the current document before any automatic changes. Where the file
    /// has no structure, prepare proposed tags for review in a private builder.
    #[tracing::instrument(skip_all,fields(pages=self.page_count()))]
    pub fn accessibility(&self) -> Result<Review> {
        self.ensure_base_editable("check accessibility")?;
        let properties = self.properties();
        let packet = self.xmp()?.unwrap_or_else(|| EMPTY.to_owned());
        let doc = self.live_document()?;
        let pages = scan::scan(&doc)?;
        let mut b = self.materialize_marks()?.build_whole()?;
        let ids = page_ids(&b)?;
        let tree = structure::read(&b, &ids, &pages, self.limits())?;
        let cat = b.get_object(b.catalog_id()).ok_or_else(invalid)?;
        let language = string(cat, b"Lang").unwrap_or_default();
        let proposed = get(&b, cat, b"StructTreeRoot")
            .and_then(|r| r.dict_get(b"K"))
            .is_none();
        let mut findings = Vec::new();
        let mut warn = |en, ar, page, item| findings.push(Finding { en, ar, page, item });
        if b.info_id()
            .and_then(|id| b.get_object(id))
            .and_then(|i| string(i, b"Title"))
            .is_none_or(|s| s.trim().is_empty())
        {
            warn(
                "Missing title. Enter a descriptive title.",
                "العنوان مفقود. أدخل عنواناً يصف المستند.",
                None,
                None,
            )
        }
        if get(&b, cat, b"ViewerPreferences").and_then(|d| d.dict_get(b"DisplayDocTitle"))
            != Some(&V::Bool(true))
        {
            warn(
                "The viewer hides the title. Save the repair to display it.",
                "العنوان مخفي. احفظ الإصلاح لإظهاره.",
                None,
                None,
            )
        }
        if !language_ok(&language) {
            warn(
                "Missing or invalid language. Enter en, ar or a language tag.",
                "اللغة مفقودة أو غير صالحة. أدخل ar أو en أو رمز اللغة.",
                None,
                None,
            )
        }
        if get(&b, cat, b"MarkInfo").and_then(|d| d.dict_get(b"Marked")) != Some(&V::Bool(true)) {
            warn(
                "The file is not marked as tagged. Review tags and save.",
                "الملف غير معلّم كمستند موسوم. راجع الوسوم واحفظ.",
                None,
                None,
            )
        }
        let mut unresolved = false;
        if proposed {
            warn(
                "No reading order. Review the proposed tags before saving.",
                "ترتيب القراءة مفقود. راجع الوسوم المقترحة قبل الحفظ.",
                None,
                None,
            )
        } else if !tree.document
            || tree.broken
            || (tree.tags.is_empty() && pages.iter().any(|p| !p.runs.is_empty()))
        {
            unresolved = true;
            warn(
                "Incomplete structure. Repair the Document tree and reading order in the source.",
                "البنية ناقصة. أصلح شجرة المستند وترتيب القراءة في المصدر.",
                None,
                None,
            )
        }
        if !part_one(&packet) {
            warn(
                "Missing PDF/UA identification. Finish the repairs and save a checked copy.",
                "تعريف PDF/UA مفقود. أكمل الإصلاحات واحفظ نسخة بعد مراجعتها.",
                None,
                None,
            )
        }
        if doc.page_count() > 20 && doc.outline().is_empty() {
            unresolved = true;
            warn(
                "Long file without bookmarks. Generate bookmarks from headings first.",
                "مستند طويل بلا إشارات مرجعية. أنشئها من العناوين أولاً.",
                None,
                None,
            )
        }
        if properties.fonts.iter().any(|f| !f.embedded) {
            unresolved = true;
            warn(
                "Some fonts are not embedded. Embed them when exporting from the source.",
                "بعض الخطوط غير مضمنة. ضمّنها عند التصدير من المصدر.",
                None,
                None,
            )
        }
        for (i, (&id, p)) in ids.iter().zip(&pages).enumerate() {
            let page = b.get_object(id).ok_or_else(invalid)?;
            if name(page, b"Tabs") != "S" {
                warn(
                    "Tab order is not structural. Save to follow the tags.",
                    "ترتيب التنقل لا يتبع البنية. احفظ ليتبع الوسوم.",
                    Some(i + 1),
                    None,
                )
            }
            if p.complex {
                unresolved = true;
                warn(
                    "Nested or inline graphics need review. Check tags and descriptions in the source.",
                    "راجع وسوم الرسومات المضمنة وأوصافها في المصدر.",
                    Some(i+1),
                    None,
                )
            }
            if !proposed
                && p.runs
                    .iter()
                    .any(|r| r.mcid.is_none_or(|m| !tree.mapped.contains(&(i, m))))
            {
                unresolved = true;
                warn(
                    "Content is outside the reading order. Tag it in the source, including image descriptions.",
                    "يوجد محتوى خارج ترتيب القراءة. أضف وسومه وأوصاف الصور في المصدر.",
                    Some(i+1),
                    None,
                )
            }
        }
        let mut items = if proposed {
            if pages
                .iter()
                .any(|p| p.runs.iter().any(|r| r.mcid.is_some()))
            {
                unresolved = true;
                warn(
                    "Orphaned content IDs. Restore the original structure before tagging.",
                    "معرّفات المحتوى بلا بنية. استعد البنية الأصلية قبل إضافة الوسوم.",
                    None,
                    None,
                );
                vec![]
            } else {
                structure::tag(&mut b, &doc, &ids, &pages)?
            }
        } else {
            tree.tags
        };
        for (&id, v) in b.objects() {
            if v.dict_get(b"FT").is_some() && v.dict_get(b"T").is_some() {
                items.push(Item {
                    id: Some(id),
                    page: None,
                    role: "Field".into(),
                    text: string(v, b"T").unwrap_or_default(),
                    description: string(v, b"TU").unwrap_or_default(),
                })
            }
        }
        let mut last_level = 0;
        for (i, item) in items.iter().enumerate() {
            if let Some(n) = level(&item.role) {
                if n > last_level + 1 {
                    warn("Skipped a heading level. Start with H1 and increase by one level at a time.",
                        "تخطيت مستوى عنوان. ابدأ بالمستوى H1 ثم انتقل إلى المستوى التالي فقط.",
                        item.page.map(|p| p+1), Some(i+1));
                }
                last_level = n;
            }
            if item.description.trim().is_empty() {
                let p = item.page.map(|p| p + 1);
                match item.role.as_str() {
                    "Figure" => warn(
                        "Picture has no description. Enter alternate text.",
                        "الصورة بلا وصف. أدخل نصاً بديلاً.",
                        p,
                        Some(i + 1),
                    ),
                    "Field" => warn(
                        "Field has no label. Enter a short label.",
                        "الحقل بلا تسمية. أدخل تسمية قصيرة.",
                        p,
                        Some(i + 1),
                    ),
                    _ => {}
                }
            }
        }
        let editable = properties.editable
            && !self.requires_decrypt_consent()
            && !b.is_unclear()
            && get(
                &b,
                b.get_object(b.catalog_id()).ok_or_else(invalid)?,
                b"StructTreeRoot",
            )
            .is_some();
        tracing::info!(
            findings = findings.len(),
            items = items.len(),
            proposed,
            "accessibility review ready"
        );
        Ok(Review {
            b,
            ids,
            fields: properties.fields,
            packet,
            limits: self.limits(),
            lock: self.protection().cloned(),
            editable,
            unresolved,
            items,
            language,
            findings,
            signed: properties.signed,
            proposed,
        })
    }
}

impl Review {
    pub fn title(&self) -> &str {
        &self.fields.title
    }
    pub fn items(&self) -> &[Item] {
        &self.items
    }
    pub fn editable(&self) -> bool {
        self.editable
    }
    /// Whether all known blockers to writing the PDF/UA identifier are resolved.
    pub fn can_identify(&self) -> bool {
        let mut last = 0;
        !self.unresolved
            && self.items.iter().all(|item| {
                if let Some(n) = level(&item.role) {
                    if n > last + 1 {
                        return false;
                    }
                    last = n;
                }
                !matches!(item.role.as_str(), "Figure" | "Field") || !item.description.is_empty()
            })
    }
    /// Change a semantic role, alternate text or field label. Never accept raw PDF syntax.
    pub fn edit(&mut self, index: usize, role: &str, description: &str) -> Result<()> {
        let item = self.items.get_mut(index).ok_or_else(invalid)?;
        if item.id.is_none()
            || description.encode_utf16().count() * 2 + 2 > self.limits.max_string_bytes
            || (role != item.role
                && (item.role == "Field"
                    || item.role == "Figure"
                    || !(role == "P" || level(role).is_some())))
        {
            return Err(invalid());
        }
        item.role = role.into();
        item.description = description.trim().to_owned();
        Ok(())
    }

    /// Apply repairs to a new file. Only identify as PDF/UA after human review
    /// and when no known outstanding problems remain.
    #[tracing::instrument(skip_all, fields(reviewed=reviewed))]
    pub fn repair(&mut self, title: &str, language: &str, reviewed: bool) -> Result<Vec<u8>> {
        if !self.editable || !reviewed {
            return Err(invalid());
        }
        if title.trim().is_empty()
            || title.encode_utf16().count() * 2 + 2 > self.limits.max_string_bytes
        {
            return Err(Error::InvalidPdf(
                "Enter a short document title / أدخل عنواناً قصيراً للمستند".into(),
            ));
        }
        if !language_ok(language) {
            return Err(Error::InvalidPdf(
                "Enter a language tag such as ar or en / أدخل رمز لغة مثل ar أو en".into(),
            ));
        }
        let identify = self.can_identify();
        let b = &mut self.b;
        self.fields.title = title.trim().into();
        for item in &self.items {
            if matches!(item.role.as_str(), "Figure" | "Field") && item.description.is_empty() {
                return Err(Error::InvalidPdf("Complete picture descriptions and field labels / أكمل أوصاف الصور وتسميات الحقول".into()));
            }
            let Some(id) = item.id else { continue };
            let obj = b.get_object_mut(id).ok_or_else(invalid)?;
            if item.role == "Field" {
                obj.dict_set(b"TU", V::text_str(&item.description))
            } else {
                obj.dict_set(b"S", V::name(item.role.as_bytes()));
                if !item.description.is_empty() {
                    obj.dict_set(b"Alt", V::text_str(&item.description))
                } else {
                    obj.dict_remove(b"Alt");
                }
            }
        }
        for &id in &self.ids {
            b.get_object_mut(id)
                .ok_or_else(invalid)?
                .dict_set(b"Tabs", V::name(b"S"))
        }
        let mut info = b
            .info_id()
            .and_then(|id| b.get_object(id))
            .cloned()
            .unwrap_or_else(|| V::Dict(vec![]));
        info.dict_set(b"Title", V::text_str(&self.fields.title));
        let info = b.try_add_object(info)?;
        b.set_info_id(Some(info));
        let metadata = b.try_add_object(V::Stream {
            dict: vec![
                (b"Type".to_vec(), V::name(b"Metadata")),
                (b"Subtype".to_vec(), V::name(b"XML")),
            ],
            data: packet(&self.packet, &self.fields, identify)?,
        })?;
        let mut cat = b.get_object(b.catalog_id()).cloned().ok_or_else(invalid)?;
        for (key, flag) in [
            (
                b"ViewerPreferences".as_slice(),
                b"DisplayDocTitle".as_slice(),
            ),
            (b"MarkInfo", b"Marked"),
        ] {
            let mut d = get(b, &cat, key)
                .cloned()
                .unwrap_or_else(|| V::Dict(vec![]));
            d.dict_set(flag, V::Bool(true));
            if key == b"MarkInfo" {
                d.dict_remove(b"Suspects");
            }
            cat.dict_set(key, d);
        }
        cat.dict_set(b"Lang", V::text_str(language));
        cat.dict_set(b"Metadata", V::obj_ref(metadata));
        b.set_object(b.catalog_id(), cat);
        match &self.lock {
            Some(lock) => b.finish_protected(lock, self.limits),
            None => b.finish_compact(self.limits),
        }
    }
}
