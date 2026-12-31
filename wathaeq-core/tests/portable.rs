// SPDX-License-Identifier: MPL-2.0
#![cfg(not(target_arch = "wasm32"))]
use cms::{
    content_info::{CmsVersion, ContentInfo},
    encrypted_data::EncryptedData,
    enveloped_data::EncryptedContentInfo,
};
use pkcs12::{
    kdf::{derive_key_utf8, Pkcs12KeyType},
    pbe_params::EncryptedPrivateKeyInfo,
    pfx::Version,
    BagType, CertBag, DigestInfo, MacData, Pfx, SafeBag, PKCS_12_X509_CERT_OID,
};
use pkcs8::{pkcs5::pbes2, EncodePrivateKey, LineEnding};
use ring::hmac;
use rsa::{pkcs1::EncodeRsaPrivateKey, pkcs1v15::SigningKey, sha2::Sha256, PrivateKey};
use std::{
    io::{Cursor, Read},
    sync::atomic::AtomicBool,
};
use wathaeq_core::{
    archive::{self, Check, Validator},
    create,
    export::{export_office, OfficeFormat},
    recipients::{recipient_ids, Identity, Recipient},
    Allowed, Document, EditSession, Error, Limits, PageSize,
};
use x509_cert::{
    builder::{self, profile::BuilderProfile, Builder, CertificateBuilder},
    der::{
        asn1::OctetString,
        oid::db::{rfc5911, rfc5912},
        Any, Encode, EncodePem,
    },
    ext::{
        pkix::{KeyUsage, KeyUsages},
        Extension,
    },
    name::Name,
    serial_number::SerialNumber,
    spki::SubjectPublicKeyInfoRef,
    time::Validity,
    AlgorithmIdentifier, Certificate, SubjectPublicKeyInfo, TbsCertificate,
};
use zip::ZipArchive;

struct SelfSigned(Name);

impl BuilderProfile for SelfSigned {
    fn get_issuer(&self, subject: &Name) -> Name {
        subject.clone()
    }

    fn get_subject(&self) -> Name {
        self.0.clone()
    }

    fn build_extensions(
        &self,
        _: SubjectPublicKeyInfoRef<'_>,
        _: SubjectPublicKeyInfoRef<'_>,
        _: &TbsCertificate,
    ) -> builder::Result<Vec<Extension>> {
        Ok(Vec::new())
    }
}

fn issue(key: &PrivateKey, name: &str, serial: u32, usage: KeyUsages) -> Certificate {
    let profile = SelfSigned(format!("CN={name}").parse().unwrap());
    let validity = Validity::from_now(std::time::Duration::from_secs(604_800)).unwrap();
    let public = SubjectPublicKeyInfo::from_key(&key.to_public_key()).unwrap();
    let mut builder =
        CertificateBuilder::new(profile, SerialNumber::from(serial), validity, public).unwrap();
    builder.add_extension(&KeyUsage(usage.into())).unwrap();
    builder
        .build(&SigningKey::<Sha256>::new(key.clone()))
        .unwrap()
}

fn pair(name: &str, serial: u32) -> (PrivateKey, Certificate) {
    let key = PrivateKey::new(&mut rand::rng(), 2048).unwrap();
    let cert = issue(&key, name, serial, KeyUsages::KeyEncipherment);
    (key, cert)
}

// The test PFX contains an encrypted certificate safe and a separately
// encrypted PKCS#8 key bag. Each encryption gets a fresh salt and IV.
fn encrypt_pfx(data: &[u8], passphrase: &str) -> (AlgorithmIdentifier, OctetString) {
    let params = pbes2::Parameters::generate_pbkdf2_sha256_aes256cbc(
        2048,
        &rand::random::<[u8; 16]>(),
        rand::random(),
    )
    .unwrap();
    let encrypted = params.encrypt(passphrase.as_bytes(), data).unwrap();
    (
        AlgorithmIdentifier {
            oid: pbes2::PBES2_OID,
            parameters: Some(Any::encode_from(&params).unwrap()),
        },
        OctetString::new(encrypted).unwrap(),
    )
}

fn data_safe(bytes: Vec<u8>) -> ContentInfo {
    ContentInfo {
        content_type: rfc5911::ID_DATA,
        content: Any::encode_from(&OctetString::new(bytes).unwrap()).unwrap(),
    }
}

fn pfx_identity(
    key: &PrivateKey,
    certs: &[&Certificate],
    passphrase: &str,
    key_count: usize,
) -> Pfx {
    let cert_bags: Vec<_> = certs
        .iter()
        .map(|cert| SafeBag {
            bag_id: BagType::Cert.into(),
            bag_value: CertBag {
                cert_id: PKCS_12_X509_CERT_OID,
                cert_value: OctetString::new(cert.to_der().unwrap()).unwrap(),
            }
            .to_der()
            .unwrap(),
            bag_attributes: None,
        })
        .collect();
    let (content_enc_alg, encrypted) = encrypt_pfx(&cert_bags.to_der().unwrap(), passphrase);
    let cert_safe = ContentInfo {
        content_type: rfc5911::ID_ENCRYPTED_DATA,
        content: Any::encode_from(&EncryptedData {
            version: CmsVersion::V0,
            enc_content_info: EncryptedContentInfo {
                content_type: rfc5911::ID_DATA,
                content_enc_alg,
                encrypted_content: Some(encrypted),
            },
            unprotected_attrs: None,
        })
        .unwrap(),
    };
    let (encryption_algorithm, encrypted_data) =
        encrypt_pfx(key.to_pkcs8_der().unwrap().as_bytes(), passphrase);
    let shrouded = SafeBag {
        bag_id: BagType::Pkcs8.into(),
        bag_value: EncryptedPrivateKeyInfo {
            encryption_algorithm,
            encrypted_data,
        }
        .to_der()
        .unwrap(),
        bag_attributes: None,
    };
    let key_safe = data_safe(vec![shrouded; key_count].to_der().unwrap());
    let bytes = [cert_safe, key_safe].to_der().unwrap();
    let salt = rand::random::<[u8; 16]>();
    let iterations = 2048;
    let mac_key =
        derive_key_utf8::<Sha256>(passphrase, &salt, Pkcs12KeyType::Mac, iterations, 32).unwrap();
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &mac_key), &bytes);
    Pfx {
        version: Version::V3,
        auth_safe: data_safe(bytes),
        mac_data: Some(MacData {
            mac: DigestInfo {
                algorithm: AlgorithmIdentifier {
                    oid: rfc5912::ID_SHA_256,
                    parameters: Some(Any::null()),
                },
                digest: OctetString::new(tag.as_ref()).unwrap(),
            },
            mac_salt: OctetString::new(salt).unwrap(),
            iterations,
        }),
    }
}

fn sample() -> Vec<u8> {
    include_bytes!("../../docs/samples/agreement-ar.pdf").to_vec()
}

#[test]
fn two_independent_identities_and_a_stranger() {
    let limits = Limits::attachment();
    let edit = EditSession::open(sample(), limits).unwrap();
    let (key_a, a) = pair("First", 1);
    let (key_b, b) = pair("Second", 2);
    let (key_c, c) = pair("Other", 3);
    let signing_only = issue(&key_c, "Signing", 4, KeyUsages::DigitalSignature);
    assert!(Recipient::new(&signing_only.to_der().unwrap(), Allowed::default()).is_err());
    let people = [
        Recipient::new(
            &a.to_der().unwrap(),
            Allowed {
                copy: false,
                ..Allowed::default()
            },
        )
        .unwrap(),
        Recipient::new(
            b.to_pem(LineEnding::LF).unwrap().as_bytes(),
            Allowed::default(),
        )
        .unwrap(),
    ];
    assert!(people[0].label().unwrap().contains("First"));
    assert!(edit.save_for_recipients(&[], false).is_err());
    assert!(edit
        .save_for_recipients(&[people[0].clone(), people[0].clone()], false)
        .is_err());
    let bytes = edit.save_for_recipients(&people, false).unwrap();
    let raw = String::from_utf8_lossy(&bytes);
    assert!(
        raw.contains("/Adobe.PubSec") && raw.contains("/adbe.pkcs7.s5") && raw.contains("/AESV3")
    );
    assert!(!raw.contains("/Standard") && !raw.contains("PRIVATE KEY"));
    assert!(matches!(
        Document::open(bytes.clone(), limits),
        Err(Error::CertificateRequired { recipients: 2 })
    ));
    let ids = recipient_ids(&bytes, limits).unwrap();
    assert!(ids[0].contains("First") && ids[1].contains("Second"));
    let empty = String::new();
    let wrong = Identity::read(
        key_c.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes(),
        Some(c.to_pem(LineEnding::LF).unwrap().as_bytes()),
        &empty,
    )
    .unwrap();
    assert!(matches!(
        Document::open_with_identity(bytes.clone(), &wrong, limits),
        Err(Error::CertificateRequired { .. })
    ));
    let certificate_first = [
        a.to_pem(LineEnding::CRLF).unwrap().as_bytes(),
        key_a.to_pkcs1_pem(LineEnding::CRLF).unwrap().as_bytes(),
    ]
    .concat();
    assert!(Identity::read(&certificate_first, None, &empty).is_ok());
    let pem = key_a.to_pkcs8_pem(LineEnding::LF).unwrap();
    assert!(Identity::read(pem.as_bytes(), Some(&c.to_der().unwrap()), &empty).is_err());
    let identity = Identity::read(pem.as_bytes(), Some(&a.to_der().unwrap()), &empty).unwrap();
    let doc = Document::open_with_identity(bytes.clone(), &identity, limits).unwrap();
    assert_eq!(
        doc.page_text(0).unwrap().text,
        edit.base_document().page_text(0).unwrap().text
    );
    assert!(doc.security_report().encryption.encrypted);
    assert!(export_office(&doc, OfficeFormat::Word).is_err());
    assert!(matches!(
        archive::check(&doc, &AtomicBool::default()),
        Check::Violations(_)
    ));
    let passphrase = rand::random::<u128>().to_string();
    let encrypted_pem = key_a
        .to_pkcs8_encrypted_pem(passphrase.as_bytes(), LineEnding::LF)
        .unwrap();
    let bundle = [
        encrypted_pem.as_bytes(),
        a.to_pem(LineEnding::LF).unwrap().as_bytes(),
    ]
    .concat();
    assert!(Identity::read(&bundle, None, &empty).is_err());
    assert!(Identity::read(&bundle, None, &passphrase).is_ok());
    let restricted = EditSession::from_document(doc.into(), bytes.clone());
    assert!(restricted.recovery_bytes(None).is_err());
    assert!(restricted.save_for_recipients(&people, true).is_err());
    let mut pfx = pfx_identity(&key_b, &[&a, &b], &passphrase, 1);
    let encoded = pfx.to_der().unwrap();
    assert!(Identity::read(&encoded, None, &empty).is_err());
    let identity = Identity::read(&encoded, None, &passphrase).unwrap();
    let reject = |pfx: &Pfx| {
        assert!(Identity::read(&pfx.to_der().unwrap(), None, &passphrase).is_err());
    };
    reject(&pfx_identity(&key_b, &[&a], &passphrase, 1));
    reject(&pfx_identity(&key_b, &[&b], &passphrase, 2));
    pfx.mac_data.as_mut().unwrap().iterations = i32::MAX;
    reject(&pfx);
    pfx.mac_data.as_mut().unwrap().iterations = 2048;
    pfx.mac_data.as_mut().unwrap().mac.digest =
        OctetString::new(rand::random::<[u8; 32]>()).unwrap();
    reject(&pfx);
    pfx.mac_data = None;
    reject(&pfx);
    let doc = Document::open_with_identity(bytes, &identity, limits).unwrap();
    assert!(doc.security_report().encryption.binding().is_none());
    assert_eq!(doc.page_count(), edit.page_count());
    assert_eq!(
        doc.page_text(0).unwrap().text,
        edit.base_document().page_text(0).unwrap().text
    );
}

fn part(zip: &mut ZipArchive<Cursor<Vec<u8>>>, path: &str) -> String {
    let mut xml = String::new();
    zip.by_name(path).unwrap().read_to_string(&mut xml).unwrap();
    roxmltree::Document::parse(&xml).unwrap();
    xml
}

#[test]
fn arabic_office_packages_are_editable_and_all_xml_is_well_formed() {
    let limits = Limits::attachment();
    let mut edit = EditSession::open(sample(), limits).unwrap();
    let picture = wathaeq_core::encode_png(3, 2, &[128; 24]).unwrap();
    edit.insert_image_page(1, &picture, PageSize::A4, 24.)
        .unwrap();
    let doc = edit.live_document().unwrap();
    for format in [
        OfficeFormat::Word,
        OfficeFormat::Excel,
        OfficeFormat::PowerPoint,
    ] {
        let out = export_office(&doc, format).unwrap();
        let mut zip = ZipArchive::new(Cursor::new(out)).unwrap();
        for i in 0..zip.len() {
            let mut f = zip.by_index(i).unwrap();
            let name = f.name().unwrap().into_owned();
            if name.ends_with(".xml") || name.ends_with(".rels") {
                let mut xml = String::new();
                f.read_to_string(&mut xml).unwrap();
                roxmltree::Document::parse(&xml).unwrap();
                assert!(!xml.contains("TargetMode=\"External\""));
            }
        }
        assert!(part(&mut zip, "_rels/.rels").contains("officeDocument"));
        match format {
            OfficeFormat::Word => {
                let body = part(&mut zip, "word/document.xml");
                assert!(body.contains("<w:bidi/>") && body.contains("<w:rtl/>"));
                assert!(body.contains("<w:drawing>") && !body.contains("txbxContent"));
            }
            OfficeFormat::Excel => {
                assert!(part(&mut zip, "xl/worksheets/sheet1.xml").contains("rightToLeft=\"1\""));
                assert!(part(&mut zip, "xl/sharedStrings.xml").contains("<si>"));
            }
            OfficeFormat::PowerPoint => {
                assert!(part(&mut zip, "ppt/slides/slide1.xml").contains("rtl=\"1\""));
                assert!(part(&mut zip, "ppt/slides/slide2.xml").contains("<p:pic>"));
                let content = part(&mut zip, "ppt/presentation.xml");
                assert_eq!(content.matches("<p:sldId ").count(), doc.page_count());
            }
        }
    }
}

#[test]
fn pdfa_corpus_conversion_and_missing_metadata() {
    let limits = Limits::attachment();
    let stop = AtomicBool::default();
    let good = Document::open(include_bytes!("data/verapdf-pass.pdf").to_vec(), limits).unwrap();
    let bad = Document::open(include_bytes!("data/verapdf-fail.pdf").to_vec(), limits).unwrap();
    let edit = EditSession::open(create::blank(2, PageSize::A4, limits).unwrap(), limits).unwrap();
    assert!(matches!(
        archive::check(edit.base_document(), &stop),
        Check::Violations(_)
    ));
    // The jar that was named has to be used, and without one the app checks alone.
    assert_eq!(
        archive::verapdf_available(),
        std::env::var_os("WATHAEQ_VERAPDF_JAR").is_some()
    );
    let expected = if archive::verapdf_available() {
        Validator::VeraPdf
    } else {
        Validator::BuiltIn
    };
    let intent =
        Document::open(include_bytes!("data/verapdf-1b-pass.pdf").to_vec(), limits).unwrap();
    let transparency =
        Document::open(include_bytes!("data/verapdf-1b-fail.pdf").to_vec(), limits).unwrap();
    for check in [archive::check, archive::validate_builtin] {
        assert_eq!(check(&intent, &stop), Check::Passed("1b".into()));
        assert!(
            matches!(check(&transparency, &stop), Check::Violations(rules) if rules.iter().any(|s| s.contains("6.4")))
        );
        assert_eq!(check(&good, &stop), Check::Passed("2b".into()));
        assert!(
            matches!(check(&bad, &stop), Check::Violations(v) if v.iter().any(|s| s.contains("6.2.11.3.1")))
        );
    }
    assert_eq!(archive::validate(&good, &stop).by, expected);
    let archive = archive::convert(&edit, false, &stop, &|_, _| unreachable!()).unwrap();
    assert!(!archive.rendered);
    assert_eq!(archive.by, expected);
    // Same-length XMP edits leave all xref offsets intact on these text-free pages.
    for (part, level, profile) in [(b'2', b'U', "2u"), (b'3', b'B', "3b"), (b'3', b'U', "3u")] {
        let mut data = archive.bytes.clone();
        for (tag, value) in [("<pdfaid:part>", part), ("<pdfaid:conformance>", level)] {
            let start = data
                .windows(tag.len())
                .position(|v| v == tag.as_bytes())
                .unwrap();
            data[start + tag.len()] = value;
        }
        let file = Document::open(data, limits).unwrap();
        assert_eq!(archive::check(&file, &stop), Check::Passed(profile.into()));
        assert_eq!(
            archive::validate_builtin(&file, &stop),
            Check::Passed(profile.into())
        );
    }
    let doc = Document::open(archive.bytes, limits).unwrap();
    assert_eq!(doc.page_count(), 2);
    assert_eq!(archive::check(&doc, &stop), Check::Passed("2b".into()));
    assert!(!matches!(
        archive::check(&good, &AtomicBool::new(true)),
        Check::Passed(_)
    ));
}
