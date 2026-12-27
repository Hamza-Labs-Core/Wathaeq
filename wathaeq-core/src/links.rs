// SPDX-License-Identifier: MPL-2.0
//! Link annotations in page-slot order. Resolve both ends only when writing the page tree.
use crate::pages::{ensure_not_truncated, resolve_pdf_val};
use crate::writer::{PdfBuilder, PdfVal};
use crate::{sanitize_external_url, EditSession, Error, LinkTarget, Rect, Result};
use hayro_syntax::object::{Array, Dict, Name};
use hayro_syntax::xref::XRef;
use std::{collections::BTreeMap, fmt, sync::Arc};

#[derive(Clone)]
enum Target {
    Page(u64),
    Uri(String),
}
packed!(enum Target { 0: Page { 0: slot }, 1: Uri { 0: uri } });

#[derive(Clone, Default)]
pub(crate) struct PageLinks {
    // Keys count only Link dictionaries, so adding or removing a comment cannot shift them.
    changes: BTreeMap<usize, Option<Target>>,
    added: Vec<([f64; 4], Target)>,
}
packed!(struct PageLinks { changes, added });

impl fmt::Debug for PageLinks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageLinks")
            .field("changes", &self.changes.len())
            .field("added", &self.added.len())
            .finish()
    }
}

fn invalid() -> Error {
    Error::InvalidPdf("invalid link or destination".into())
}

impl EditSession {
    fn link_slot(&self, page: usize) -> Result<u64> {
        self.page_id(page).ok_or(Error::PageOutOfBounds {
            page,
            count: self.page_count(),
        })
    }

    fn link_target(&self, target: LinkTarget) -> Result<Target> {
        match target {
            LinkTarget::InternalPage(p) => Ok(Target::Page(self.link_slot(p)?)),
            LinkTarget::ExternalUri(uri) => sanitize_external_url(&uri)
                .filter(|u| u.len() <= self.limits.max_string_bytes)
                .map(Target::Uri)
                .ok_or_else(invalid),
            LinkTarget::Blocked(_) => Err(invalid()),
        }
    }

    fn editable_links(&self, page: usize) -> Result<(u64, PageLinks)> {
        let slot = self.link_slot(page)?;
        let source = self.mark_target(page)?.map_or(0, |p| p.0);
        for doc in [&self.sources[0], &self.sources[source]] {
            ensure_not_truncated(doc, "edit links")?;
            if doc
                .security_report()
                .encryption
                .binding()
                .is_some_and(|p| p & 32 == 0)
            {
                return Err(Error::EncryptionUnsupported(
                    "annotations are restricted".into(),
                ));
            }
        }
        Ok((
            slot,
            self.current.links.get(&slot).cloned().unwrap_or_default(),
        ))
    }

    fn commit_links(&mut self, slot: u64, links: PageLinks) {
        self.push_undo_checkpoint();
        Arc::make_mut(&mut self.current.links).insert(slot, links);
    }

    /// Add a link over an area in the displayed page's top-left coordinate system.
    pub fn add_link(&mut self, page: usize, area: Rect, target: LinkTarget) -> Result<()> {
        self.add_links(page, &[area], target)
    }

    /// Give each selected line a separate hit box, in one undo step.
    pub fn add_links(&mut self, page: usize, areas: &[Rect], target: LinkTarget) -> Result<()> {
        let target = self.link_target(target)?;
        let (slot, mut links) = self.editable_links(page)?;
        let doc = self.live_document()?;
        let info = doc.page_info(page)?;
        let count = doc.raw_pdf().pages()[page]
            .raw()
            .get::<Array<'_>>(b"Annots")
            .map_or(0, |a| a.raw_iter().count());
        if areas.is_empty() || count.saturating_add(areas.len()) > self.limits.max_page_annotations
        {
            return Err(invalid());
        }
        for &r in areas {
            if !(r.x >= 0.
                && r.y >= 0.
                && r.w > 0.
                && r.h > 0.
                && r.x + r.w <= info.width + 0.01
                && r.y + r.h <= info.height + 0.01)
            {
                return Err(invalid());
            }
            let [x, y, _, _, _, _, u, v] = doc.display_quad(page, r)?;
            links
                .added
                .push(([x.min(u), y.min(v), x.max(u), y.max(v)], target.clone()));
        }
        self.commit_links(slot, links);
        Ok(())
    }

    /// Change the destination of a link by its index in the live document's page_links.
    pub fn change_link(&mut self, page: usize, index: usize, target: LinkTarget) -> Result<()> {
        self.replace_link(page, index, Some(self.link_target(target)?))
    }

    /// Remove just this link, leaving its words and other annotations alone.
    pub fn remove_link(&mut self, page: usize, index: usize) -> Result<()> {
        self.replace_link(page, index, None)
    }

    fn replace_link(&mut self, page: usize, index: usize, target: Option<Target>) -> Result<()> {
        let (slot, mut links) = self.editable_links(page)?;
        let ordinal = self
            .live_document()?
            .page_links(page)?
            .get(index)
            .ok_or_else(invalid)?
            .ordinal;
        let count = match self.mark_target(page)? {
            Some((s, p)) => self.sources[s].raw_pdf().pages()[p]
                .raw()
                .get::<Array<'_>>(b"Annots")
                .map_or(0, |a| {
                    a.filter_iter::<Dict<'_>>()
                        .filter(|d| {
                            d.get::<Name<'_>>(b"Subtype")
                                .is_some_and(|n| n.as_str() == "Link")
                        })
                        .count()
                }),
            None => 0,
        };
        let alive = |t: &Target| match t {
            Target::Page(id) => self.page_with_id(*id).is_some(),
            Target::Uri(_) => true,
        };
        let originals = (0..count).filter(|n| match links.changes.get(n) {
            None => true,
            Some(t) => t.as_ref().is_some_and(alive),
        });
        if let Some(n) = originals.clone().nth(ordinal) {
            links.changes.insert(n, target);
        } else {
            let offset = ordinal - originals.count();
            let n = links
                .added
                .iter()
                .enumerate()
                .filter(|(_, (_, t))| alive(t))
                .nth(offset)
                .ok_or_else(invalid)?
                .0;
            if let Some(t) = target {
                links.added[n].1 = t;
            } else {
                links.added.remove(n);
            }
        }
        self.commit_links(slot, links);
        Ok(())
    }

    pub(crate) fn write_links(
        &self,
        builder: &mut PdfBuilder,
        ids: impl Iterator<Item = (u32, u16)>,
        base: Option<&XRef>,
    ) -> Result<()> {
        if self.current.links.is_empty() {
            return Ok(());
        }
        let refs: BTreeMap<_, _> = self
            .current
            .pages
            .iter()
            .zip(ids)
            .map(|(p, (id, generation))| (p.slot_id, PdfVal::Ref(id, generation)))
            .collect();
        for (slot, links) in self.current.links.iter() {
            let Some(PdfVal::Ref(id, _)) = refs.get(slot) else {
                continue;
            };
            let page = builder.get_object(*id).ok_or_else(invalid)?;
            let items = match page.dict_get(b"Annots") {
                None | Some(PdfVal::Null) => Vec::new(),
                Some(v) => match resolve_pdf_val(builder, base, v, self.limits.max_depth)? {
                    Some((_, PdfVal::Array(a))) => a,
                    _ => return Err(invalid()),
                },
            };
            let mut out = Vec::new();
            let mut ordinal = 0;
            for item in items {
                if !links.changes.is_empty() {
                    if let Some((_, dict)) =
                        resolve_pdf_val(builder, base, &item, self.limits.max_depth)?
                    {
                        if matches!(dict.dict_get(b"Subtype"), Some(PdfVal::Name(name)) if name.as_slice() == b"Link")
                        {
                            let change = links.changes.get(&ordinal);
                            ordinal += 1;
                            if let Some(to) = change {
                                if let Some(t) = to {
                                    t.write(dict, &refs, builder, &mut out)?;
                                }
                                continue;
                            }
                        }
                    }
                }
                out.push(item);
            }
            if links.changes.keys().any(|&n| n >= ordinal) {
                return Err(invalid());
            }
            for &([x, y, u, v], ref t) in &links.added {
                let dict = PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Annot")),
                    (b"Subtype".to_vec(), PdfVal::name(b"Link")),
                    (b"Rect".to_vec(), PdfVal::rect(x, y, u, v)),
                    (b"Border".to_vec(), PdfVal::Array(vec![PdfVal::Int(0); 3])),
                ]);
                t.write(dict, &refs, builder, &mut out)?;
            }
            builder
                .get_object_mut(*id)
                .ok_or_else(invalid)?
                .dict_set(b"Annots", PdfVal::Array(out));
        }
        Ok(())
    }
}

impl Target {
    fn write(
        &self,
        mut dict: PdfVal,
        refs: &BTreeMap<u64, PdfVal>,
        builder: &mut PdfBuilder,
        out: &mut Vec<PdfVal>,
    ) -> Result<()> {
        dict.dict_remove(b"Dest");
        dict.dict_remove(b"A");
        dict.dict_remove(b"AA");
        match self {
            Self::Page(slot) => {
                let Some(page) = refs.get(slot) else {
                    return Ok(());
                };
                dict.dict_set(
                    b"Dest",
                    PdfVal::Array(vec![page.clone(), PdfVal::name(b"Fit")]),
                );
            }
            Self::Uri(uri) => {
                let uri = sanitize_external_url(uri).ok_or_else(invalid)?;
                dict.dict_set(
                    b"A",
                    PdfVal::Dict(vec![
                        (b"S".to_vec(), PdfVal::name(b"URI")),
                        (b"URI".to_vec(), PdfVal::Str(uri.into_bytes())),
                    ]),
                );
            }
        }
        out.push(PdfVal::obj_ref(builder.try_add_object(dict)?));
        Ok(())
    }
}
