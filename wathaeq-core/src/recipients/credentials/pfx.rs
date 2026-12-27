// SPDX-License-Identifier: MPL-2.0
//! Import one password-authenticated PKCS#12 identity (RFC 7292).
//! Authenticate the original AuthenticatedSafe octets before decoding its bags.
//! The file controls the work factors, so share one budget across all KDF calls.

use super::{certificate, public_key, Identity};
use cms::{content_info::ContentInfo, encrypted_data::EncryptedData};
use pfx_cbc::cipher::{block_padding::Pkcs7, BlockModeDecrypt, InnerIvInit, KeyIvInit};
use pkcs12::{
    kdf::{derive_key_utf8, Pkcs12KeyType},
    pbe_params::{EncryptedPrivateKeyInfo, Pkcs12PbeParams},
    BagType, CertBag, MacData, Pfx, PKCS_12_PBEWITH_SHAAND40_BIT_RC2_CBC,
    PKCS_12_PBE_WITH_SHAAND128_BIT_RC2_CBC, PKCS_12_PBE_WITH_SHAAND3_KEY_TRIPLE_DES_CBC,
    PKCS_12_X509_CERT_OID,
};
use pkcs8::{pkcs5::pbes2, DecodePrivateKey};
use ring::hmac;
use rsa::{
    sha2::{Sha256, Sha384, Sha512},
    PrivateKey,
};
use sha1::Sha1;
use x509_cert::{
    der::{
        asn1::{ObjectIdentifier, OctetStringRef},
        oid::db::{rfc5911, rfc5912},
        AnyRef, Decode, Reader, SliceReader, Tag, TagNumber, Tagged,
    },
    AlgorithmIdentifier, Certificate,
};
use zeroize::Zeroizing;

struct Import<'a> {
    passphrase: &'a str,
    remaining: u32,
    key: Option<PrivateKey>,
    certs: Vec<Certificate>,
}

pub(super) fn read(bytes: &[u8], passphrase: &str) -> Option<Identity> {
    let pfx = Pfx::from_der(bytes).ok()?;
    if pfx.auth_safe.content_type != rfc5911::ID_DATA {
        return None;
    }
    let data = pfx
        .auth_safe
        .content
        .decode_as::<&OctetStringRef>()
        .ok()?
        .as_bytes();
    let mut import = Import {
        passphrase,
        remaining: 4_000_000,
        key: None,
        certs: Vec::new(),
    };
    import.authenticate(data, pfx.mac_data.as_ref()?)?;
    let mut safes = sequence(data)?;
    // Cap the number of top-level safes independently of their bag counts.
    for _ in 0..16 {
        if safes.is_finished() {
            break;
        }
        let safe: ContentInfo = safes.decode().ok()?;
        match safe.content_type {
            rfc5911::ID_DATA => {
                let contents = safe.content.decode_as::<&OctetStringRef>().ok()?;
                import.bags(contents.as_bytes())?;
            }
            rfc5911::ID_ENCRYPTED_DATA => {
                let encrypted: EncryptedData = safe.content.decode_as().ok()?;
                let info = encrypted.enc_content_info;
                if info.content_type != rfc5911::ID_DATA {
                    return None;
                }
                let contents =
                    import.decrypt(&info.content_enc_alg, info.encrypted_content?.as_bytes())?;
                import.bags(&contents)?;
            }
            _ => return None,
        }
    }
    safes.finish().ok()?;

    // Bag order, friendly names and local IDs cannot prove the key matches.
    let key = import.key?;
    let public = key.to_public_key();
    let cert = import
        .certs
        .into_iter()
        .find(|cert| public_key(cert).is_ok_and(|k| k == public))?;
    Some(Identity { cert, key })
}

// Read sequences incrementally so counts are bounded before allocation.
fn sequence(bytes: &[u8]) -> Option<SliceReader<'_>> {
    let seq = AnyRef::from_der(bytes).ok()?;
    seq.tag().assert_eq(Tag::Sequence).ok()?;
    SliceReader::new(seq.value()).ok()
}

impl Import<'_> {
    fn charge(&mut self, iterations: u32, blocks: u32) -> Option<()> {
        if iterations == 0 {
            return None;
        }
        self.remaining = self
            .remaining
            .checked_sub(iterations.checked_mul(blocks)?)?;
        Some(())
    }

    fn authenticate(&mut self, data: &[u8], mac: &MacData) -> Option<()> {
        type Derive = fn(&str, &[u8], Pkcs12KeyType, i32, usize) -> x509_cert::der::Result<Vec<u8>>;
        self.charge(mac.iterations.try_into().ok()?, 1)?;
        let (alg, derive): (_, Derive) = match mac.mac.algorithm.oid {
            rfc5912::ID_SHA_1 => (hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, derive_key_utf8::<Sha1>),
            rfc5912::ID_SHA_256 => (hmac::HMAC_SHA256, derive_key_utf8::<Sha256>),
            rfc5912::ID_SHA_384 => (hmac::HMAC_SHA384, derive_key_utf8::<Sha384>),
            rfc5912::ID_SHA_512 => (hmac::HMAC_SHA512, derive_key_utf8::<Sha512>),
            _ => return None,
        };
        let key = Zeroizing::new(
            derive(
                self.passphrase,
                mac.mac_salt.as_bytes(),
                Pkcs12KeyType::Mac,
                mac.iterations,
                alg.digest_algorithm().output_len(),
            )
            .ok()?,
        );
        hmac::verify(&hmac::Key::new(alg, &key), data, mac.mac.digest.as_bytes()).ok()
    }

    fn bags(&mut self, contents: &[u8]) -> Option<()> {
        let mut bags = sequence(contents)?;
        while !bags.is_finished() {
            // Borrow the explicit [0] bag value, including the original PKCS#8
            // encoding. Attributes are an optional SET and never select a key.
            let mut bag = sequence(bags.tlv_bytes().ok()?)?;
            let id: ObjectIdentifier = bag.decode().ok()?;
            let value: AnyRef<'_> = bag.decode().ok()?;
            value
                .tag()
                .assert_eq(Tag::ContextSpecific {
                    constructed: true,
                    number: TagNumber(0),
                })
                .ok()?;
            if !bag.is_finished() {
                bag.decode::<AnyRef<'_>>()
                    .ok()?
                    .tag()
                    .assert_eq(Tag::Set)
                    .ok()?;
            }
            bag.finish().ok()?;
            match BagType::try_from(id).ok()? {
                BagType::Cert if self.certs.len() < 64 => {
                    let cert = CertBag::from_der(value.value()).ok()?;
                    if cert.cert_id != PKCS_12_X509_CERT_OID {
                        return None;
                    }
                    self.certs
                        .push(certificate(cert.cert_value.as_bytes()).ok()?);
                }
                BagType::Key if self.key.is_none() => {
                    self.key = Some(PrivateKey::from_pkcs8_der(value.value()).ok()?);
                }
                BagType::Pkcs8 if self.key.is_none() => {
                    let info = EncryptedPrivateKeyInfo::from_der(value.value()).ok()?;
                    let key =
                        self.decrypt(&info.encryption_algorithm, info.encrypted_data.as_bytes())?;
                    self.key = Some(PrivateKey::from_pkcs8_der(&key).ok()?);
                }
                _ => return None,
            }
        }
        Some(())
    }

    fn decrypt(&mut self, alg: &AlgorithmIdentifier, data: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        let params = alg.parameters.as_ref()?;
        let mut plain = Zeroizing::new(data.to_vec());
        let len = if alg.oid == pbes2::PBES2_OID {
            let pbe: pbes2::Parameters = params.decode_as().ok()?;
            let kdf = pbe.kdf.pbkdf2()?;
            // A SHA-1 or SHA-224 PRF can need two blocks for an AES key.
            let block_len = match kdf.prf {
                pbes2::Pbkdf2Prf::HmacWithSha1 => 20,
                pbes2::Pbkdf2Prf::HmacWithSha224 => 28,
                _ => 32,
            };
            let blocks = pbe.encryption.key_size().div_ceil(block_len);
            self.charge(kdf.iteration_count, blocks.try_into().ok()?)?;
            pbe.decrypt_in_place(self.passphrase.as_bytes(), &mut plain)
                .ok()?
                .len()
        } else {
            // Older Windows and PKCS#12 exports use 3DES for keys and RC2
            // for certificate bags. Only read these after verifying the MAC.
            let pbe: Pkcs12PbeParams = params.decode_as().ok()?;
            let size = match alg.oid {
                PKCS_12_PBE_WITH_SHAAND3_KEY_TRIPLE_DES_CBC => 24,
                PKCS_12_PBE_WITH_SHAAND128_BIT_RC2_CBC => 16,
                PKCS_12_PBEWITH_SHAAND40_BIT_RC2_CBC => 5,
                _ => return None,
            };
            self.charge(
                pbe.iterations.try_into().ok()?,
                if size == 24 { 3 } else { 2 },
            )?;
            let derive = |purpose, len| {
                derive_key_utf8::<Sha1>(
                    self.passphrase,
                    pbe.salt.as_bytes(),
                    purpose,
                    pbe.iterations,
                    len,
                )
                .ok()
                .map(Zeroizing::new)
            };
            let key = derive(Pkcs12KeyType::EncryptionKey, size)?;
            let iv = derive(Pkcs12KeyType::Iv, 8)?;
            if size == 24 {
                pfx_cbc::Decryptor::<des::TdesEde3>::new_from_slices(&key, &iv)
                    .ok()?
                    .decrypt_padded::<Pkcs7>(&mut plain)
                    .ok()?
                    .len()
            } else {
                let cipher = rc2::Rc2::new_with_eff_key_len(&key, size * 8);
                pfx_cbc::Decryptor::<rc2::Rc2>::inner_iv_slice_init(cipher, &iv)
                    .ok()?
                    .decrypt_padded::<Pkcs7>(&mut plain)
                    .ok()?
                    .len()
            }
        };
        plain.truncate(len);
        Some(plain)
    }
}
