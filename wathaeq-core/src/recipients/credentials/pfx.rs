// SPDX-License-Identifier: MPL-2.0
//! Import one password-authenticated PKCS#12 identity (RFC 7292).
//! Authenticate the original AuthenticatedSafe octets before decoding its bags.
//! The file controls the work factors, so share one budget across all KDF calls.

use super::{certificate, public_key, Identity};
use cms::{content_info::ContentInfo, encrypted_data::EncryptedData};
use pkcs12::{
    kdf::{derive_key_utf8, Pkcs12KeyType},
    pbe_params::EncryptedPrivateKeyInfo,
    BagType, CertBag, MacData, Pfx, PKCS_12_X509_CERT_OID,
};
use pkcs8::{
    pkcs5::pbes2::{self, EncryptionScheme, Pbkdf2Prf},
    DecodePrivateKey,
};
use ring::hmac;
use rsa::{
    sha2::{Sha256, Sha384, Sha512},
    PrivateKey,
};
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
    let mut import = Import::new(passphrase);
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

impl<'a> Import<'a> {
    fn new(passphrase: &'a str) -> Self {
        Self {
            passphrase,
            remaining: 4_000_000,
            key: None,
            certs: Vec::new(),
        }
    }

    // The supported MAC and AES key lengths require just one KDF output block.
    fn charge(&mut self, iterations: u32) -> Option<()> {
        if iterations == 0 {
            return None;
        }
        self.remaining = self.remaining.checked_sub(iterations)?;
        Some(())
    }

    fn authenticate(&mut self, data: &[u8], mac: &MacData) -> Option<()> {
        type Derive = fn(&str, &[u8], Pkcs12KeyType, i32, usize) -> x509_cert::der::Result<Vec<u8>>;
        self.charge(mac.iterations.try_into().ok()?)?;
        let (alg, derive): (_, Derive) = match mac.mac.algorithm.oid {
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
        // Both encrypted safes and shrouded keys pass through this allowlist.
        // Reject other algorithms before processing their parameters or deriving keys.
        if alg.oid != pbes2::PBES2_OID {
            return None;
        }
        let pbe: pbes2::Parameters = alg.parameters.as_ref()?.decode_as().ok()?;
        let kdf = pbe.kdf.pbkdf2()?;
        if !matches!(
            kdf.prf,
            Pbkdf2Prf::HmacWithSha256 | Pbkdf2Prf::HmacWithSha384 | Pbkdf2Prf::HmacWithSha512
        ) || !matches!(
            pbe.encryption,
            EncryptionScheme::Aes128Cbc { .. }
                | EncryptionScheme::Aes192Cbc { .. }
                | EncryptionScheme::Aes256Cbc { .. }
        ) {
            return None;
        }
        self.charge(kdf.iteration_count)?;
        let mut plain = Zeroizing::new(data.to_vec());
        let len = pbe
            .decrypt_in_place(self.passphrase.as_bytes(), &mut plain)
            .ok()?
            .len();
        plain.truncate(len);
        Some(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x509_cert::der::{asn1::OctetString, Any};

    fn parameters(prf: Pbkdf2Prf, encryption: EncryptionScheme) -> pbes2::Parameters {
        let mut kdf = pbes2::Pbkdf2Params::hmac_sha256(1024, &rand::random::<[u8; 16]>()).unwrap();
        kdf.prf = prf;
        pbes2::Parameters {
            kdf: kdf.into(),
            encryption,
        }
    }

    #[test]
    fn aes_cbc_and_sha2_profiles_decrypt_and_share_the_iteration_limit() {
        let passphrase = rand::random::<u128>().to_string();
        let mut import = Import::new(&passphrase);
        import.remaining = 3 * 1024;
        let data = rand::random::<[u8; 21]>();
        for (prf, encryption) in [
            (
                Pbkdf2Prf::HmacWithSha256,
                EncryptionScheme::Aes128Cbc { iv: rand::random() },
            ),
            (
                Pbkdf2Prf::HmacWithSha384,
                EncryptionScheme::Aes192Cbc { iv: rand::random() },
            ),
            (
                Pbkdf2Prf::HmacWithSha512,
                EncryptionScheme::Aes256Cbc { iv: rand::random() },
            ),
        ] {
            let params = parameters(prf, encryption);
            let alg = AlgorithmIdentifier {
                oid: pbes2::PBES2_OID,
                parameters: Some(Any::encode_from(&params).unwrap()),
            };
            let encrypted = params.encrypt(passphrase.as_bytes(), &data).unwrap();
            let plain = import.decrypt(&alg, &encrypted).unwrap();
            assert_eq!(plain.as_slice(), data.as_slice());
        }
        assert_eq!(import.remaining, 0);
        assert!(import.charge(1).is_none());
    }

    #[test]
    fn unsupported_protection_is_rejected_before_key_derivation() {
        let passphrase = rand::random::<u128>().to_string();
        let mut import = Import::new(&passphrase);
        let budget = import.remaining;
        let ciphertext = rand::random::<[u8; 32]>();
        let mut reject = |oid, params| {
            let alg = AlgorithmIdentifier {
                oid,
                parameters: Some(params),
            };
            assert!(import.decrypt(&alg, &ciphertext).is_none());
            assert_eq!(import.remaining, budget);
        };

        // Only encode identifiers and salt/rounds. Never instantiate a legacy cipher.
        let legacy = pkcs12::pbe_params::Pkcs12PbeParams {
            salt: OctetString::new(rand::random::<[u8; 16]>()).unwrap(),
            iterations: 1024,
        };
        for oid in [
            pkcs12::PKCS_12_PBE_WITH_SHAAND3_KEY_TRIPLE_DES_CBC,
            pkcs12::PKCS_12_PBE_WITH_SHAAND128_BIT_RC2_CBC,
            pkcs12::PKCS_12_PBEWITH_SHAAND40_BIT_RC2_CBC,
        ] {
            reject(oid, Any::encode_from(&legacy).unwrap());
        }

        for params in [
            parameters(
                Pbkdf2Prf::HmacWithSha224,
                EncryptionScheme::Aes256Cbc { iv: rand::random() },
            ),
            parameters(
                Pbkdf2Prf::HmacWithSha256,
                EncryptionScheme::Aes256Gcm {
                    nonce: rand::random(),
                },
            ),
        ] {
            reject(pbes2::PBES2_OID, Any::encode_from(&params).unwrap());
        }
    }
}
