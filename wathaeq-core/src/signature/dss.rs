// SPDX-License-Identifier: MPL-2.0
//! Decode each physical stream at most once, including superseded evidence.
use super::{
    budget,
    diff::Snapshot,
    history::{Entry, Index},
    invalid,
    locks::{array, named},
    sha256, DssEvidence,
};
use crate::{
    preflight::decode_raw_bytes_bounded, security::BaseXrefInfo, Limits, PdfVal as V, Result,
};
use hayro_syntax::{
    object::Dict,
    reader::{Reader, ReaderExt},
};
use std::collections::{HashMap, HashSet};

const MAX_EVIDENCE: usize = 32 * 1024 * 1024;
const MAX_ITEM: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct EvidenceSet {
    pub objects: HashSet<u32>,
    pub hashes: HashSet<(usize, [u8; 32])>,
}

pub(super) struct Streams<'a> {
    bytes: &'a [u8],
    limits: Limits,
    remaining: usize,
    retained: usize,
    cache: HashMap<usize, ([u8; 32], Vec<u8>)>,
}

impl<'a> Streams<'a> {
    pub fn new(bytes: &'a [u8], limits: Limits, index: &Index) -> Self {
        Self {
            bytes,
            limits,
            remaining: index.remaining,
            retained: MAX_EVIDENCE,
            cache: HashMap::new(),
        }
    }

    fn decode(
        bytes: &[u8],
        mut limits: Limits,
        remaining: &mut usize,
        entry: &Entry,
        keep: bool,
    ) -> Result<Option<Vec<u8>>> {
        let body = entry
            .stream
            .clone()
            .ok_or_else(|| invalid("DSS requires stream references"))?;
        let dict = Reader::new(&bytes[entry.token.clone()])
            .read_without_context::<Dict<'_>>()
            .ok_or_else(|| invalid("invalid stream dictionary"))?;
        if keep {
            if dict.contains_key(b"F")
                || dict.contains_key(b"DecodeParms")
                || (dict.contains_key(b"Filter") && !named(&entry.value, b"Filter", b"FlateDecode"))
            {
                return Err(invalid("unsupported DSS stream encoding"));
            }
            limits.max_stream_bytes = limits.max_stream_bytes.min(MAX_ITEM);
        }
        let (out, used) =
            decode_raw_bytes_bounded(&bytes[body], &dict, limits, *remaining, None, keep, None)
                .map_err(|_| budget("cannot safely decode historical stream"))?;
        *remaining = remaining
            .checked_sub(used)
            .ok_or_else(|| budget("stream budget"))?;
        Ok(out)
    }

    // Account for page contents, appearances and other streams before any
    // cryptographic decisions. The history pass already charged ObjStm and xrefs.
    pub fn finish(&mut self, index: &Index, info: &BaseXrefInfo) -> Result<()> {
        let xrefs: HashSet<_> = info.revisions.iter().map(|r| r.offset).collect();
        for (&(off, _), entry) in &index.objects {
            if entry.stream.is_some()
                && !xrefs.contains(&off)
                && !named(&entry.value, b"Type", b"ObjStm")
                && !self.cache.contains_key(&entry.token.start)
            {
                Self::decode(self.bytes, self.limits, &mut self.remaining, entry, false)?;
            }
        }
        Ok(())
    }

    #[tracing::instrument(name="dss.inspect",skip_all,fields(revision=revision, outcome=tracing::field::Empty))]
    pub fn inspect(
        &mut self,
        revision: usize,
        snap: &Snapshot<'_>,
        history: &mut Vec<(usize, DssEvidence)>,
    ) -> Result<EvidenceSet> {
        let mut set = EvidenceSet::default();
        let Some(root) = snap.catalog().dict_get(b"DSS") else {
            tracing::Span::current().record("outcome", "absent");
            return Ok(set);
        };
        let dict = snap.resolve(root)?;
        let mut evidence = DssEvidence::default();
        if let Some(id) = root.as_ref_num() {
            set.objects.insert(id);
        }
        let entries = dict
            .dict_entries()
            .ok_or_else(|| invalid("expected DSS dictionary"))?;
        if entries.iter().any(|(key, _)| {
            !matches!(
                key.as_slice(),
                b"Type" | b"Certs" | b"OCSPs" | b"CRLs" | b"VRI"
            )
        }) {
            return Err(invalid("unknown DSS entry"));
        }
        // VRI is an optional lookup hint and never an independent trust input.
        for (class, (key, out)) in [
            (b"Certs".as_slice(), &mut evidence.certs),
            (b"OCSPs", &mut evidence.ocsps),
            (b"CRLs", &mut evidence.crls),
        ]
        .into_iter()
        .enumerate()
        {
            let Some(items) = dict.dict_get(key) else {
                continue;
            };
            if let Some(id) = items.as_ref_num() {
                set.objects.insert(id);
            }
            let refs = array(Some(snap.resolve(items)?))?;
            if refs.len() > self.limits.max_objects.min(4096) {
                return Err(budget("DSS reference limit"));
            }
            for item in refs {
                let id = item
                    .as_ref_num()
                    .ok_or_else(|| invalid("indirect DSS stream required"))?;
                let stream = snap.entry(id)?;
                set.objects.insert(id);
                let pos = stream.token.start;
                if stream.stream.is_none() {
                    return Err(invalid("expected DSS stream"));
                }
                if let std::collections::hash_map::Entry::Vacant(slot) = self.cache.entry(pos) {
                    let data =
                        Self::decode(self.bytes, self.limits, &mut self.remaining, stream, true)?
                            .filter(|v| !v.is_empty())
                            .ok_or_else(|| invalid("empty DSS stream"))?;
                    self.retained = self
                        .retained
                        .checked_sub(data.len())
                        .ok_or_else(|| budget("DSS cache limit"))?;
                    slot.insert((sha256(&data), data));
                }
                let (digest, data) = &self.cache[&pos];
                if set.hashes.insert((class, *digest)) {
                    self.retained = self
                        .retained
                        .checked_sub(data.len())
                        .ok_or_else(|| budget("DSS history limit"))?;
                    out.push(data.clone());
                }
            }
        }
        history.push((revision, evidence));
        tracing::Span::current().record("outcome", "parsed");
        Ok(set)
    }
}
