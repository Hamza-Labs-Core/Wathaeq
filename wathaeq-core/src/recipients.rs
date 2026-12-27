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
use openssl::{
    asn1::Asn1Time,
    cms::{CMSOptions, CmsContentInfo},
    pkcs12::Pkcs12,
    pkey::{Id, PKey, Private},
    stack::Stack,
    symm::Cipher,
    x509::X509,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const MAX_RECIPIENTS: usize = 256;
pub const MAX_IDENTITY_BYTES: usize = 4 * 1024 * 1024;

fn invalid() -> Error {
    Error::EncryptionUnsupported("invalid or unsupported recipient certificate or identity".into())
}

fn certificate(bytes: &[u8]) -> Result<X509> {
    if bytes.len() > MAX_IDENTITY_BYTES {
        return Err(invalid());
    }
    X509::from_der(bytes)
        .or_else(|_| X509::from_pem(bytes))
        .map_err(|_| invalid())
}

/// A verified key type and the separate permission mask for this recipient.
/// The caller must confirm the identity and fingerprint with its owner.
#[derive(Clone)]
pub struct Recipient {
    cert: X509,
    pub allowed: Allowed,
}

impl Recipient {
    pub fn new(bytes: &[u8], allowed: Allowed) -> Result<Self> {
        let cert = certificate(bytes)?;
        let key = cert.public_key().map_err(|_| invalid())?;
        let now = Asn1Time::days_from_now(0).map_err(|_| invalid())?;
        if key.id() != Id::RSA
            || key.bits() < 2048
            || cert
                .key_usage()
                .is_some_and(|u| !u.contains(openssl::x509::X509KeyUsage::KEY_ENCIPHERMENT))
            || cert.not_before() > now.as_ref()
            || cert.not_after() < now.as_ref()
        {
            return Err(invalid());
        }
        Ok(Self { cert, allowed })
    }

    pub fn label(&self) -> Result<String> {
        let mut parts: Vec<_> = self
            .cert
            .subject_name()
            .entries()
            .take(12)
            .filter_map(|e| e.data().to_string().ok())
            .collect();
        if let Some(names) = self.cert.subject_alt_names() {
            parts.extend(
                names
                    .iter()
                    .filter_map(|n| n.email())
                    .take(4)
                    .map(str::to_owned),
            );
        }
        let label: String = parts
            .join(", ")
            .chars()
            .filter(|c| c.is_alphanumeric() || " @,.-_+".contains(*c))
            .take(200)
            .collect();
        let hash = self
            .cert
            .digest(openssl::hash::MessageDigest::sha256())
            .map_err(|_| invalid())?;
        let fingerprint: String = hash.iter().map(|b| format!("{b:02X}")).collect();
        Ok(format!("{label}\nSHA-256 {fingerprint}"))
    }

    fn envelope(&self, seed: &[u8]) -> Result<Vec<u8>> {
        let mut payload = Zeroizing::new(seed.to_vec());
        // Bit 2 permits changing security. Do not grant it to a restricted recipient.
        let permissions = self.allowed.bits()
            | if self.allowed == Allowed::default() {
                2
            } else {
                0
            };
        payload.extend(permissions.to_be_bytes());
        let mut certs = Stack::new().map_err(|_| invalid())?;
        certs.push(self.cert.clone()).map_err(|_| invalid())?;
        CmsContentInfo::encrypt(&certs, &payload, Cipher::aes_256_cbc(), CMSOptions::BINARY)
            .and_then(|cms| cms.to_der())
            .map_err(|_| invalid())
    }
}

pub struct Identity {
    cert: X509,
    key: PKey<Private>,
}

impl Identity {
    /// PKCS#12, or a PEM key with a certificate in the same file or supplied separately.
    pub fn read(data: &[u8], separate_cert: Option<&[u8]>, passphrase: &str) -> Result<Self> {
        if data.len() > MAX_IDENTITY_BYTES || passphrase.contains('\0') {
            return Err(invalid());
        }
        let (key, cert) = if let Ok(container) = Pkcs12::from_der(data) {
            let parsed = container.parse2(passphrase).map_err(|_| invalid())?;
            (
                parsed.pkey.ok_or_else(invalid)?,
                parsed.cert.ok_or_else(invalid)?,
            )
        } else {
            let key = PKey::private_key_from_pem_passphrase(data, passphrase.as_bytes())
                .map_err(|_| invalid())?;
            (key, certificate(separate_cert.unwrap_or(data))?)
        };
        let public = cert.public_key().map_err(|_| invalid())?;
        if !key.public_eq(&public) {
            return Err(invalid());
        }
        Ok(Self { key, cert })
    }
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
            let der = person
                .cert
                .public_key()
                .and_then(|k| k.public_key_to_der())
                .map_err(|_| invalid())?;
            if !seen.insert(der) {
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
            .map(|s| {
                crate::signature::certificate::recipient_id(s.as_bytes())
                    .unwrap_or_else(|| "—".into())
            })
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
            .find_map(|cms| {
                CmsContentInfo::from_der(cms)
                    .and_then(|c| c.decrypt(&identity.key, &identity.cert))
                    .ok()
                    .map(Zeroizing::new)
            })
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
