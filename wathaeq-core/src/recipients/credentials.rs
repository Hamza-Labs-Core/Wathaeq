// SPDX-License-Identifier: MPL-2.0
//! X.509 recipient identities and CMS key transport for Adobe.PubSec.
use super::{invalid, MAX_IDENTITY_BYTES};
use crate::{Allowed, Result};
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use cms::{
    builder::{
        ContentEncryptionAlgorithm, EnvelopedDataBuilder, KeyEncryptionInfo,
        KeyTransRecipientInfoBuilder,
    },
    cert::IssuerAndSerialNumber,
    content_info::ContentInfo,
    enveloped_data::{EnvelopedData, RecipientIdentifier, RecipientInfo},
};
use p12_keystore::{rand, Pkcs12Archive, Pkcs12Limits};
use pkcs8::{DecodePrivateKey, DecodePublicKey, EncryptedPrivateKeyInfoRef, SecretDocument};
use rsa::{
    pkcs1::DecodeRsaPrivateKey, traits::PublicKeyParts, Pkcs1v15Encrypt, PrivateKey, PublicKey,
};
use sha2::{Digest, Sha256};
use std::time::SystemTime;
use x509_cert::{
    der::{
        asn1::OctetStringRef,
        oid::db::{rfc5911, rfc5912},
        Any, Decode, DecodePem, Encode,
    },
    ext::pkix::{name::GeneralName, KeyUsage, SubjectAltName, SubjectKeyIdentifier},
    Certificate,
};
use zeroize::Zeroizing;

// Select exactly one block so a PEM identity can contain a key and a certificate
// in either order. The decoded private DER stays in a SecretDocument.
fn pem_block<'a>(data: &'a [u8], label: &str) -> Option<&'a str> {
    let text = std::str::from_utf8(data).ok()?;
    let start = text.find(&format!("-----BEGIN {label}-----"))?;
    let end = format!("-----END {label}-----");
    let body = &text[start..];
    Some(&body[..body.find(&end)? + end.len()])
}

fn certificate(bytes: &[u8]) -> Result<Certificate> {
    if bytes.len() > MAX_IDENTITY_BYTES {
        return Err(invalid());
    }
    if let Some(pem) = pem_block(bytes, "CERTIFICATE") {
        Certificate::from_pem(pem).map_err(|_| invalid())
    } else {
        Certificate::from_der(bytes).map_err(|_| invalid())
    }
}

fn public_key(cert: &Certificate) -> Result<PublicKey> {
    let spki = cert
        .tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .map_err(|_| invalid())?;
    PublicKey::from_public_key_der(&spki).map_err(|_| invalid())
}

fn recipient(cert: &Certificate) -> RecipientIdentifier {
    let tbs = cert.tbs_certificate();
    RecipientIdentifier::IssuerAndSerialNumber(IssuerAndSerialNumber {
        issuer: tbs.issuer().clone(),
        serial_number: tbs.serial_number().clone(),
    })
}

fn display_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric() || " @,=.-_+".contains(*c))
        .take(200)
        .collect()
}

/// A checked RSA recipient and the permissions carried in their own CMS envelope.
/// Confirm the displayed name and fingerprint through a trusted channel.
#[derive(Clone)]
pub struct Recipient {
    cert: Certificate,
    pub(super) public: PublicKey,
    pub allowed: Allowed,
}

impl Recipient {
    pub fn new(bytes: &[u8], allowed: Allowed) -> Result<Self> {
        let cert = certificate(bytes)?;
        let public = public_key(&cert)?;
        let tbs = cert.tbs_certificate();
        let now = SystemTime::now();
        if public.n().bit_width() < 2048
            || tbs
                .get_extension::<KeyUsage>()
                .map_err(|_| invalid())?
                .is_some_and(|(_, usage)| !usage.key_encipherment())
            || tbs.validity().not_before.to_system_time() > now
            || tbs.validity().not_after.to_system_time() < now
        {
            return Err(invalid());
        }
        Ok(Self {
            cert,
            public,
            allowed,
        })
    }

    pub fn label(&self) -> Result<String> {
        let tbs = self.cert.tbs_certificate();
        let mut parts = vec![display_name(&tbs.subject().to_string())];
        if let Some((_, names)) = tbs
            .get_extension::<SubjectAltName>()
            .map_err(|_| invalid())?
        {
            parts.extend(
                names
                    .0
                    .iter()
                    .filter_map(|name| match name {
                        GeneralName::Rfc822Name(mail) => Some(display_name(mail.as_str())),
                        _ => None,
                    })
                    .take(4),
            );
        }
        let hash = Sha256::digest(self.cert.to_der().map_err(|_| invalid())?);
        let fingerprint: String = hash.iter().map(|b| format!("{b:02X}")).collect();
        Ok(format!("{}\nSHA-256 {fingerprint}", parts.join(", ")))
    }

    pub(super) fn envelope(&self, seed: &[u8]) -> Result<Vec<u8>> {
        let mut payload = Zeroizing::new(seed.to_vec());
        // Bit 2 permits changing security. Do not grant it to a restricted recipient.
        let permissions = self.allowed.bits()
            | if self.allowed == Allowed::default() {
                2
            } else {
                0
            };
        payload.extend(permissions.to_be_bytes());
        let transport = KeyTransRecipientInfoBuilder::new(
            recipient(&self.cert),
            KeyEncryptionInfo::Rsa(self.public.clone()),
        )
        .map_err(|_| invalid())?;
        let mut builder =
            EnvelopedDataBuilder::new(None, &payload, ContentEncryptionAlgorithm::Aes256Cbc, None)
                .map_err(|_| invalid())?;
        let envelope = builder
            .add_recipient_info(transport)
            .and_then(|builder| builder.build_with_rng(&mut rand::rng()))
            .map_err(|_| invalid())?;
        ContentInfo {
            content_type: rfc5911::ID_ENVELOPED_DATA,
            content: Any::encode_from(&envelope).map_err(|_| invalid())?,
        }
        .to_der()
        .map_err(|_| invalid())
    }
}

fn envelope(bytes: &[u8]) -> Option<EnvelopedData> {
    if bytes.len() > MAX_IDENTITY_BYTES {
        return None;
    }
    let info = ContentInfo::from_der(bytes).ok()?;
    if info.content_type != rfc5911::ID_ENVELOPED_DATA {
        return None;
    }
    info.content.decode_as().ok()
}

pub(super) fn recipient_id(bytes: &[u8]) -> Option<String> {
    let data = envelope(bytes)?;
    data.recip_infos.0.iter().find_map(|entry| {
        let RecipientInfo::Ktri(transport) = entry else {
            return None;
        };
        let RecipientIdentifier::IssuerAndSerialNumber(id) = &transport.rid else {
            return None;
        };
        Some(format!(
            "{} / {}",
            display_name(&id.issuer.to_string()),
            id.serial_number
        ))
    })
}

/// Bound password derivation before using parameters from a selected private key.
fn encrypted_key(der: &[u8], passphrase: &str) -> Result<PrivateKey> {
    let info = EncryptedPrivateKeyInfoRef::from_der(der).map_err(|_| invalid())?;
    let params = info.encryption_algorithm.pbes2().ok_or_else(invalid)?;
    let bounded = if let Some(p) = params.kdf.pbkdf2() {
        (1..=1_000_000).contains(&p.iteration_count)
    } else if let Some(p) = params.kdf.scrypt() {
        let units = p.cost_parameter.saturating_mul(u64::from(p.block_size));
        p.cost_parameter > 1
            && p.block_size > 0
            && (1..=16).contains(&p.parallelization)
            && units <= 2_097_152
            && units * u64::from(p.parallelization) <= 4_194_304
    } else {
        false
    };
    if !bounded {
        return Err(invalid());
    }
    let doc = info.decrypt(passphrase.as_bytes()).map_err(|_| invalid())?;
    PrivateKey::from_pkcs8_der(doc.as_bytes()).map_err(|_| invalid())
}

pub struct Identity {
    cert: Certificate,
    key: PrivateKey,
}

impl Identity {
    /// Accept PKCS#12 or a PEM private key and its certificate. A certificate
    /// which has expired since a PDF was protected can still open the old file.
    pub fn read(data: &[u8], separate_cert: Option<&[u8]>, passphrase: &str) -> Result<Self> {
        if data.len() > MAX_IDENTITY_BYTES || passphrase.contains('\0') {
            return Err(invalid());
        }
        if let Some(pem) = ["PRIVATE KEY", "ENCRYPTED PRIVATE KEY", "RSA PRIVATE KEY"]
            .iter()
            .find_map(|label| pem_block(data, label))
        {
            let (label, doc) = SecretDocument::from_pem(pem).map_err(|_| invalid())?;
            let key = match label {
                "PRIVATE KEY" => {
                    PrivateKey::from_pkcs8_der(doc.as_bytes()).map_err(|_| invalid())?
                }
                "ENCRYPTED PRIVATE KEY" => encrypted_key(doc.as_bytes(), passphrase)?,
                "RSA PRIVATE KEY" => {
                    PrivateKey::from_pkcs1_der(doc.as_bytes()).map_err(|_| invalid())?
                }
                _ => return Err(invalid()),
            };
            let cert = certificate(separate_cert.unwrap_or(data))?;
            if key.to_public_key() != public_key(&cert)? {
                return Err(invalid());
            }
            return Ok(Self { cert, key });
        }

        let limits = Pkcs12Limits::default()
            .max_kdf_cost(4_000_000)
            .allow_scrypt(false);
        let archive = Pkcs12Archive::from_pkcs12_with_limits(data, passphrase, &limits)
            .map_err(|_| invalid())?;
        // A chain can include unrelated certificates. Neither bag order, local
        // IDs nor friendly names prove which certificate goes with the key.
        if archive.keys.len() != 1 || archive.certs.len() > 64 {
            return Err(invalid());
        }
        let key =
            PrivateKey::from_pkcs8_der(archive.keys[0].key.as_der()).map_err(|_| invalid())?;
        let public = key.to_public_key();
        let cert = archive
            .certs
            .iter()
            .filter_map(|bag| certificate(bag.cert.as_der()).ok())
            .find(|cert| public_key(cert).is_ok_and(|key| key == public))
            .ok_or_else(invalid)?;
        Ok(Self { cert, key })
    }

    pub(super) fn open_envelope(&self, bytes: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        let data = envelope(bytes)?;
        let id = recipient(&self.cert);
        let ski = self
            .cert
            .tbs_certificate()
            .get_extension::<SubjectKeyIdentifier>()
            .ok()?
            .map(|(_, ski)| RecipientIdentifier::SubjectKeyIdentifier(ski));
        let key = data.recip_infos.0.iter().find_map(|entry| {
            let RecipientInfo::Ktri(transport) = entry else {
                return None;
            };
            if transport.key_enc_alg.oid != rfc5912::RSA_ENCRYPTION
                || (transport.rid != id && Some(&transport.rid) != ski.as_ref())
            {
                return None;
            }
            self.key
                .decrypt_blinded(
                    &mut rand::rng(),
                    Pkcs1v15Encrypt,
                    transport.enc_key.as_bytes(),
                )
                .ok()
                .map(Zeroizing::new)
        })?;
        let content = data.encrypted_content;
        if content.content_type != rfc5911::ID_DATA {
            return None;
        }
        let alg = content.content_enc_alg;
        let params = alg.parameters?;
        let iv = params.decode_as::<&OctetStringRef>().ok()?.as_bytes();
        let payload = content.encrypted_content?;
        let bytes = payload.as_bytes();
        // A 20-byte seed and 4 permission bytes occupy two padded AES blocks.
        if bytes.len() != 32 {
            return None;
        }
        let plain = if alg.oid == rfc5911::ID_AES_256_CBC {
            cbc::Decryptor::<aes::Aes256>::new_from_slices(&key, iv)
                .ok()?
                .decrypt_padded_vec_mut::<Pkcs7>(bytes)
                .ok()?
        } else if alg.oid == rfc5911::ID_AES_128_CBC {
            cbc::Decryptor::<aes::Aes128>::new_from_slices(&key, iv)
                .ok()?
                .decrypt_padded_vec_mut::<Pkcs7>(bytes)
                .ok()?
        } else {
            return None;
        };
        Some(Zeroizing::new(plain))
    }
}
