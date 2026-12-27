// SPDX-License-Identifier: MPL-2.0
//! PDF structure elements, parent number tree and annotation object references.
use super::scan::Page;
use super::{get, invalid, level, name, string, Item};
use crate::{Document, Limits, PdfBuilder, PdfVal as V, Result};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Tree {
    pub tags: Vec<Item>,
    pub document: bool,
    pub broken: bool,
    pub mapped: HashSet<(usize, i64)>,
}

// The parent number tree maps a page's StructParents key to an array
// indexed by MCID. Number trees may be split into indirect Kids.
fn parent_entries<'a>(
    b: &'a PdfBuilder,
    root: &'a V,
    limits: Limits,
) -> Result<HashMap<i64, &'a [V]>> {
    let mut entries = HashMap::new();
    let mut visited = HashSet::new();
    let mut pending = Vec::new();
    if let Some(tree) = get(b, root, b"ParentTree") {
        pending.push(tree);
    }
    let mut remaining = limits.max_objects;
    while let Some(node) = pending.pop() {
        remaining = remaining.checked_sub(1).ok_or_else(invalid)?;
        if let Some(V::Array(kids)) = get(b, node, b"Kids") {
            for kid in kids {
                if let V::Ref(id, _) = kid {
                    if !visited.insert(*id) {
                        continue;
                    }
                    pending.push(b.get_object(*id).ok_or_else(invalid)?);
                } else {
                    pending.push(kid);
                }
                if pending.len() > remaining {
                    return Err(invalid());
                }
            }
        }
        if let Some(V::Array(nums)) = get(b, node, b"Nums") {
            for [key, value] in nums.as_chunks::<2>().0 {
                let value = match value {
                    V::Ref(id, _) => b.get_object(*id),
                    other => Some(other),
                };
                if let (Some(key), Some(V::Array(array))) = (key.as_i64(), value) {
                    entries.insert(key, array.as_slice());
                }
            }
        }
    }
    Ok(entries)
}

pub(super) fn read(b: &PdfBuilder, ids: &[u32], pages: &[Page], limits: Limits) -> Result<Tree> {
    let mut tree = Tree::default();
    let cat = b.get_object(b.catalog_id()).ok_or_else(invalid)?;
    let Some(root) = get(b, cat, b"StructTreeRoot") else {
        return Ok(tree);
    };
    let Some(first) = root.dict_get(b"K") else {
        return Ok(tree);
    };
    let parents = parent_entries(b, root, limits)?;
    let positions: HashMap<_, _> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    // Index marked content once. Walking all page runs per MCID would be quadratic.
    let mut content = HashMap::<(usize, i64), String>::new();
    for (page, data) in pages.iter().enumerate() {
        for run in &data.runs {
            if let Some(mcid) = run.mcid {
                let text = content.entry((page, mcid)).or_default();
                if text.len() < limits.max_string_bytes {
                    text.push_str(&run.text);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    let mut todo = vec![(first, None::<usize>, None::<usize>, 0)];
    let mut remaining = limits.max_objects;
    while let Some((value, parent, page, depth)) = todo.pop() {
        remaining = remaining.checked_sub(1).ok_or_else(invalid)?;
        if depth > limits.max_depth {
            return Err(invalid());
        }
        let id = value.as_ref_num();
        let obj = if let Some(id) = id {
            if !seen.insert(id) {
                tree.broken = true;
                continue;
            }
            b.get_object(id).ok_or_else(invalid)?
        } else {
            value
        };
        if let V::Array(items) = obj {
            if items.len() + todo.len() > remaining {
                return Err(invalid());
            }
            todo.extend(items.iter().rev().map(|v| (v, parent, page, depth + 1)));
            continue;
        }
        let page = obj
            .dict_get(b"Pg")
            .and_then(V::as_ref_num)
            .and_then(|p| positions.get(&p))
            .copied()
            .or(page);
        if let Some(mcid) = obj
            .as_i64()
            .or_else(|| obj.dict_get(b"MCID").and_then(V::as_i64))
        {
            if let (Some(index), Some(p)) = (parent, page) {
                let item = &mut tree.tags[index];
                if !tree.mapped.insert((p, mcid)) || mcid < 0 || !content.contains_key(&(p, mcid)) {
                    tree.broken = true;
                }
                let owner = b
                    .get_object(ids[p])
                    .and_then(|page| page.dict_get(b"StructParents"))
                    .and_then(V::as_i64)
                    .and_then(|key| parents.get(&key))
                    .and_then(|array| array.get(usize::try_from(mcid).ok()?))
                    .and_then(V::as_ref_num);
                if owner.is_none() || owner != item.id {
                    tree.broken = true;
                }
                item.page.get_or_insert(p);
                if item.text.is_empty() {
                    item.text = content.remove(&(p, mcid)).unwrap_or_default();
                }
            } else {
                tree.broken = true
            }
            continue;
        }
        if name(obj, b"Type") == "OBJR" {
            continue;
        }
        let role = name(obj, b"S");
        let mut current = parent;
        if role == "Document" {
            tree.document = true
        }
        if matches!(role, "P" | "Figure" | "H") || level(role).is_some() {
            current = Some(tree.tags.len());
            let text = string(obj, b"T")
                .or_else(|| string(obj, b"ActualText"))
                .unwrap_or_default();
            tree.tags.push(Item {
                id,
                page,
                role: role.into(),
                text,
                description: string(obj, b"Alt").unwrap_or_default(),
            });
        }
        if let Some(kids) = obj.dict_get(b"K") {
            todo.push((kids, current, page, depth + 1))
        } else if current.is_some() {
            tree.broken = true
        }
    }
    Ok(tree)
}

fn element(parent: u32, page: u32, role: &str, kid: V) -> V {
    let mut node = V::Dict(vec![]);
    node.dict_set(b"Type", V::name(b"StructElem"));
    node.dict_set(b"S", V::name(role.as_bytes()));
    node.dict_set(b"P", V::obj_ref(parent));
    node.dict_set(b"Pg", V::obj_ref(page));
    node.dict_set(b"K", kid);
    node
}

// Keep the number stream separate on a generated contents page. Only split
// where the decoded suffix really matches that stream and its run count.
fn number_suffix(b: &PdfBuilder, pid: u32, source: &[u8], page: &Page) -> Option<(usize, usize)> {
    let object = b.get_object(pid)?;
    let V::Array(targets) = object.dict_get(b"WathaeqTOC")? else {
        return None;
    };
    let V::Stream { data, .. } = get(b, object, b"WathaeqNumbers")? else {
        return None;
    };
    if data.is_empty() || targets.is_empty() || !data.starts_with(b"BT /WathaeqDigits ") {
        return None;
    }
    let at = source
        .trim_ascii_end()
        .strip_suffix(data.trim_ascii_end())?
        .len();
    let first = page.runs.partition_point(|r| r.span.start < at);
    (page.runs.len() - first == targets.len()).then_some((first, at))
}

/// Build both directions of the graph in the same pass. Annotation parent
/// keys and page parent keys share the same number space.
pub(super) fn tag(
    b: &mut PdfBuilder,
    doc: &Document,
    ids: &[u32],
    pages: &[Page],
) -> Result<Vec<Item>> {
    let root = b.try_alloc_id()?;
    let document = b.try_alloc_id()?;
    let mut children = vec![];
    let mut nums = vec![];
    let mut items = vec![];
    for (index, (&pid, page)) in ids.iter().zip(pages).enumerate() {
        let key = V::Int((nums.len() / 2) as i64);
        let mut parents = vec![];
        let mut code = Vec::new();
        let source = doc.raw_pdf().pages()[index]
            .page_stream()
            .unwrap_or_default();
        let suffix = number_suffix(b, pid, source, page);
        let mut split = None;
        let mut start = 0;
        for (mcid, run) in page.runs.iter().enumerate() {
            let id = b.try_add_object(element(document, pid, &run.role, V::Int(mcid as i64)))?;
            items.push(Item {
                id: Some(id),
                page: Some(index),
                role: run.role.clone(),
                text: run.text.clone(),
                description: String::new(),
            });
            children.push(V::obj_ref(id));
            parents.push(V::obj_ref(id));
            if let Some((first, at)) = suffix {
                if first == mcid && (start..=run.span.start).contains(&at) {
                    code.extend_from_slice(&source[start..at]);
                    split = Some((code.len(), mcid));
                    start = at;
                }
            }
            code.extend_from_slice(&source[start..run.span.start]);
            code.extend_from_slice(format!("\n/{} <</MCID {mcid}>> BDC\n", run.role).as_bytes());
            code.extend_from_slice(&source[run.span.clone()]);
            code.extend_from_slice(b"\nEMC\n");
            start = run.span.end;
        }
        if !parents.is_empty() {
            code.extend_from_slice(&source[start..]);
            if code.len() > doc.limits().max_stream_bytes {
                return Err(invalid());
            }
            let numbers = if let Some((offset, first)) = split {
                let reference = V::obj_ref(b.try_add_object(V::Stream {
                    dict: vec![],
                    data: code.split_off(offset),
                })?);
                Some((reference, first))
            } else {
                None
            };
            let content = V::obj_ref(b.try_add_object(V::Stream {
                dict: vec![],
                data: code,
            })?);
            let page = b.get_object_mut(pid).ok_or_else(invalid)?;
            if let Some((numbers, first)) = numbers {
                page.dict_set(b"WathaeqNumbers", numbers.clone());
                page.dict_set(b"WathaeqFirstNumberID", V::Int(first as i64));
                page.dict_set(b"Contents", V::Array(vec![content, numbers]));
            } else {
                page.dict_set(b"Contents", content);
            }
            page.dict_set(b"StructParents", key.clone());
            nums.extend([key, V::Array(parents)]);
        }
        let page = b.get_object(pid).ok_or_else(invalid)?;
        let Some(V::Array(annots)) = get(b, page, b"Annots") else {
            continue;
        };
        let annots: Vec<_> = annots.iter().filter_map(V::as_ref_num).collect();
        for annot in annots {
            let key = V::Int((nums.len() / 2) as i64);
            let a = b.get_object_mut(annot).ok_or_else(invalid)?;
            let role = match name(a, b"Subtype") {
                "Widget" => "Form",
                "Link" => "Link",
                "Popup" => continue,
                _ => "Annot",
            };
            a.dict_set(b"StructParent", key.clone());
            a.dict_set(b"P", V::obj_ref(pid));
            let mut obj = V::Dict(vec![]);
            obj.dict_set(b"Type", V::name(b"OBJR"));
            obj.dict_set(b"Obj", V::obj_ref(annot));
            let id = b.try_add_object(element(document, pid, role, obj))?;
            children.push(V::obj_ref(id));
            nums.extend([key, V::obj_ref(id)]);
        }
    }
    let mut body = V::Dict(vec![]);
    body.dict_set(b"Type", V::name(b"StructElem"));
    body.dict_set(b"S", V::name(b"Document"));
    body.dict_set(b"P", V::obj_ref(root));
    body.dict_set(b"K", V::Array(children));
    b.set_object(document, body);
    let mut top = V::Dict(vec![]);
    top.dict_set(b"Type", V::name(b"StructTreeRoot"));
    top.dict_set(b"K", V::obj_ref(document));
    top.dict_set(b"ParentTreeNextKey", V::Int((nums.len() / 2) as i64));
    let tree = b.try_add_object(V::Dict(vec![(b"Nums".to_vec(), V::Array(nums))]))?;
    top.dict_set(b"ParentTree", V::obj_ref(tree));
    b.set_object(root, top);
    b.get_object_mut(b.catalog_id())
        .ok_or_else(invalid)?
        .dict_set(b"StructTreeRoot", V::obj_ref(root));
    Ok(items)
}
