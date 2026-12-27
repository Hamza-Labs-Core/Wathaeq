// SPDX-License-Identifier: MPL-2.0
//! Adobe.PubSec, crypt filter adbe.pkcs7.s5, AESV3 (ISO 32000-2 §7.6).
//! Only the selected certificates are public. Neither private keys nor their
//! passphrases are retained in the document, tracing spans or recovery files.

use crate::protect::random;
use crate::security::{inspect_security_xref, read_dict_budgeted, BaseXrefInfo};
use crate::writer::{write_indirect_object, RealFormat};
use crate::{Allowed, Document, EditSession, Error, Limits, PdfVal as V, Protection, Result};
use hayro_syntax::object::{Array, Dict, Name, ObjectIdentifier, String as PdfString};
use hayro_syntax::reader::{Reader, ReaderContext, ReaderExt};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

mod credentials;
pub use credentials::{Identity, Recipient};

const MAX_RECIPIENTS: usize = 256;
pub const MAX_IDENTITY_BYTES: usize = 4 * 1024 * 1024;

fn invalid() -> Error {
    Error::EncryptionUnsupported("invalid or unsupported recipient certificate or identity".into())
}

fn file_key(seed: &[u8], envelopes: &[Vec<u8>]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(seed);
    for cms in envelopes {
        hash.update(cms);
    }
    hash.finalize().into()
}

impl EditSession {
    #[tracing::instrument(skip_all, fields(recipients = people.len()))]
    pub fn save_for_recipients(
        &self,
        people: &[Recipient],
        allow_decrypt: bool,
    ) -> Result<Vec<u8>> {
        if people.is_empty() || people.len() > MAX_RECIPIENTS {
            return Err(invalid());
        }
        let seed = Zeroizing::new(random::<20>()?);
        let mut seen = std::collections::HashSet::new();
        let mut envelopes = Vec::new();
        for person in people {
            if !seen.insert(&person.public) {
                return Err(invalid());
            }
            envelopes.push(person.envelope(&seed[..])?);
        }
        let key = Zeroizing::new(file_key(&seed[..], &envelopes));
        let filter = V::Dict(vec![
            (b"Type".to_vec(), V::name(b"CryptFilter")),
            (b"CFM".to_vec(), V::name(b"AESV3")),
            (b"AuthEvent".to_vec(), V::name(b"DocOpen")),
            (b"Length".to_vec(), V::Int(256)),
            (b"EncryptMetadata".to_vec(), V::Bool(true)),
            (
                b"Recipients".to_vec(),
                V::Array(envelopes.into_iter().map(V::Str).collect()),
            ),
        ]);
        let dictionary = V::Dict(vec![
            (b"Filter".to_vec(), V::name(b"Adobe.PubSec")),
            (b"SubFilter".to_vec(), V::name(b"adbe.pkcs7.s5")),
            (b"V".to_vec(), V::Int(5)),
            (b"Length".to_vec(), V::Int(256)),
            (
                b"CF".to_vec(),
                V::Dict(vec![(b"DefaultCryptFilter".to_vec(), filter)]),
            ),
            (b"StrF".to_vec(), V::name(b"DefaultCryptFilter")),
            (b"StmF".to_vec(), V::name(b"DefaultCryptFilter")),
        ]);
        self.export_copy(allow_decrypt, &|pdf| {
            pdf.finish_encrypted(&key, dictionary.clone(), self.limits())
        })
    }
}

fn encryption<'a>(
    data: &'a [u8],
    limits: Limits,
    ctx: &ReaderContext<'a>,
) -> Option<(BaseXrefInfo, Dict<'a>)> {
    if data.len() > limits.max_input_bytes {
        return None;
    }
    let base = inspect_security_xref(data, limits).ok()?;
    let span = base.revisions.first()?.trailer.clone();
    let trailer = Reader::new(data.get(span)?).read_with_context::<Dict<'_>>(ctx)?;
    if !trailer.contains_key(b"Encrypt") {
        return None;
    }
    let dict = if let Some(reference) = trailer.get_ref(b"Encrypt") {
        let id: ObjectIdentifier = reference.into();
        let (_, entry) = base
            .revisions
            .iter()
            .flat_map(|r| &r.changes)
            .find(|(n, _)| *n == id.obj_number)?;
        if i32::from(entry.generation()) != id.gen_number || entry.offset()? >= data.len() {
            return None;
        }
        let mut reader = Reader::new(data);
        reader.jump(entry.offset()?);
        if reader.read_without_context::<u32>()? != id.obj_number {
            return None;
        }
        reader.skip_white_spaces_and_comments();
        if reader.read_without_context::<i32>()? != id.gen_number {
            return None;
        }
        reader.skip_white_spaces_and_comments();
        reader.forward_tag(b"obj")?;
        reader.skip_white_spaces_and_comments();
        let mut budget = data.len().saturating_mul(8);
        read_dict_budgeted(data, reader.offset(), ctx, limits.max_depth, &mut budget)
            .ok()??
            .0
    } else {
        trailer.get::<Dict<'_>>(b"Encrypt")?
    };
    (dict.get::<Name<'_>>(b"Filter")?.as_str() == "Adobe.PubSec").then_some((base, dict))
}

fn crypt_filter<'a>(dict: &Dict<'a>) -> Option<Dict<'a>> {
    let name = dict.get::<Name<'_>>(b"StmF")?;
    dict.get::<Dict<'_>>(b"CF")?
        .get::<Dict<'_>>(name.as_str().as_bytes())
}

fn entries<'a>(dict: &Dict<'a>) -> Option<Array<'a>> {
    crypt_filter(dict)
        .and_then(|cf| cf.get(b"Recipients"))
        .or_else(|| dict.get(b"Recipients"))
}

pub(crate) fn recipient_count(data: &[u8], limits: Limits) -> Option<usize> {
    let (_, dict) = encryption(data, limits, &ReaderContext::dummy())?;
    Some(entries(&dict).map_or(0, |a| a.raw_iter().take(MAX_RECIPIENTS + 1).count()))
}

/// Public envelope identifiers, for display before asking for a key.
pub fn recipient_ids(data: &[u8], limits: Limits) -> Option<Vec<String>> {
    let (_, dict) = encryption(data, limits.clamped(), &ReaderContext::dummy())?;
    let Some(array) = entries(&dict) else {
        return Some(Vec::new());
    };
    Some(
        array
            .iter::<PdfString<'_>>()
            .take(MAX_RECIPIENTS)
            .map(|s| credentials::recipient_id(s.as_bytes()).unwrap_or_else(|| "—".into()))
            .collect(),
    )
}

impl Document {
    #[tracing::instrument(skip_all, fields(bytes = data.len()))]
    pub fn open_with_identity(
        mut data: Vec<u8>,
        identity: &Identity,
        limits: Limits,
    ) -> Result<Self> {
        let limits = limits.clamped();
        let (base, dict) =
            encryption(&data, limits, &ReaderContext::dummy()).ok_or_else(invalid)?;
        let array = entries(&dict).ok_or_else(invalid)?;
        let count = array.raw_iter().take(MAX_RECIPIENTS + 1).count();
        let refused = || Error::CertificateRequired { recipients: count };
        let cf = crypt_filter(&dict).ok_or_else(refused)?;
        if !base.complete
            || !base.encrypted
            || base.ambiguous
            || count > MAX_RECIPIENTS
            || dict.get::<i32>(b"V") != Some(5)
            || dict.get::<Name<'_>>(b"SubFilter").as_deref() != Some(b"adbe.pkcs7.s5")
            || dict.get::<Name<'_>>(b"StrF").as_deref() != dict.get::<Name<'_>>(b"StmF").as_deref()
            || cf.get::<Name<'_>>(b"CFM").as_deref() != Some(b"AESV3")
            || cf.get::<bool>(b"EncryptMetadata") == Some(false)
            || dict.get::<bool>(b"EncryptMetadata") == Some(false)
        {
            return Err(refused());
        }
        let envelopes: Vec<_> = array
            .iter::<PdfString<'_>>()
            .map(|s| s.as_bytes().to_vec())
            .collect();
        if envelopes.len() != count || envelopes.iter().any(|e| e.len() > MAX_IDENTITY_BYTES) {
            return Err(refused());
        }
        let payload = envelopes
            .iter()
            .find_map(|cms| identity.open_envelope(cms))
            .ok_or_else(refused)?;
        if payload.len() != 24 {
            return Err(refused());
        }
        let permissions = i32::from_be_bytes(payload[20..].try_into().map_err(|_| refused())?);
        let key = Zeroizing::new(file_key(&payload[..20], &envelopes));

        // Hayro accepts AESV3 through the Standard handler only. Wrap the same
        // file key for a random, single-use password in a memory-only revision.
        // No PDF object is decrypted to disk or renumbered. The source remains
        // encrypted even through raw_pdf(), and incremental saves are refused.
        let secret = Zeroizing::new(
            random::<32>()?
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        );
        let wrap = Protection::using_key(
            *key,
            secret.as_bytes(),
            secret.as_bytes(),
            Allowed::default(),
        )
        .map_err(|_| invalid())?;
        let root = base.root_ref.ok_or_else(refused)?;
        let encrypt = base.max_obj_id.checked_add(1).ok_or_else(refused)?;
        let size = encrypt.checked_add(1).ok_or_else(refused)?;
        data.push(b'\n');
        let position = data.len();
        write_indirect_object(
            &mut data,
            encrypt,
            0,
            &wrap.dictionary(),
            RealFormat::Compact,
        );
        let table = data.len();
        data.extend_from_slice(
            format!(
                "xref\n{encrypt} 1\n{position:010} 00000 n\r\ntrailer\n\
             << /Size {size} /Root {} {} R /Prev {} /Encrypt {encrypt} 0 R",
                root.obj_number, root.gen_number, base.startxref_offset
            )
            .as_bytes(),
        );
        if let Some(info) = base.info_ref {
            data.extend(format!(" /Info {} {} R", info.obj_number, info.gen_number).as_bytes());
        }
        if let Some(ids) = base.ids {
            data.extend_from_slice(b" /ID [");
            for token in ids.tokens() {
                data.extend_from_slice(token);
            }
            data.push(b']');
        }
        data.extend(format!(" >>\nstartxref\n{table}\n%%EOF\n").as_bytes());
        let mut doc = Self::open_with_password(data, &secret, limits)?;
        doc.recipient_access(permissions);
        Ok(doc)
    }
}
