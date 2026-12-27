// SPDX-License-Identifier: MPL-2.0
//! Attachment edits share the comment revision, including the undo and recovery history.
use super::*;
use std::collections::HashSet;

#[derive(Clone)]
pub(super) struct File {
    name: String,
    bytes: Arc<[u8]>,
}
packed!(struct File { name, bytes });

impl std::fmt::Debug for File {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("File")
            .field("size", &self.bytes.len())
            .finish()
    }
}

fn invalid() -> Error {
    Error::InvalidPdf("attachment or file name tree cannot be changed safely".into())
}

impl File {
    pub(super) fn write(&self, builder: &mut PdfBuilder) -> Result<PdfVal> {
        let stream = builder.try_add_object(PdfVal::Stream {
            dict: vec![
                (b"Type".to_vec(), PdfVal::name(b"EmbeddedFile")),
                (
                    b"Params".to_vec(),
                    PdfVal::Dict(vec![(
                        b"Size".to_vec(),
                        PdfVal::Int(self.bytes.len() as i64),
                    )]),
                ),
            ],
            data: self.bytes.to_vec(),
        })?;
        let mut spec = PdfVal::Dict(vec![(b"Type".to_vec(), PdfVal::name(b"Filespec"))]);
        let mut ef = PdfVal::Dict(Vec::new());
        for key in [b"UF".as_slice(), b"F"] {
            spec.dict_set(key, PdfVal::text_str(&self.name));
            ef.dict_set(key, PdfVal::obj_ref(stream));
        }
        spec.dict_set(b"EF", ef);
        Ok(PdfVal::obj_ref(builder.try_add_object(spec)?))
    }
}

/// Flatten the name tree in binary key order. Keep original references to the file
/// specifications, so that even unrecognised metadata, filters and streams survive.
fn existing(doc: &Document) -> Result<BTreeMap<Vec<u8>, PdfVal>> {
    let xref = doc.raw_pdf().xref();
    let root = xref.get::<HDict<'_>>(xref.root_id()).ok_or_else(invalid)?;
    let mut entries = BTreeMap::new();
    if !root.contains_key(b"Names") {
        return Ok(entries);
    }
    let names = root.get::<HDict<'_>>(b"Names").ok_or_else(invalid)?;
    if !names.contains_key(b"EmbeddedFiles") {
        return Ok(entries);
    }
    let tree = names
        .get::<HDict<'_>>(b"EmbeddedFiles")
        .ok_or_else(invalid)?;
    let mut stack = vec![(tree, 0)];
    let mut visited = HashSet::new();
    let limits = doc.limits();
    let mut remaining = limits.max_objects;
    while let Some((node, depth)) = stack.pop() {
        if depth >= limits.max_depth {
            return Err(invalid());
        }
        if node.contains_key(b"Kids") {
            let kids = node.get::<HArray<'_>>(b"Kids").ok_or_else(invalid)?;
            for item in kids.raw_iter() {
                remaining = remaining.checked_sub(1).ok_or_else(invalid)?;
                let child = match item {
                    MaybeRef::Ref(r) => {
                        let id = ObjectIdentifier::from(r);
                        if !visited.insert(id) {
                            return Err(invalid());
                        }
                        xref.get::<HDict<'_>>(id).ok_or_else(invalid)?
                    }
                    MaybeRef::NotRef(HObject::Dict(d)) => d,
                    _ => return Err(invalid()),
                };
                stack.push((child, depth + 1));
            }
        }
        if !node.contains_key(b"Names") {
            if !node.contains_key(b"Kids") {
                return Err(invalid());
            }
            continue;
        }
        let pairs = node.get::<HArray<'_>>(b"Names").ok_or_else(invalid)?;
        let mut iter = pairs.raw_iter();
        while let Some(key) = iter.next() {
            let key = match key {
                MaybeRef::NotRef(HObject::String(s)) => s,
                MaybeRef::Ref(r) => xref.get::<HString<'_>>(r.into()).ok_or_else(invalid)?,
                _ => return Err(invalid()),
            };
            let spec = convert_maybe_ref_preserving(
                iter.next().ok_or_else(invalid)?,
                0,
                limits.max_depth,
            )?;
            if entries.len() >= limits.max_embedded_files
                || key.as_bytes().len() > limits.max_string_bytes
                || entries.insert(key.as_bytes().to_vec(), spec).is_some()
            {
                return Err(invalid());
            }
        }
    }
    if entries.len()
        != doc
            .embedded_files()
            .iter()
            .filter(|f| f.page.is_none())
            .count()
    {
        return Err(invalid());
    }
    Ok(entries)
}

pub(super) fn write_tree(
    doc: &Document,
    marks: &Marks,
    builder: &mut PdfBuilder,
    updates: &mut BTreeMap<u32, PdfVal>,
) -> Result<()> {
    let mut entries = existing(doc)?;
    for (key, change) in &marks.files {
        match change {
            Some(file) => {
                entries.insert(key.clone(), file.write(builder)?);
            }
            None => {
                entries.remove(key);
            }
        }
    }
    let xref = doc.raw_pdf().xref();
    let id = xref.root_id();
    let root = xref.get::<HDict<'_>>(id).ok_or_else(invalid)?;
    let depth = doc.limits().max_depth;
    let mut catalog = match updates.remove(&id.obj_number) {
        Some(changed) => changed,
        None => convert_dict_preserving_refs(&root, depth, &[])?,
    };
    let mut names = match root.get::<HDict<'_>>(b"Names") {
        Some(d) => convert_dict_preserving_refs(&d, depth, &[b"EmbeddedFiles"])?,
        None => PdfVal::Dict(Vec::new()),
    };
    if !entries.is_empty() {
        let pairs = entries
            .into_iter()
            .flat_map(|(key, val)| [PdfVal::Str(key), val])
            .collect();
        let tree = PdfVal::Dict(vec![(b"Names".to_vec(), PdfVal::Array(pairs))]);
        names.dict_set(
            b"EmbeddedFiles",
            PdfVal::obj_ref(builder.try_add_object(tree)?),
        );
    }
    catalog.dict_set(b"Names", names);
    updates.insert(id.obj_number, catalog);
    Ok(())
}

impl EditSession {
    /// Attach a file to the document or to a comment at the supplied page and PDF quad.
    /// A repeated name receives a distinct tree key without renaming the actual file.
    pub fn attach_file(
        &mut self,
        name: &str,
        bytes: Arc<[u8]>,
        at: Option<(usize, Quad)>,
    ) -> Result<()> {
        self.ensure_base_editable("attach a file")?;
        let doc = self.live_document()?;
        if name.is_empty()
            || bytes.len() > self.limits.max_stream_bytes
            || doc
                .raw_pdf()
                .data()
                .as_ref()
                .len()
                .saturating_add(bytes.len())
                >= self.limits.max_input_bytes
            || doc.has_more_embedded_files()
            || doc.embedded_files().len() >= self.limits.max_embedded_files
        {
            return Err(Error::BudgetExceeded("attachment limit exceeded".into()));
        }
        let file = File {
            name: crate::attached::named(name).name,
            bytes,
        };
        if let Some((index, quad)) = at {
            doc.page_info(index)?;
            if doc.raw_pdf().pages()[index]
                .raw()
                .get::<HArray<'_>>(b"Annots")
                .is_some_and(|a| a.raw_iter().count() >= self.limits.max_page_annotations)
            {
                return Err(invalid());
            }
            let mark = NewMark {
                kind: MarkKind::FileAttachment,
                quads: vec![quad],
                color: [255, 201, 65],
                text: file.name.clone(),
                author: String::new(),
                date: String::new(),
            };
            self.add_any(index, mark, None, None, None, None)?;
            Arc::make_mut(&mut self.current.marks)
                .added
                .last_mut()
                .ok_or_else(invalid)?
                .file = Some(file);
        } else {
            self.ensure_markable(0)?;
            let keys = existing(&doc)?;
            let key = (1..=keys.len() + 1)
                .find_map(|n| {
                    let text = if n == 1 {
                        file.name.clone()
                    } else {
                        format!("{} ({n})", file.name)
                    };
                    let PdfVal::Str(key) = PdfVal::text_str(&text) else {
                        return None;
                    };
                    (!keys.contains_key(&key)).then_some(key)
                })
                .ok_or_else(invalid)?;
            self.push_undo_checkpoint();
            Arc::make_mut(&mut self.current.marks)
                .files
                .insert(key, Some(file));
        }
        tracing::debug!(comment = at.is_some(), "attached file");
        Ok(())
    }

    /// Remove the entry at the given index of the live document's file list.
    pub fn remove_attachment(&mut self, index: usize) -> Result<()> {
        self.ensure_base_editable("remove an attachment")?;
        let doc = self.live_document()?;
        let file = doc.embedded_files().get(index).ok_or_else(invalid)?;
        if let Some(p) = file.page {
            let (source, page) = self.mark_target(p)?.ok_or_else(invalid)?;
            let ordinal = doc.embedded_files()[..index]
                .iter()
                .filter(|f| f.page == Some(p))
                .count();
            let original = self.form_source(source)?;
            let raw = original.raw_pdf().pages()[page].raw();
            let marks = &self.current.marks;
            let annots = raw.get::<HArray<'_>>(b"Annots");
            let old = annots
                .iter()
                .flat_map(HArray::raw_iter)
                .enumerate()
                .filter_map(|(i, item)| {
                    if marks
                        .changed
                        .get(&(source, page, i))
                        .is_some_and(|c| c.deleted)
                    {
                        return None;
                    }
                    let d = match item {
                        MaybeRef::Ref(r) => original.raw_pdf().xref().get::<HDict<'_>>(r.into())?,
                        MaybeRef::NotRef(HObject::Dict(d)) => d,
                        _ => return None,
                    };
                    (d.get::<HName<'_>>(b"Subtype")?.as_str() == "FileAttachment"
                        && d.get::<HDict<'_>>(b"FS").is_some())
                    .then_some((
                        MarkRef::Existing(i),
                        d.get::<i32>(b"F").unwrap_or(0) & (64 | 128) != 0,
                    ))
                });
            let new = marks
                .added
                .iter()
                .filter(|a| (a.source, a.page) == (source, page) && a.file.is_some())
                .map(|a| (MarkRef::New(a.id), false));
            let (mark, locked) = old.chain(new).nth(ordinal).ok_or_else(invalid)?;
            if locked {
                return Err(Error::InvalidPdf("that comment is locked".into()));
            }
            self.delete_unlocked_mark(MarkId { source, page, mark })?;
        } else {
            let key = file.tree_key.clone().ok_or_else(invalid)?;
            if !existing(&doc)?.contains_key(&key) {
                return Err(invalid());
            }
            self.ensure_markable(0)?;
            self.push_undo_checkpoint();
            Arc::make_mut(&mut self.current.marks)
                .files
                .insert(key, None);
        }
        tracing::debug!(comment = file.page.is_some(), "removed attachment");
        Ok(())
    }
}
