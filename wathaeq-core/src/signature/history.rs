// SPDX-License-Identifier: MPL-2.0
//! Validate the physical file oldest first, independently of the viewer's
//! newest-wins object map. Never search binary stream data for revision markers.
use super::{budget, invalid};
use crate::{
    preflight::decode_raw_bytes_bounded,
    security::{
        signature_contents, strict_dictionary_numbers, visit_dict_tokens, BaseXrefInfo,
        XrefRevision, XrefRow,
    },
    writer::{convert_bounded, MaterializationBudget},
    Limits, PdfVal, Result,
};
use hayro_syntax::{
    object::{Dict, MaybeRef, Name, Object, ObjectIdentifier, String as PdfString},
    reader::{Reader, ReaderExt},
};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Default)]
pub(super) struct History {
    // Hayro indexes live rows by (number, generation), retaining old generations even after free.
    pub indexed: HashSet<(u32, u16)>,
    pub compressed: HashSet<u32>,
    pub signatures: HashMap<usize, Range<usize>>,
    // A signature may include trailing whitespace after its own EOF, but
    // never a byte of the next revision.
    pub ends: HashMap<usize, std::ops::RangeInclusive<usize>>,
    pub first_allocation: HashMap<u32, usize>,
}

// Verification stores one representation per physical definition. Incremental
// preparation keeps using the lighter history without materializing this index.
#[derive(Default)]
pub(super) struct Index {
    pub objects: HashMap<(usize, u32), Entry>,
    pub remaining: usize,
}

pub(super) struct Entry {
    pub value: PdfVal,
    pub token: Range<usize>,
    pub stream: Option<Range<usize>>,
}

struct Scan<'a> {
    materialization: MaterializationBudget,
    remaining: usize,
    references: References,
    index: Option<&'a mut Index>,
}

type Rows = HashMap<u32, XrefRow>;

// Key physical objects by file offset and member number (zero for an
// uncompressed object). This keeps superseded members out of later revisions.
type References = HashMap<(usize, u32), Vec<ObjectIdentifier>>;

fn validate_reachable(
    rows: &Rows,
    references: &References,
    trailer: &[ObjectIdentifier],
) -> Result<()> {
    let mut seen = HashSet::new();
    let mut pending = vec![trailer];
    while let Some(edges) = pending.pop() {
        for id in edges {
            let number = id.obj_number;
            let row = rows
                .get(&number)
                .ok_or_else(|| invalid("missing referenced object"))?;
            if matches!(row, XrefRow::Free(_)) || i32::from(row.generation()) != id.gen_number {
                return Err(invalid("stale or freed PDF reference"));
            }
            // Check every edge, even a second reference with a different generation.
            if !seen.insert(number) {
                continue;
            }
            let key = match *row {
                XrefRow::InUse { offset, .. } => (offset, 0),
                XrefRow::Compressed { stream, .. } => {
                    // The member index and container generation are checked by verify.
                    let offset = rows
                        .get(&stream)
                        .and_then(|row| row.offset())
                        .ok_or_else(|| invalid("missing object stream"))?;
                    if seen.insert(stream) {
                        if let Some(edges) = references.get(&(offset, 0)) {
                            pending.push(edges);
                        }
                    }
                    (offset, number)
                }
                XrefRow::Free(_) => return Err(invalid("freed object")),
            };
            if let Some(edges) = references.get(&key) {
                pending.push(edges);
            }
        }
    }
    Ok(())
}

fn valid_transition(old: Option<XrefRow>, new: XrefRow, initial: bool) -> bool {
    match (old, new) {
        (None, XrefRow::Free(g)) => matches!(g, 0 | u16::MAX),
        // The initial snapshot can already have live, nonzero generations.
        (None, live) => initial || live.generation() == 0,
        (Some(XrefRow::Free(g)), XrefRow::Free(next)) => next == g,
        (Some(XrefRow::Free(g)), live) => g != u16::MAX && live.generation() == g,
        (Some(live), XrefRow::Free(next)) => next == live.generation().saturating_add(1),
        (Some(live), updated) => updated.generation() == live.generation(),
    }
}

fn unsigned(r: &mut Reader<'_>) -> Result<usize> {
    let start = r.offset();
    r.forward_while(|b| b.is_ascii_digit());
    std::str::from_utf8(&r.data[start..r.offset()])
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("expected unsigned PDF integer"))
}

fn tag(r: &mut Reader<'_>, token: &[u8]) -> Result<()> {
    r.forward_tag(token)
        .ok_or_else(|| invalid("unexpected PDF revision structure"))
}

fn check_value(
    value: &MaybeRef<Object<'_>>,
    size: u32,
    depth: usize,
    top: bool,
    refs: &mut Vec<ObjectIdentifier>,
    materialization: &mut MaterializationBudget,
) -> Result<()> {
    if depth == 0 {
        return Err(budget("historical object too deep"));
    }
    match value {
        MaybeRef::Ref(id) => {
            if id.obj_number >= size {
                return Err(invalid("reference outside Size"));
            }
            materialization.reserve_slot(refs)?;
            refs.push(ObjectIdentifier::new(id.obj_number, id.gen_number));
        }
        MaybeRef::NotRef(Object::Array(arr)) => {
            // The lenient array iterator stops silently at an unreadable item.
            let mut items = Reader::new(arr.data());
            items.skip_white_spaces_and_comments();
            while !items.at_end() {
                let item = items
                    .read_without_context::<MaybeRef<Object<'_>>>()
                    .ok_or_else(|| invalid("invalid historical array item"))?;
                check_value(&item, size, depth - 1, false, refs, materialization)?;
                items.skip_white_spaces_and_comments();
            }
        }
        MaybeRef::NotRef(Object::Dict(dict)) => {
            // Hayro may coalesce keys even before entries() is called. Inspect
            // decoded names in the original bytes, including ObjStm members.
            let mut keys = HashSet::new();
            // Bound the validation pass too, before it can build a large
            // temporary key set ahead of the owned value conversion.
            let mut charge = Ok(());
            let valid = visit_dict_tokens(dict.data(), |key, _| {
                charge = materialization
                    .charge(key.len().saturating_add(std::mem::size_of::<Vec<u8>>()));
                charge.as_ref().ok()?;
                keys.insert(key.to_vec()).then_some(())
            });
            charge?;
            valid.ok_or_else(|| invalid("duplicate or malformed dictionary key"))?;
            if !top && is_signature(dict) {
                return Err(invalid("signature must be an uncompressed indirect object"));
            }
            for key in keys {
                let item = dict
                    .get_raw::<Object<'_>>(key)
                    .ok_or_else(|| invalid("invalid historical dictionary value"))?;
                check_value(&item, size, depth - 1, false, refs, materialization)?;
            }
        }
        MaybeRef::NotRef(Object::Number(num)) if !num.as_f64().is_finite() => {
            return Err(invalid("non-finite historical number"));
        }
        _ => {}
    }
    Ok(())
}

fn is_signature(dict: &Dict<'_>) -> bool {
    dict.contains_key(b"ByteRange")
        || dict
            .get::<Name<'_>>(b"Type")
            .is_some_and(|n| matches!(n.as_ref(), b"Sig" | b"DocTimeStamp"))
}

fn stream_body(
    r: &mut Reader<'_>,
    dict: &Dict<'_>,
    bytes: &[u8],
    rows: &Rows,
) -> Result<Range<usize>> {
    tag(r, b"stream")?;
    r.forward_while(|b| matches!(b, b' ' | b'\t'));
    r.read_eol().ok_or_else(|| invalid("missing stream EOL"))?;
    let len = if let Some(id) = dict.get_ref(b"Length") {
        let Some(&XrefRow::InUse { offset, generation }) = rows.get(&id.obj_number) else {
            return Err(invalid("unresolved stream length"));
        };
        let mut length = Reader::new(&bytes[offset..bytes.len().min(offset + 128)]);
        if i32::from(generation) != id.gen_number
            || length.read_without_context::<ObjectIdentifier>() != Some(id.into())
        {
            return Err(invalid("invalid length object"));
        }
        length.skip_white_spaces_and_comments();
        let n = unsigned(&mut length)?;
        length.skip_white_spaces_and_comments();
        tag(&mut length, b"endobj")?;
        n
    } else {
        dict.get::<usize>(b"Length")
            .ok_or_else(|| invalid("missing stream length"))?
    };
    let start = r.offset();
    r.read_bytes(len)
        .ok_or_else(|| invalid("invalid stream length"))?;
    let _ = r.read_eol();
    tag(r, b"endstream")?;
    Ok(start..start + len)
}

fn object_stream(
    dict: &Dict<'_>,
    raw: &[u8],
    size: u32,
    limits: Limits,
    offset: usize,
    scan: &mut Scan<'_>,
) -> Result<Vec<u32>> {
    if !strict_dictionary_numbers(dict, &[b"N", b"First"]) {
        return Err(invalid("ambiguous ObjStm metadata"));
    }
    let n = dict
        .get::<usize>(b"N")
        .filter(|&n| n > 0 && n <= limits.max_objects)
        .ok_or_else(|| invalid("invalid ObjStm member count"))?;
    if scan
        .index
        .as_ref()
        .is_some_and(|i| i.objects.len().saturating_add(n) > limits.max_objects)
    {
        return Err(budget("historical object limit"));
    }
    let first = dict
        .get::<usize>(b"First")
        .ok_or_else(|| invalid("missing ObjStm First"))?;
    let (Some(data), used) =
        decode_raw_bytes_bounded(raw, dict, limits, scan.remaining, None, true, None)
            .map_err(|_| invalid("cannot safely decode ObjStm"))?
    else {
        return Err(invalid("unreadable ObjStm"));
    };
    scan.remaining = scan
        .remaining
        .checked_sub(used)
        .ok_or_else(|| budget("object streams exceed budget"))?;
    let mut header = Reader::new(
        data.get(..first)
            .ok_or_else(|| invalid("invalid ObjStm First"))?,
    );
    let mut ids = Vec::new();
    let mut starts = Vec::new();
    let mut seen = HashSet::new();
    for _ in 0..n {
        header.skip_white_spaces_and_comments();
        let id = u32::try_from(unsigned(&mut header)?).map_err(|_| invalid("invalid ObjStm id"))?;
        header.skip_white_spaces_and_comments();
        let start = first
            .checked_add(unsigned(&mut header)?)
            .ok_or_else(|| invalid("invalid member offset"))?;
        if id == 0
            || id >= size
            || !seen.insert(id)
            || start >= data.len()
            || starts.last().is_some_and(|&last| start <= last)
        {
            return Err(invalid("invalid ObjStm header"));
        }
        ids.push(id);
        starts.push(start);
    }
    header.skip_white_spaces_and_comments();
    if !header.at_end() || starts[0] != first {
        return Err(invalid("ObjStm First does not delimit header"));
    }
    starts.push(data.len());
    for (&number, pair) in ids.iter().zip(starts.windows(2)) {
        let mut member = Reader::new(&data[pair[0]..pair[1]]);
        member.skip_white_spaces_and_comments();
        let val = member
            .read_without_context::<MaybeRef<Object<'_>>>()
            .ok_or_else(|| invalid("missing ObjStm member"))?;
        let mut refs = Vec::new();
        check_value(
            &val,
            size,
            limits.max_depth,
            false,
            &mut refs,
            &mut scan.materialization,
        )?;
        if !refs.is_empty() {
            scan.references.insert((offset, number), refs);
        }
        if let Some(index) = &mut scan.index {
            index.objects.insert(
                (offset, number),
                Entry {
                    value: convert_bounded(val, 0, limits.max_depth, &mut scan.materialization)?,
                    token: 0..0,
                    stream: None,
                },
            );
        }
        member.skip_white_spaces_and_comments();
        if !member.at_end() {
            return Err(invalid("invalid ObjStm member boundary"));
        }
    }
    Ok(ids)
}

fn footer(r: &mut Reader<'_>, rev: &XrefRevision) -> Result<()> {
    r.skip_white_spaces_and_comments();
    tag(r, b"startxref")?;
    r.read_white_space()
        .ok_or_else(|| invalid("missing startxref separator"))?;
    r.skip_white_spaces();
    if unsigned(r)? != rev.offset {
        return Err(invalid("physical revision disagrees with Prev"));
    }
    r.skip_white_spaces();
    if !matches!(r.data.get(r.offset() - 1), Some(b'\r' | b'\n')) {
        return Err(invalid("missing EOF line boundary"));
    }
    tag(r, b"%%EOF")
}

pub(super) fn verify(bytes: &[u8], info: &BaseXrefInfo, limits: Limits) -> Result<History> {
    walk(bytes, info, limits, None)
}

pub(super) fn index(bytes: &[u8], info: &BaseXrefInfo, limits: Limits) -> Result<(History, Index)> {
    let mut index = Index::default();
    let history = walk(bytes, info, limits, Some(&mut index))?;
    Ok((history, index))
}

fn walk(
    bytes: &[u8],
    info: &BaseXrefInfo,
    limits: Limits,
    index: Option<&mut Index>,
) -> Result<History> {
    let mut history = History::default();
    let mut rows = Rows::new();
    let mut members = HashMap::new();
    let mut scan = Scan {
        // Independent of stream decoding, with the same caller-selected ceiling.
        materialization: MaterializationBudget(if index.is_some() {
            limits.max_total_decompressed_bytes
        } else {
            usize::MAX
        }),
        remaining: limits
            .max_total_decompressed_bytes
            .saturating_sub(info.decoded_xref_bytes),
        references: References::new(),
        index,
    };
    let mut work = limits.max_objects.saturating_mul(16);
    let mut size = 0;
    let mut permanent_id = None;
    let mut r = Reader::new(bytes);

    for (idx, rev) in info.revisions.iter().enumerate().rev() {
        if rev.size < size || rev.size as usize > limits.max_objects {
            return Err(invalid("shrinking or excessive xref Size"));
        }
        size = rev.size;
        let id = rev
            .ids
            .as_ref()
            .and_then(|ids| Reader::new(&ids.tokens()[0]).read_without_context::<PdfString<'_>>());
        if permanent_id.is_some() && permanent_id != id {
            return Err(invalid("permanent trailer ID changed or disappeared"));
        }
        permanent_id = id;
        let mut objects = Vec::new();
        for &(number, row) in &rev.changes {
            if number >= size {
                return Err(invalid("xref row outside Size"));
            }
            history.first_allocation.entry(number).or_insert(idx);
            if !matches!(row, XrefRow::Free(_)) {
                history.indexed.insert((number, row.generation()));
            }
            let old = rows.insert(number, row);
            if !valid_transition(old, row, idx + 1 == info.revisions.len()) {
                return Err(invalid("invalid xref generation transition"));
            }
            if let Some(off) = row.offset() {
                if off > rev.offset {
                    return Err(invalid("object after xref"));
                }
                if off >= r.offset() {
                    objects.push((
                        off,
                        ObjectIdentifier::new(number, i32::from(row.generation())),
                    ));
                } else if old != Some(row) {
                    return Err(invalid("xref points into an earlier revision"));
                }
            }
        }
        if scan.index.is_some() {
            work = work
                .checked_sub(rows.len())
                .ok_or_else(|| budget("revision traversal budget"))?;
        }
        // Every byte between consecutive trailers must belong to an indexed
        // object or PDF trivia. This also rules out an unlinked intermediate xref.
        objects.sort_unstable();
        let mut stream_xref = false;
        let mut trailer_refs = Vec::new();
        for (off, expected) in objects {
            r.skip_white_spaces_and_comments();
            if r.offset() != off || r.read_without_context::<ObjectIdentifier>() != Some(expected) {
                return Err(invalid("unindexed revision or xref object header mismatch"));
            }
            r.skip_white_spaces_and_comments();
            let pos = r.offset();
            let value = r
                .read_without_context::<MaybeRef<Object<'_>>>()
                .ok_or_else(|| invalid("unreadable historical object"))?;
            let mut refs = Vec::new();
            check_value(
                &value,
                size,
                limits.max_depth,
                true,
                &mut refs,
                &mut scan.materialization,
            )?;
            if off == rev.offset {
                trailer_refs.clone_from(&refs);
            }
            if !refs.is_empty() {
                scan.references.insert((off, 0), refs);
            }
            let token = pos..r.offset();
            let mut stream = None;
            r.skip_white_spaces_and_comments();
            if let MaybeRef::NotRef(Object::Dict(dict)) = &value {
                if is_signature(dict) {
                    if r.peek_bytes(6) == Some(b"stream") {
                        return Err(invalid("signature dictionary cannot be a stream"));
                    }
                    let gap = match signature_contents(dict, bytes) {
                        Some(gap) => gap,
                        None if scan.index.is_some() => 0..0,
                        None => return Err(invalid("ambiguous or indirect signature Contents")),
                    };
                    history.signatures.insert(off, gap);
                }
                if r.peek_bytes(6) == Some(b"stream") {
                    let body = stream_body(&mut r, dict, bytes, &rows)?;
                    let raw = &bytes[body.clone()];
                    stream = Some(body);
                    if dict
                        .get::<Name<'_>>(b"Type")
                        .is_some_and(|n| n.as_str() == "ObjStm")
                    {
                        let ids = object_stream(dict, raw, size, limits, off, &mut scan)?;
                        members.insert(off, ids);
                    }
                    stream_xref = off == rev.offset && pos == rev.trailer.start;
                    r.skip_white_spaces_and_comments();
                }
            }
            tag(&mut r, b"endobj")?;
            if let Some(index) = &mut scan.index {
                if index.objects.len() >= limits.max_objects {
                    return Err(budget("historical object limit"));
                }
                index.objects.insert(
                    (off, 0),
                    Entry {
                        value: convert_bounded(
                            value,
                            0,
                            limits.max_depth,
                            &mut scan.materialization,
                        )?,
                        token,
                        stream,
                    },
                );
            }
        }
        for (&number, &row) in &rows {
            if let XrefRow::Compressed { stream, index } = row {
                let Some(&XrefRow::InUse {
                    offset,
                    generation: 0,
                }) = rows.get(&stream)
                else {
                    return Err(invalid("missing object stream"));
                };
                if idx == 0 {
                    history.compressed.insert(number);
                }
                if members.get(&offset).and_then(|ids| ids.get(index as usize)) != Some(&number) {
                    return Err(invalid("xref object stream member mismatch"));
                }
            }
        }
        if !stream_xref {
            r.skip_white_spaces_and_comments();
            if r.offset() != rev.offset || r.peek_bytes(4) != Some(b"xref") {
                return Err(invalid("missing physical xref section"));
            }
            r.jump(rev.trailer.start);
            let trailer = r
                .read_without_context::<Dict<'_>>()
                .ok_or_else(|| invalid("invalid historical trailer"))?;
            if r.offset() != rev.trailer.end {
                return Err(invalid("inconsistent physical trailer"));
            }
            check_value(
                &MaybeRef::NotRef(Object::Dict(trailer)),
                size,
                limits.max_depth,
                false,
                &mut trailer_refs,
                &mut scan.materialization,
            )?;
        }
        validate_reachable(&rows, &scan.references, &trailer_refs)?;
        footer(&mut r, rev)?;
        let eof = r.offset();
        r.skip_white_spaces();
        history.ends.insert(rev.offset, eof..=r.offset());
    }
    if !r.at_end() {
        return Err(invalid("unexplained data after last revision"));
    }
    if let Some(index) = scan.index {
        index.remaining = scan.remaining;
    }
    Ok(history)
}
