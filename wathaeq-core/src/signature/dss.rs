// SPDX-License-Identifier: MPL-2.0
//! Decode each physical stream at most once, including superseded evidence.
use super::{
    budget,
    diff::Snapshot,
    history::{Entry, Index},
    invalid,
    locks::{array, named},
    sha256, DssEvidence, VriEvidence,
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
    // A container can be extended only in its original role. Track stream
    // identities separately from the deduplicated bytes shown to the caller.
    pub containers: HashMap<u32, String>,
    pub streams: HashSet<u32>,
    links: HashMap<String, Vec<u32>>,
    entries: HashMap<String, Option<[u8; 32]>>,
}

impl EvidenceSet {
    fn container(&mut self, value: &V, role: &str) -> Result<()> {
        if value
            .as_ref_num()
            .is_some_and(|id| self.containers.insert(id, role.to_owned()).is_some())
        {
            return Err(invalid("shared DSS container"));
        }
        Ok(())
    }

    pub fn retains(&self, old: &Self) -> bool {
        old.links
            .iter()
            .all(|(role, ids)| self.links.get(role).is_some_and(|new| new.starts_with(ids)))
            && old.entries.iter().all(|(key, date)| {
                self.entries
                    .get(key)
                    .is_some_and(|new| date.is_none() || date == new)
            })
    }
}

pub(super) struct Streams<'a> {
    bytes: &'a [u8],
    limits: Limits,
    remaining: usize,
    retained: usize,
    items: usize,
    cache: HashMap<usize, ([u8; 32], Vec<u8>)>,
}

impl<'a> Streams<'a> {
    pub fn new(bytes: &'a [u8], limits: Limits, index: &Index) -> Self {
        Self {
            bytes,
            limits,
            remaining: index.remaining,
            retained: MAX_EVIDENCE,
            items: limits.max_objects.min(4096),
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

    fn charge_items(&mut self, count: usize) -> Result<()> {
        self.items = self
            .items
            .checked_sub(count)
            .ok_or_else(|| budget("DSS reference limit"))?;
        Ok(())
    }

    fn stream(&mut self, entry: &Entry) -> Result<&([u8; 32], Vec<u8>)> {
        let pos = entry.token.start;
        if entry.stream.is_none() {
            return Err(invalid("expected DSS stream"));
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = self.cache.entry(pos) {
            let data = Self::decode(self.bytes, self.limits, &mut self.remaining, entry, true)?
                .filter(|v| !v.is_empty())
                .ok_or_else(|| invalid("empty DSS stream"))?;
            self.retained = self
                .retained
                .checked_sub(data.len())
                .ok_or_else(|| budget("DSS cache limit"))?;
            slot.insert((sha256(&data), data));
        }
        Ok(&self.cache[&pos])
    }

    fn collect<'s>(
        &mut self,
        snap: &Snapshot<'s>,
        set: &mut EvidenceSet,
        role: &str,
        items: &'s V,
        out: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        set.container(items, role)?;
        let refs = array(Some(snap.resolve(items)?))?;
        self.charge_items(refs.len())?;
        let mut seen = HashSet::new();
        let links = set.links.entry(role.to_owned()).or_default();
        for item in refs {
            let id = item
                .as_ref_num()
                .ok_or_else(|| invalid("indirect DSS stream required"))?;
            let entry = snap.entry(id)?;
            set.streams.insert(id);
            links.push(id);
            let (digest, data) = self.stream(entry)?;
            if seen.insert(*digest) {
                let len = data.len();
                self.retained = self
                    .retained
                    .checked_sub(len)
                    .ok_or_else(|| budget("DSS history limit"))?;
                out.push(self.cache[&entry.token.start].1.clone());
            }
        }
        Ok(())
    }

    fn vri<'s>(
        &mut self,
        snap: &Snapshot<'s>,
        set: &mut EvidenceSet,
        value: &'s V,
        evidence: &mut DssEvidence,
    ) -> Result<()> {
        set.container(value, "VRI")?;
        let entries = snap
            .resolve(value)?
            .dict_entries()
            .ok_or_else(|| invalid("expected VRI dictionary"))?;
        self.charge_items(entries.len())?;
        for (key, value) in entries {
            if key.len() != 40
                || !key
                    .iter()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
            {
                return Err(invalid("invalid VRI key"));
            }
            let key = std::str::from_utf8(key).map_err(|_| invalid("invalid VRI key"))?;
            set.container(value, key)?;
            let dict = snap.resolve(value)?;
            let mut hint = VriEvidence::default();
            for (name, item) in dict
                .dict_entries()
                .ok_or_else(|| invalid("expected VRI entry"))?
            {
                match name.as_slice() {
                    b"Type" if named(dict, b"Type", b"VRI") => {}
                    b"Cert" => {
                        self.collect(snap, set, &format!("{key}/Cert"), item, &mut hint.certs)?
                    }
                    b"OCSP" => {
                        self.collect(snap, set, &format!("{key}/OCSP"), item, &mut hint.ocsps)?
                    }
                    b"CRL" => {
                        self.collect(snap, set, &format!("{key}/CRL"), item, &mut hint.crls)?
                    }
                    b"TU" => {
                        self.charge_items(1)?;
                        let V::Str(date) = item else {
                            return Err(invalid("expected VRI date string"));
                        };
                        if date.len() > self.limits.max_string_bytes {
                            return Err(budget("VRI date limit"));
                        }
                        self.retained = self
                            .retained
                            .checked_sub(date.len())
                            .ok_or_else(|| budget("DSS history limit"))?;
                        hint.tu = Some(date.clone());
                    }
                    b"TS" => {
                        self.charge_items(1)?;
                        let id = item
                            .as_ref_num()
                            .ok_or_else(|| invalid("expected timestamp stream"))?;
                        set.streams.insert(id);
                        set.links.insert(format!("{key}/TS"), vec![id]);
                        let entry = snap.entry(id)?;
                        let len = self.stream(entry)?.1.len();
                        self.retained = self
                            .retained
                            .checked_sub(len)
                            .ok_or_else(|| budget("DSS history limit"))?;
                        hint.ts = Some(self.cache[&entry.token.start].1.clone());
                    }
                    _ => return Err(invalid("unknown VRI entry")),
                }
            }
            set.entries
                .insert(key.into(), hint.tu.as_deref().map(sha256));
            evidence.vri.insert(key.into(), hint.into());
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
        set.container(root, "DSS")?;
        for (key, item) in dict
            .dict_entries()
            .ok_or_else(|| invalid("expected DSS dictionary"))?
        {
            match key.as_slice() {
                b"Type" if named(dict, b"Type", b"DSS") => {}
                b"Certs" => self.collect(snap, &mut set, "Certs", item, &mut evidence.certs)?,
                b"OCSPs" => self.collect(snap, &mut set, "OCSPs", item, &mut evidence.ocsps)?,
                b"CRLs" => self.collect(snap, &mut set, "CRLs", item, &mut evidence.crls)?,
                b"VRI" => self.vri(snap, &mut set, item, &mut evidence)?,
                _ => return Err(invalid("unknown DSS entry")),
            }
        }
        history.push((revision, evidence));
        tracing::Span::current().record("outcome", "parsed");
        Ok(set)
    }
}

// SHA-1 is used exclusively for the PDF VRI lookup convention. A matching
// key conveys no authenticity and never changes a verification status.
pub(super) fn vri_key(der: &[u8]) -> String {
    let mut state = [
        0x67452301_u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    let (blocks, tail) = der.as_chunks::<64>();
    let mut padding = [0; 128];
    let len = if tail.len() < 56 { 64 } else { 128 };
    padding[..tail.len()].copy_from_slice(tail);
    padding[tail.len()] = 0x80;
    padding[len - 8..len].copy_from_slice(&(der.len() as u64).wrapping_mul(8).to_be_bytes());
    for block in blocks.iter().chain(padding[..len].as_chunks::<64>().0) {
        let mut w = [0u32; 80];
        for (word, chunk) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in w.into_iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            [a, b, c, d, e] = [next, a, b.rotate_left(30), c, d];
        }
        for (word, add) in state.iter_mut().zip([a, b, c, d, e]) {
            *word = word.wrapping_add(add);
        }
    }
    let [a, b, c, d, e] = state;
    format!("{a:08X}{b:08X}{c:08X}{d:08X}{e:08X}")
}

#[cfg(test)]
mod tests {
    use super::vri_key;

    #[test]
    fn vri_sha1_padding_boundaries() {
        assert_eq!(vri_key(b"abc"), "A9993E364706816ABA3E25717850C26C9CD0D89D");
        assert_eq!(
            vri_key(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983E441C3BD26EBAAE4AA1F95129E5E54670F1"
        );
        assert_eq!(
            vri_key(&[b'a'; 64]),
            "0098BA824B5C16427BD7A1122A5A442A25EC644D"
        );
    }
}
