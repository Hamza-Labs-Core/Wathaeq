// SPDX-License-Identifier: MPL-2.0
//! Layers of copied pages. Whether a layer is on is written for the whole file, so a page that is
//! copied without that would show what its file hides.

use crate::error::Result;
use crate::overlay::resolve_val_from_builder_or_base;
use crate::writer::{PdfBuilder, PdfVal};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier};
use hayro_syntax::xref::XRef;
use std::collections::{BTreeMap, HashMap, HashSet};

/// When a layer follows its own settings, such as for printing, and which of them.
type Rule = (Vec<u8>, Vec<Vec<u8>>);

/// What a file says about one of its layers.
#[derive(Debug, Clone)]
pub(crate) struct Layer {
    pub(crate) on: bool,
    /// Its name is in the list that apps show.
    listed: bool,
    rules: Vec<Rule>,
}

fn numbers(dict: &Dict<'_>, key: &[u8]) -> Vec<ObjectIdentifier> {
    let list = dict.get::<Array<'_>>(key);
    let items = list.iter().flat_map(Array::raw_iter);
    items
        .filter_map(|item| item.as_obj_ref().map(ObjectIdentifier::from))
        .collect()
}

/// The numbers in a list and in the lists inside it.
fn nested(list: &Array<'_>, out: &mut HashSet<ObjectIdentifier>, depth: usize) {
    for item in list.raw_iter() {
        match item {
            MaybeRef::Ref(r) => {
                out.insert(r.into());
            }
            MaybeRef::NotRef(Object::Array(inner)) if depth < 32 => nested(&inner, out, depth + 1),
            MaybeRef::NotRef(_) => {}
        }
    }
}

/// The layers of a file.
pub(crate) fn read(xref: &XRef) -> HashMap<ObjectIdentifier, Layer> {
    let mut out = HashMap::new();
    let catalog = xref.get::<Dict<'_>>(xref.root_id());
    let Some(all) = catalog.and_then(|c| c.get::<Dict<'_>>(b"OCProperties")) else {
        return out;
    };
    let set = all.get::<Dict<'_>>(b"D").unwrap_or_default();
    let starts_off = set.get::<Name<'_>>(b"BaseState").as_deref() == Some(b"OFF".as_slice());
    let mut shown = HashSet::new();
    if let Some(order) = set.get::<Array<'_>>(b"Order") {
        nested(&order, &mut shown, 0);
    }
    let mut put = |id: ObjectIdentifier, on: bool| {
        let new = Layer {
            on,
            listed: shown.contains(&id),
            rules: Vec::new(),
        };
        out.entry(id).or_insert(new).on = on;
    };
    for id in numbers(&all, b"OCGs") {
        put(id, !starts_off);
    }
    for id in numbers(&set, b"ON") {
        put(id, true);
    }
    for id in numbers(&set, b"OFF") {
        put(id, false);
    }
    let rules = set.get::<Array<'_>>(b"AS");
    for rule in rules.iter().flat_map(|r| r.filter_iter::<Dict<'_>>()) {
        let Some(event) = rule.get::<Name<'_>>(b"Event") else {
            continue;
        };
        let kinds = rule.get::<Array<'_>>(b"Category");
        let kinds: Vec<Vec<u8>> = kinds
            .iter()
            .flat_map(|k| k.filter_iter::<Name<'_>>())
            .map(|kind| kind.to_vec())
            .collect();
        if !rule.contains_key(b"OCGs") {
            for layer in out.values_mut() {
                layer.rules.push((event.to_vec(), kinds.clone()));
            }
            continue;
        }
        for id in numbers(&rule, b"OCGs") {
            if let Some(layer) = out.get_mut(&id) {
                layer.rules.push((event.to_vec(), kinds.clone()));
            }
        }
    }
    out
}

/// Write down for the new file what is known about the layers that came along with pages.
pub(crate) fn keep(
    builder: &mut PdfBuilder,
    catalog: &mut PdfVal,
    base_xref: Option<&XRef>,
    max_depth: usize,
) -> Result<()> {
    if builder.layers().is_empty() {
        return Ok(());
    }
    let resolved = |val: Option<&PdfVal>| -> Result<Option<PdfVal>> {
        match val {
            Some(val) => resolve_val_from_builder_or_base(builder, base_xref, val, max_depth),
            None => Ok(None),
        }
    };
    let dict = |val: Option<&PdfVal>| -> Result<PdfVal> {
        let found = resolved(val)?.filter(|v| matches!(v, PdfVal::Dict(_)));
        Ok(found.unwrap_or_else(|| PdfVal::Dict(Vec::new())))
    };
    let list = |val: Option<&PdfVal>| -> Result<Vec<PdfVal>> {
        Ok(match resolved(val)? {
            Some(PdfVal::Array(items)) => items,
            _ => Vec::new(),
        })
    };
    let mut all = dict(catalog.dict_get(b"OCProperties"))?;
    let mut set = dict(all.dict_get(b"D"))?;
    let mut layers = list(all.dict_get(b"OCGs"))?;
    let known: HashSet<u32> = layers
        .iter()
        .filter_map(|layer| match layer {
            PdfVal::Ref(id, _) => Some(*id),
            _ => None,
        })
        .collect();
    let mut on = list(set.dict_get(b"ON"))?;
    let mut off = list(set.dict_get(b"OFF"))?;
    let mut order = list(set.dict_get(b"Order"))?;
    let mut rules = list(set.dict_get(b"AS"))?;

    let mut by_rule: BTreeMap<&Rule, Vec<PdfVal>> = BTreeMap::new();
    let mut any = false;
    for (id, layer) in builder
        .layers()
        .iter()
        .filter(|(id, _)| !known.contains(*id))
    {
        any = true;
        let number = PdfVal::obj_ref(*id);
        layers.push(number.clone());
        if layer.listed {
            order.push(number.clone());
        }
        for rule in &layer.rules {
            by_rule.entry(rule).or_default().push(number.clone());
        }
        if layer.on {
            on.push(number);
        } else {
            off.push(number);
        }
    }
    if !any {
        return Ok(());
    }
    for ((event, kinds), layers) in by_rule {
        let kinds = kinds.iter().map(|kind| PdfVal::name(kind)).collect();
        rules.push(PdfVal::Dict(vec![
            (b"Event".to_vec(), PdfVal::name(event)),
            (b"OCGs".to_vec(), PdfVal::Array(layers)),
            (b"Category".to_vec(), PdfVal::Array(kinds)),
        ]));
    }
    for (key, items) in [
        (b"ON".as_slice(), on),
        (b"OFF", off),
        (b"Order", order),
        (b"AS", rules),
    ] {
        if !items.is_empty() {
            set.dict_set(key, PdfVal::Array(items));
        }
    }
    all.dict_set(b"OCGs", PdfVal::Array(layers));
    all.dict_set(b"D", set);
    catalog.dict_set(b"OCProperties", all);
    Ok(())
}

/// The purpose for which a page is being drawn. Viewer overrides apply only to View.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerIntent {
    View,
    Print,
    Export,
}

/// A layer in catalog order. Names need not be unique.
#[derive(Clone, PartialEq, Eq)]
pub struct LayerInfo {
    pub name: String,
    pub visible: bool,
    pub locked: bool,
}

struct Group {
    id: ObjectIdentifier,
    initial: bool,
    info: LayerInfo,
}

fn groups(doc: &crate::Document, intent: LayerIntent) -> Vec<Group> {
    use hayro_syntax::object::String as PdfString;
    let xref = doc.raw_pdf().xref();
    let Some(all) = xref
        .get::<Dict<'_>>(xref.root_id())
        .and_then(|c| c.get::<Dict<'_>>(b"OCProperties"))
    else {
        return Vec::new();
    };
    let set = all.get::<Dict<'_>>(b"D").unwrap_or_default();
    let base = set.get::<Name<'_>>(b"BaseState").as_deref() != Some(b"OFF".as_slice());
    let ids = |key: &[u8]| numbers(&set, key).into_iter().collect::<HashSet<_>>();
    let (on, off, locked) = (ids(b"ON"), ids(b"OFF"), ids(b"Locked"));
    let (event, state): (&[u8], &[u8]) = match intent {
        LayerIntent::View => (b"View", b"ViewState"),
        LayerIntent::Print => (b"Print", b"PrintState"),
        LayerIntent::Export => (b"Export", b"ExportState"),
    };
    let mut applied = HashSet::new();
    let mut every = false;
    let rules = set.get::<Array<'_>>(b"AS");
    for rule in rules.iter().flat_map(|a| a.filter_iter::<Dict<'_>>()) {
        if rule.get::<Name<'_>>(b"Event").as_deref() != Some(event)
            || !rule
                .get::<Array<'_>>(b"Category")
                .is_some_and(|a| a.filter_iter::<Name<'_>>().any(|n| n.as_ref() == event))
        {
            continue;
        }
        if !rule.contains_key(b"OCGs") {
            every = true;
            break;
        }
        applied.extend(numbers(&rule, b"OCGs"));
    }
    let mut seen = HashSet::new();
    numbers(&all, b"OCGs")
        .into_iter()
        .filter(|id| seen.insert(*id))
        .filter_map(|id| {
            let group = xref.get::<Dict<'_>>(id)?;
            let initial = (base || on.contains(&id)) && !off.contains(&id);
            // An explicit application list scopes the usage dictionaries. In its absence,
            // honour standalone usage hints, keeping explicit print settings from /D.
            let use_hint = every
                || applied.contains(&id)
                || rules.is_none()
                    && (intent != LayerIntent::Print
                        || !on.contains(&id) && !off.contains(&id) && base);
            let usage = group
                .get::<Dict<'_>>(b"Usage")
                .and_then(|u| u.get::<Dict<'_>>(event))
                .and_then(|d| d.get::<Name<'_>>(state));
            let visible = match usage.as_deref().filter(|_| use_hint) {
                Some(b"ON") => true,
                Some(b"OFF") => false,
                _ => initial,
            };
            let name = group
                .get::<PdfString<'_>>(b"Name")
                .map(|s| {
                    crate::security::decode_pdf_string_bounded(
                        s.as_bytes(),
                        doc.limits().max_string_bytes.min(1024),
                    )
                })
                .unwrap_or_default();
            Some(Group {
                id,
                initial,
                info: LayerInfo {
                    name,
                    visible,
                    locked: locked.contains(&id),
                },
            })
        })
        .collect()
}

pub(crate) fn print_states(
    doc: &crate::Document,
) -> impl Iterator<Item = (ObjectIdentifier, bool)> {
    groups(doc, LayerIntent::Print)
        .into_iter()
        .map(|g| (g.id, g.info.visible))
}

impl crate::Document {
    pub fn layers(&self) -> Vec<LayerInfo> {
        groups(self, LayerIntent::View)
            .into_iter()
            .map(|g| g.info)
            .collect()
    }

    /// Hayro reads the default configuration at the start of every page. Give it an
    /// in-memory revision with just that configuration changed. The original document,
    /// edit stack, print job and exports never see the viewer's overrides.
    pub fn layer_snapshot(
        &self,
        intent: LayerIntent,
        overrides: &[(usize, bool)],
    ) -> Result<Option<Self>> {
        let mut layers = groups(self, intent);
        if intent == LayerIntent::View {
            for &(i, visible) in overrides {
                if let Some(g) = layers.get_mut(i).filter(|g| !g.info.locked) {
                    g.info.visible = visible;
                }
            }
        }
        if layers.iter().all(|g| g.initial == g.info.visible) {
            return Ok(None);
        }
        tracing::debug!(?intent, count = layers.len(), "prepared layer rendering");
        if self.security_report().encryption.encrypted || !crate::marks::appendable(self) {
            // Rebuild only in memory. Object numbers can change, catalog order cannot.
            let edit = crate::EditSession::try_from_document(
                std::sync::Arc::new(self.without_caches()),
                Vec::new(),
            )?;
            let bytes = edit.save_open(crate::SaveOptions {
                mode: crate::SaveMode::Compact,
                allow_decrypt: true,
            })?;
            let rebuilt = Self::open(bytes, self.limits())?;
            let mapped = groups(&rebuilt, intent);
            if mapped.len() != layers.len() {
                return Err(crate::Error::InvalidPdf("layer order changed".into()));
            }
            for (group, new) in layers.iter_mut().zip(mapped) {
                group.id = new.id;
            }
            return snapshot(&rebuilt, layers).map(Some);
        }
        snapshot(self, layers).map(Some)
    }
}

fn snapshot(doc: &crate::Document, layers: Vec<Group>) -> Result<crate::Document> {
    let hidden = layers
        .into_iter()
        .filter(|g| !g.info.visible)
        .map(|g| g.id)
        .collect();
    let bytes = crate::redact::paper::layer_state(doc, doc.raw_pdf().data().as_ref(), hidden)
        .map_err(|_| crate::Error::InvalidPdf("cannot set layer visibility".into()))?;
    crate::Document::open(bytes, doc.limits())
}
