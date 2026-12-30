// SPDX-License-Identifier: MPL-2.0
use super::{
    appearance, budget, history, invalid,
    locks::{self, Forms},
    sha256::{hash_parts, sha256},
    Appearance, FieldPlan, FieldSlot, HexCapacity,
};
use crate::{
    security::{inspect_base_xref, BaseXrefInfo},
    writer::{IncrementalWriter, SignatureSlots},
    Document, Error, Limits, PdfBuilder, PdfVal as V, Result, SignatureSlot,
};

/// Immutable structurally checked input. No CMS or trust validation is performed.
pub struct VerifiedBase {
    pub(super) doc: Document,
    pub(super) limits: Limits,
    info: BaseXrefInfo,
    hash: [u8; 32],
    forms: Forms,
}

impl VerifiedBase {
    pub fn new(bytes: Vec<u8>, limits: Limits) -> Result<Self> {
        let limits = limits.clamped();
        if bytes.len() > limits.max_input_bytes {
            return Err(Error::InputTooLarge {
                actual: bytes.len(),
                limit: limits.max_input_bytes,
            });
        }
        let info = inspect_base_xref(&bytes, limits)?;
        if info.encrypted {
            return Err(Error::EncryptionUnsupported(
                "cannot sign encrypted input".into(),
            ));
        }
        if !info.complete || info.ambiguous || info.root_ref.is_none() {
            return Err(invalid("incomplete or ambiguous xref history"));
        }
        if info.revisions.len() > limits.max_xref_prev_depth
            || info.max_obj_id as usize >= limits.max_objects
        {
            return Err(budget("no room for another revision"));
        }
        let history = history::verify(&bytes, &info, limits)?;
        let hash = sha256(&bytes);
        let doc = Document::open(bytes, limits)?;
        let report = doc.security_report();
        if report.encryption.encrypted
            || report.truncated
            || report.has_neutralized_active_content()
            || report.oversized_images != 0
            || Some(doc.raw_pdf().xref().root_id()) != info.root_ref
        {
            return Err(invalid("unsafe, repaired or incompletely scanned PDF"));
        }
        if doc.raw_pdf().len() != history.indexed.len() {
            return Err(invalid("xref disagrees with the parsed document"));
        }
        locks::check_page_tree(&doc, &info)?;
        if let Some(id) = info.info_ref {
            locks::reference(id, &info)?;
        }
        let forms = Forms::inspect(&doc, &info, &history, limits)?;
        Ok(Self {
            doc,
            limits,
            info,
            hash,
            forms,
        })
    }

    pub fn base_sha256(&self) -> [u8; 32] {
        self.hash
    }

    pub(super) fn root(&self) -> Result<V> {
        locks::reference(
            self.info
                .root_ref
                .ok_or_else(|| invalid("missing catalog"))?,
            &self.info,
        )
    }

    pub(super) fn page_ref(&self, index: usize) -> Result<V> {
        let id = self
            .doc
            .raw_pdf()
            .pages()
            .get(index)
            .and_then(|page| page.raw().obj_id())
            .ok_or_else(|| invalid("missing page reference"))?;
        locks::reference(id, &self.info)
    }
}

/// Frozen authorization payload. Deliberately neither Clone nor mutable.
/// The plan digest commits to the effective serialized layout, including the
/// empty reservation, metadata, resource streams, references and object IDs.
pub struct PreparedRevision {
    bytes: Vec<u8>,
    slots: SignatureSlots,
    base_sha256: [u8; 32],
    generation: usize,
    plan_digest: [u8; 32],
    total_len: usize,
    byte_range: [usize; 4],
    range_digest: [u8; 32],
}

impl PreparedRevision {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn range_digest(&self) -> [u8; 32] {
        self.range_digest
    }
    pub fn base_sha256(&self) -> [u8; 32] {
        self.base_sha256
    }
    pub fn plan_digest(&self) -> [u8; 32] {
        self.plan_digest
    }
    pub fn generation(&self) -> usize {
        self.generation
    }
    pub fn signature_object(&self) -> (u32, u16) {
        (self.slots.object, 0)
    }
    pub fn byte_range(&self) -> [usize; 4] {
        self.byte_range
    }
    pub fn decimal_offsets(&self) -> [usize; 3] {
        self.slots.decimals
    }
    pub fn total_len(&self) -> usize {
        self.total_len
    }
    fn check_digest(&self) -> Result<()> {
        let [_, a, b, _] = self.byte_range;
        if self.bytes.len() != self.total_len
            || self.range_digest != hash_parts(&[&self.bytes[..a], &self.bytes[b..]])
        {
            return Err(invalid("prepared range digest mismatch"));
        }
        Ok(())
    }
}

/// Requires independent CMS, certificate and policy verification before use.
pub struct SignedRevisionCandidate {
    pub bytes: Vec<u8>,
    pub range_digest: [u8; 32],
    pub byte_range: [usize; 4],
    pub base_sha256: [u8; 32],
}

fn valid_time(s: &str) -> bool {
    if s.len() != 15 || !s.ends_with('Z') || !s.as_bytes()[..14].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let number = |i: usize, j: usize| s[i..j].parse::<u32>().unwrap();
    let year = number(0, 4);
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match number(4, 6) {
        2 => 28 + u32::from(leap),
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return false,
    };
    year > 0
        && (1..=days).contains(&number(6, 8))
        && number(8, 10) < 24
        && number(10, 12) < 60
        && number(12, 14) < 60
}

/// What the signer states about the signature. An empty part is left out of the file.
#[derive(Clone, Copy, Debug, Default)]
pub struct SignatureStatement<'a> {
    pub name: &'a str,
    pub reason: &'a str,
    pub location: &'a str,
}

/// Append one uncompressed signature dictionary and freeze the two hashed ranges.
#[tracing::instrument(name="pdf.prepare",skip_all,fields(xref_stream=base.info.uses_xref_stream,revision=base.info.revisions.len(),reservation=capacity.hex_bytes(),outcome=tracing::field::Empty))]
pub fn prepare(
    base: &VerifiedBase,
    plan: &FieldPlan,
    capacity: HexCapacity,
) -> Result<PreparedRevision> {
    prepare_stated(base, plan, capacity, SignatureStatement::default(), false)
}

/// Prepare a signature in a slot that the author of the document placed. The slot has to be
/// the one that [Document::signature_slots] finds in `base` now, and it keeps its rectangle.
pub fn prepare_slot(
    base: &VerifiedBase,
    slot: &SignatureSlot,
    signing_time_utc: &str,
    appearance: Appearance,
    statement: SignatureStatement<'_>,
    capacity: HexCapacity,
) -> Result<PreparedRevision> {
    if !base.doc.signature_slots().contains(slot) {
        return Err(invalid("the signature field is no longer there"));
    }
    if !slot.is_open() {
        return Err(invalid("field already signed or locked"));
    }
    let mut plan = FieldPlan::new(
        FieldSlot {
            name: slot.name.clone(),
            page: slot.page,
            rect: slot.rect,
        },
        signing_time_utc,
    );
    plan.appearance = appearance;
    prepare_stated(base, &plan, capacity, statement, true)
}

/// With `exact`, the slot exists and its own rectangle decides, not the one in the plan.
pub(super) fn prepare_stated(
    base: &VerifiedBase,
    plan: &FieldPlan,
    capacity: HexCapacity,
    statement: SignatureStatement<'_>,
    exact: bool,
) -> Result<PreparedRevision> {
    if !valid_time(&plan.signing_time_utc) {
        return Err(invalid("invalid UTC signing time"));
    }
    if plan.reserve.len() > 4095 || plan.lock_fields.len() > 4096 {
        return Err(budget("too many fields"));
    }
    let info = &base.info;
    let bytes = base.doc.raw_pdf().data().as_ref();
    let mut builder = PdfBuilder::try_with_start_after(info.max_obj_id)?;
    let sig = builder.try_alloc_id()?;
    let applied = base.forms.apply(base, &mut builder, plan, sig, exact)?;
    let ap = appearance::form(&mut builder, applied.place, &plan.appearance, base.limits)?;
    builder
        .get_object_mut(applied.widget)
        .unwrap()
        .dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), V::obj_ref(ap))]));
    builder.set_object(
        sig,
        V::Dict(vec![
            (b"Type".to_vec(), V::name(b"Sig")),
            (b"Filter".to_vec(), V::name(b"Adobe.PPKLite")),
            (b"SubFilter".to_vec(), V::name(b"ETSI.CAdES.detached")),
            (
                b"M".to_vec(),
                V::text_str(&format!("D:{}", plan.signing_time_utc)),
            ),
            (b"Reference".to_vec(), applied.transforms),
        ]),
    );
    let dict = builder.get_object_mut(sig).unwrap();
    for (key, text) in [
        (b"Name".as_slice(), statement.name),
        (b"Reason".as_slice(), statement.reason),
        (b"Location".as_slice(), statement.location),
    ] {
        if !text.trim().is_empty() {
            dict.dict_set(key, V::text_str(text.trim()));
        }
    }
    if builder.next_id() as usize + usize::from(info.uses_xref_stream) > base.limits.max_objects {
        return Err(budget("signature exceeds object budget"));
    }
    let mut slots = SignatureSlots {
        object: sig,
        hex_bytes: capacity.hex_bytes(),
        decimals: [0; 3],
        gap: 0..0,
    };
    let root = info.root_ref.unwrap();
    let mut out = IncrementalWriter {
        base_bytes: bytes,
        obj_gens: &info.obj_gens,
        root_ref: (root.obj_number, info.obj_gens[&root.obj_number]),
        info_ref: info
            .info_ref
            .map(|id| (id.obj_number, info.obj_gens[&id.obj_number])),
        prev_max_id: info.max_obj_id,
        prev_xref_offset: info.startxref_offset,
        base_uses_xref_stream: info.uses_xref_stream,
        ids: info.ids.as_ref(),
    }
    .write(builder.objects(), Some(&mut slots))?;
    let total_len = out.len();
    if total_len > base.limits.max_input_bytes {
        return Err(budget("signed PDF exceeds input limit"));
    }
    let (a, b) = (slots.gap.start, slots.gap.end);
    if b.checked_sub(a) != Some(slots.hex_bytes + 2) {
        return Err(invalid("missing signature reservation"));
    }
    let c = total_len
        .checked_sub(b)
        .ok_or_else(|| invalid("invalid slot end"))?;
    for (pos, n) in slots.decimals.into_iter().zip([a, b, c]) {
        let value = u64::try_from(n).map_err(|_| budget("offset exceeds u64"))?;
        out[pos..pos + 20].copy_from_slice(format!("{value:20}").as_bytes());
    }
    // Preflight the actual serialized page, including earlier appearances and
    // shared resources, under exactly the limits used by the renderer.
    let candidate = Document::open(out.clone(), base.limits)?;
    if candidate.truncated() || candidate.security_report().truncated {
        return Err(budget("signed document exceeded inspection budget"));
    }
    let changed = if applied.field == applied.widget {
        vec![applied.field]
    } else {
        vec![applied.field, applied.widget]
    };
    locks::check_serialized_revision(&candidate, info, &changed, sig)?;
    let page = candidate
        .raw_pdf()
        .pages()
        .get(plan.slot.page)
        .ok_or_else(|| invalid("signed page cannot be resolved"))?;
    if crate::preflight_page(page, base.limits, None)?.has_render_violation() {
        return Err(budget("signed page failed rendering preflight"));
    }
    let generation = info.revisions.len();
    let plan_digest = hash_parts(&[
        b"Wathaeq/sign/v1",
        &base.hash,
        &(generation as u64).to_be_bytes(),
        &out[bytes.len()..],
    ]);
    let range_digest = hash_parts(&[&out[..a], &out[b..]]);
    tracing::Span::current().record("outcome", "ok");
    Ok(PreparedRevision {
        bytes: out,
        slots,
        base_sha256: base.hash,
        generation,
        plan_digest,
        total_len,
        byte_range: [0, a, b, c],
        range_digest,
    })
}

// A CMS ContentInfo is a SEQUENCE. These reservations can never require more
// than two length octets. Forbid indefinite, non-minimal and trailing encodings.
pub(super) fn der_length(der: &[u8]) -> Option<usize> {
    let (header, len) = match der {
        [0x30, n @ 1..=127, ..] => (2, usize::from(*n)),
        [0x30, 0x81, n @ 128..=255, ..] => (3, usize::from(*n)),
        [0x30, 0x82, hi, lo, ..] if *hi != 0 => (4, usize::from(u16::from_be_bytes([*hi, *lo]))),
        _ => return None,
    };
    Some(header + len)
}

/// Consume the reservation. Failure returns no partially embedded bytes.
#[tracing::instrument(name="pdf.embed",skip_all,fields(revision=prepared.generation,reservation=prepared.slots.hex_bytes,bytes=cms_der.len(),outcome=tracing::field::Empty))]
pub fn embed(mut prepared: PreparedRevision, cms_der: &[u8]) -> Result<SignedRevisionCandidate> {
    if cms_der.len() > prepared.slots.hex_bytes / 2 {
        tracing::Span::current().record("outcome", "overflow");
        return Err(budget("CMS exceeds signature reservation"));
    }
    if der_length(cms_der) != Some(cms_der.len()) {
        return Err(invalid("expected one nonempty DER sequence"));
    }
    prepared.check_digest()?;
    let [_, a, b, _] = prepared.byte_range;
    let slot = &mut prepared.bytes[a + 1..b - 1];
    if !slot.iter().all(|v| *v == b'0') {
        return Err(invalid("reservation is not empty"));
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for (pair, &byte) in slot.as_chunks_mut::<2>().0.iter_mut().zip(cms_der) {
        pair[0] = HEX[usize::from(byte >> 4)];
        pair[1] = HEX[usize::from(byte & 15)];
    }
    prepared.check_digest()?;
    tracing::Span::current().record("outcome", "ok");
    Ok(SignedRevisionCandidate {
        bytes: prepared.bytes,
        range_digest: prepared.range_digest,
        byte_range: prepared.byte_range,
        base_sha256: prepared.base_sha256,
    })
}
