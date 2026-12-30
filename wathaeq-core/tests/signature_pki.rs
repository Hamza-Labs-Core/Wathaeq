// SPDX-License-Identifier: MPL-2.0
//! Offline trust, timestamps and revocation, with a small authority made for each test.
//!
//! The certificates, lists and tokens are written by hand, with fixed dates, so that the tests
//! say the same on every computer and in every year until 2049.
#![cfg(not(target_arch = "wasm32"))]

use ring::{
    digest,
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING},
};
use wathaeq_core::signature::*;
use wathaeq_core::Limits;
use VerificationStatus::{Indeterminate, Invalid, NotChecked, Unsupported, Valid};

// ---- DER -----------------------------------------------------------------------------------

fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match body.len() {
        n @ 0..=127 => out.push(n as u8),
        n @ 128..=255 => out.extend([0x81, n as u8]),
        n => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend(body);
    out
}
fn seq(parts: &[&[u8]]) -> Vec<u8> {
    der(0x30, &parts.concat())
}
/// SET OF, sorted as DER wants it.
fn set(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut parts = parts.to_vec();
    parts.sort();
    der(0x31, &parts.concat())
}
fn int(n: u8) -> Vec<u8> {
    der(2, &[n])
}
fn octets(body: &[u8]) -> Vec<u8> {
    der(4, body)
}
fn bits(body: &[u8]) -> Vec<u8> {
    der(3, &[&[0], body].concat())
}
fn within(n: u8, body: &[u8]) -> Vec<u8> {
    der(0xA0 | n, body)
}
fn oid(id: &str) -> Vec<u8> {
    let mut arcs = id.split('.').map(|n| n.parse::<u64>().unwrap());
    let mut body = vec![(arcs.next().unwrap() * 40 + arcs.next().unwrap()) as u8];
    for arc in arcs {
        let mut bytes = vec![(arc & 127) as u8];
        let mut rest = arc >> 7;
        while rest > 0 {
            bytes.insert(0, (rest & 127) as u8 | 128);
            rest >>= 7;
        }
        body.extend(bytes);
    }
    der(6, &body)
}
/// `YYYYMMDDhhmmss`, as UTCTime.
fn time(at: &str) -> Vec<u8> {
    der(23, format!("{}Z", &at[2..]).as_bytes())
}
fn long_time(at: &str) -> Vec<u8> {
    der(24, format!("{at}Z").as_bytes())
}
fn sha(body: &[u8]) -> Vec<u8> {
    digest::digest(&digest::SHA256, body).as_ref().to_vec()
}
fn sha1(body: &[u8]) -> Vec<u8> {
    let sha1 = &digest::SHA1_FOR_LEGACY_USE_ONLY;
    digest::digest(sha1, body).as_ref().to_vec()
}

const DATA: &str = "1.2.840.113549.1.7.1";
const TST_INFO: &str = "1.2.840.113549.1.9.16.1.4";
const TIME_STAMPING: &str = "1.3.6.1.5.5.7.3.8";
const OCSP_SIGNING: &str = "1.3.6.1.5.5.7.3.9";
const START: &str = "20230101000000";
const SIGNED: &str = "20240601120000";
const LATER: &str = "20240602120000";
const ENDED: &str = "20241231000000";
const END: &str = "20491231000000";

fn sha256() -> Vec<u8> {
    seq(&[&oid("2.16.840.1.101.3.4.2.1"), &der(5, &[])])
}
fn ecdsa() -> Vec<u8> {
    seq(&[&oid("1.2.840.10045.4.3.2")])
}

// ---- A small authority ---------------------------------------------------------------------

struct Id {
    key: EcdsaKeyPair,
    name: Vec<u8>,
    serial: u8,
    cert: Vec<u8>,
}

impl Id {
    fn sign(&self, message: &[u8]) -> Vec<u8> {
        let rng = SystemRandom::new();
        self.key.sign(&rng, message).unwrap().as_ref().to_vec()
    }
    /// `SEQUENCE { body, algorithm, signature }`
    fn seal(&self, body: &[u8]) -> Vec<u8> {
        seq(&[body, &ecdsa(), &bits(&self.sign(body))])
    }
    fn point(&self) -> &[u8] {
        self.key.public_key().as_ref()
    }
}

fn extension(id: &str, critical: bool, value: &[u8]) -> Vec<u8> {
    let critical = if critical { der(1, &[255]) } else { vec![] };
    seq(&[&oid(id), &critical, &octets(value)])
}
fn usage(flags: u8) -> Vec<u8> {
    extension("2.5.29.15", true, &der(3, &[0, flags]))
}
fn purpose(id: &str) -> Vec<u8> {
    extension("2.5.29.37", true, &seq(&[&oid(id)]))
}

fn issue(cn: &str, by: Option<&Id>, serial: u8, until: &str, extensions: &[Vec<u8>]) -> Id {
    let rng = SystemRandom::new();
    let algorithm = &ECDSA_P256_SHA256_ASN1_SIGNING;
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(algorithm, &rng).unwrap();
    let key = EcdsaKeyPair::from_pkcs8(algorithm, pkcs8.as_ref(), &rng).unwrap();
    let common = seq(&[&oid("2.5.4.3"), &der(12, cn.as_bytes())]);
    let name = seq(&[&der(0x31, &common)]);
    let mut id = Id {
        key,
        name,
        serial,
        cert: vec![],
    };
    let curve = seq(&[&oid("1.2.840.10045.2.1"), &oid("1.2.840.10045.3.1.7")]);
    let body = seq(&[
        &within(0, &int(2)),
        &int(serial),
        &ecdsa(),
        by.map_or(&id.name, |by| &by.name),
        &seq(&[&time(START), &time(until)]),
        &id.name,
        &seq(&[&curve, &bits(id.point())]),
        &within(3, &der(0x30, &extensions.concat())),
    ]);
    id.cert = by.unwrap_or(&id).seal(&body);
    id
}

fn authority(cn: &str, by: Option<&Id>, serial: u8) -> Id {
    let ca = extension("2.5.29.19", true, &seq(&[&der(1, &[255])]));
    issue(cn, by, serial, END, &[ca, usage(0x06)])
}

struct World {
    root: Id,
    signer: Id,
    tsa: Id,
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        Self::until(END)
    }
    fn until(end: &str) -> Self {
        let root = authority("Test Root", None, 1);
        let signer = issue("Test Signer", Some(&root), 2, end, &[usage(0x80)]);
        let tsa = issue(
            "Test Clock",
            Some(&root),
            3,
            END,
            &[usage(0x80), purpose(TIME_STAMPING)],
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("root.pem"), pem(&root.cert)).unwrap();
        Self {
            root,
            signer,
            tsa,
            dir,
        }
    }
    fn check(&self, pdf: &Pdf) -> StructuredVerificationReport {
        verify_offline(&pdf.bytes, Some(&self.dir.path().join("root.pem"))).unwrap()
    }
    /// The first signature of a document, and what is shown about it.
    fn first(&self, pdf: &Pdf) -> (RevisionSignatureReport, SignatureDetails) {
        let report = self.check(pdf);
        (
            report.document.signatures[0].clone(),
            report.details[0].clone(),
        )
    }
    fn signed(&self) -> Pdf {
        Pdf::signed(|digest| cms(&self.signer, digest, &[], &[]))
    }
    fn stamped(&self) -> Pdf {
        Pdf::signed(|digest| {
            cms(
                &self.signer,
                digest,
                &[],
                &[&|s| token(&self.tsa, s, SIGNED)],
            )
        })
    }
    fn clean_list(&self) -> Vec<u8> {
        crl(&self.root, LATER, Some(END), &[])
    }
}

fn pem(cert: &[u8]) -> String {
    const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for three in cert.chunks(3) {
        let n = three
            .iter()
            .chain([0, 0].iter())
            .take(3)
            .fold(0u32, |n, b| (n << 8) | u32::from(*b));
        for i in 0..4 {
            if i <= three.len() {
                text.push(LETTERS[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                text.push('=');
            }
        }
    }
    let lines: Vec<_> = text
        .as_bytes()
        .chunks(64)
        .map(|l| std::str::from_utf8(l).unwrap())
        .collect();
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        lines.join("\n")
    )
}

// ---- What signs, stamps and revokes --------------------------------------------------------

/// An unsigned attribute that is made from the signature value.
type Stamp<'a> = &'a dyn Fn(&[u8]) -> Vec<u8>;

fn attribute(id: &str, value: &[u8]) -> Vec<u8> {
    seq(&[&oid(id), &der(0x31, value)])
}
const ESS_V2: &str = "1.2.840.113549.1.9.16.2.47";
const ARCHIVAL: &str = "1.2.840.113583.1.1.8";

/// What a CMS carries apart from its signature.
#[derive(Default)]
struct Extra<'a> {
    certs: &'a [&'a [u8]],
    crls: &'a [Vec<u8>],
    stamps: &'a [Stamp<'a>],
    /// Signed attributes in place of the one that names the certificate.
    attributes: Option<Vec<Vec<u8>>>,
    /// Leaves the certificate of the signer out.
    bare: bool,
    /// Names a hash that nobody here knows.
    unknown_hash: bool,
}

fn signed_data(
    id: &Id,
    kind: &str,
    content: Option<&[u8]>,
    digest: &[u8],
    extra: Extra<'_>,
) -> Vec<u8> {
    let Extra {
        certs: more,
        crls,
        stamps,
        attributes,
        bare,
        unknown_hash,
    } = extra;
    let hash = if unknown_hash {
        seq(&[&oid("2.16.840.1.101.3.4.2.99"), &der(5, &[])])
    } else {
        sha256()
    };
    let ess = seq(&[&seq(&[&seq(&[&octets(&sha(&id.cert))])])]);
    let mut attributes = attributes.unwrap_or_else(|| vec![attribute(ESS_V2, &ess)]);
    attributes.extend([
        attribute("1.2.840.113549.1.9.3", &oid(kind)),
        attribute("1.2.840.113549.1.9.4", &octets(digest)),
    ]);
    attributes.sort();
    let attributes = attributes.concat();
    let value = id.sign(&der(0x31, &attributes));
    let unsigned: Vec<u8> = stamps
        .iter()
        .flat_map(|stamp| attribute("1.2.840.113549.1.9.16.2.14", &stamp(&value)))
        .collect();
    let unsigned = if unsigned.is_empty() {
        vec![]
    } else {
        within(1, &unsigned)
    };
    let issuer = issuer_of(&id.cert);
    let signer = seq(&[
        &int(1),
        &seq(&[&issuer, &int(id.serial)]),
        &hash,
        &within(0, &attributes),
        &ecdsa(),
        &octets(&value),
        &unsigned,
    ]);
    let content = content.map_or(vec![], |c| within(0, &octets(c)));
    let own = [id.cert.as_slice()];
    let own = if bare { &own[..0] } else { &own[..] };
    let certs = [own, more].concat().concat();
    let crls = if crls.is_empty() {
        vec![]
    } else {
        within(1, &crls.concat())
    };
    let body = seq(&[
        &int(if kind == DATA { 1 } else { 3 }),
        &set(&[hash]),
        &seq(&[&oid(kind), &content]),
        &within(0, &certs),
        &crls,
        &der(0x31, &signer),
    ]);
    seq(&[&oid("1.2.840.113549.1.7.2"), &within(0, &body)])
}

/// The issuer's name, read back from a certificate that this file wrote.
fn issuer_of(cert: &[u8]) -> Vec<u8> {
    fn next(raw: &[u8]) -> (&[u8], &[u8], &[u8]) {
        let (head, len) = match raw[1] {
            0x81 => (3, usize::from(raw[2])),
            0x82 => (4, (usize::from(raw[2]) << 8) | usize::from(raw[3])),
            n => (2, usize::from(n)),
        };
        (
            &raw[..head + len],
            &raw[head..head + len],
            &raw[head + len..],
        )
    }
    let body = next(next(cert).1).1;
    let mut rest = body;
    for _ in 0..3 {
        rest = next(rest).2;
    }
    next(rest).0.to_vec()
}

fn cms(id: &Id, digest: &[u8], more: &[&[u8]], stamps: &[Stamp<'_>]) -> Vec<u8> {
    let extra = Extra {
        certs: more,
        stamps,
        ..Extra::default()
    };
    signed_data(id, DATA, None, digest, extra)
}

/// An RFC 3161 token about `signed`.
fn token(tsa: &Id, signed: &[u8], at: &str) -> Vec<u8> {
    token_for(tsa, &sha(signed), at)
}
fn token_for(tsa: &Id, imprint: &[u8], at: &str) -> Vec<u8> {
    token_of(tsa, imprint, &[int(9), long_time(at)], Extra::default())
}
/// A token with these fields after the imprint: the number, the time and what may follow.
fn token_of(tsa: &Id, imprint: &[u8], fields: &[Vec<u8>], extra: Extra<'_>) -> Vec<u8> {
    let info = seq(&[
        &int(1),
        &oid("1.2.3.4"),
        &seq(&[&sha256(), &octets(imprint)]),
        &fields.concat(),
    ]);
    signed_data(tsa, TST_INFO, Some(&info), &sha(&info), extra)
}
/// A proper token whose imprint names a hash that nobody here knows.
fn token_with_unknown_hash(tsa: &Id, signed: &[u8], parameters: &[u8]) -> Vec<u8> {
    let unknown = seq(&[&oid("2.16.840.1.101.3.4.2.99"), parameters]);
    let info = seq(&[
        &int(1),
        &oid("1.2.3.4"),
        &seq(&[&unknown, &octets(&sha(signed))]),
        &int(9),
        &long_time(SIGNED),
    ]);
    signed_data(tsa, TST_INFO, Some(&info), &sha(&info), Extra::default())
}

fn crl(by: &Id, from: &str, until: Option<&str>, revoked: &[(u8, &str)]) -> Vec<u8> {
    let entries: Vec<_> = revoked
        .iter()
        .map(|(serial, at)| seq(&[&int(*serial), &time(at)]))
        .collect();
    crl_of(by, from, until, &entries, &[])
}
fn crl_of(
    by: &Id,
    from: &str,
    until: Option<&str>,
    entries: &[Vec<u8>],
    extensions: &[Vec<u8>],
) -> Vec<u8> {
    let entries = if entries.is_empty() {
        vec![]
    } else {
        der(0x30, &entries.concat())
    };
    let extensions = if extensions.is_empty() {
        vec![]
    } else {
        within(0, &der(0x30, &extensions.concat()))
    };
    let until = until.map_or(vec![], time);
    by.seal(&seq(&[
        &int(1),
        &ecdsa(),
        &by.name,
        &time(from),
        &until,
        &entries,
        &extensions,
    ]))
}

const GOOD: &[u8] = &[0x80, 0];
const UNKNOWN: &[u8] = &[0x82, 0];

/// An OCSP response by `by` about the certificate that `issuer` gave this number.
fn ocsp(by: &Id, issuer: &Id, serial: u8, status: &[u8], from: &str, until: &str) -> Vec<u8> {
    let id = about(issuer, &int(serial));
    let answer = seq(&[&id, status, &long_time(from), &within(0, &long_time(until))]);
    ocsp_of(by, &long_time(from), &[answer])
}
/// The CertID of the certificate that `issuer` gave this number. What follows the number in
/// `serial` comes after it.
fn about(issuer: &Id, serial: &[u8]) -> Vec<u8> {
    seq(&[
        &seq(&[&oid("1.3.14.3.2.26"), &der(5, &[])]),
        &octets(&sha1(&issuer.name)),
        &octets(&sha1(issuer.point())),
        serial,
    ])
}
fn ocsp_of(by: &Id, produced: &[u8], answers: &[Vec<u8>]) -> Vec<u8> {
    let body = seq(&[
        &within(2, &octets(&sha1(by.point()))),
        produced,
        &der(0x30, &answers.concat()),
    ]);
    let basic = seq(&[
        &body,
        &ecdsa(),
        &bits(&by.sign(&body)),
        &within(0, &seq(&[&by.cert])),
    ]);
    let bytes = seq(&[&oid("1.3.6.1.5.5.7.48.1.1"), &octets(&basic)]);
    seq(&[&der(10, &[0]), &within(0, &bytes)])
}

// ---- The document --------------------------------------------------------------------------

const DIGITS: usize = 12_000;
const RANGE: &str = "[0 0000000000 0000000000 0000000000]";
const CATALOG: &str = "/Type /Catalog /Pages 2 0 R /AcroForm 5 0 R";

#[derive(Default)]
struct Pdf {
    bytes: Vec<u8>,
    last: usize,
    size: u32,
    /// The certificates, OCSP answers and lists of the DSS. Each update keeps the earlier ones.
    held: [String; 3],
}

fn stream(body: &[u8]) -> Vec<u8> {
    let mut out = format!("<< /Length {} >>\nstream\n", body.len()).into_bytes();
    out.extend(body);
    out.extend(b"\nendstream");
    out
}
fn signature(extra: &str) -> Vec<u8> {
    let gap = "0".repeat(DIGITS);
    format!("<< {extra} /Contents <{gap}> /ByteRange {RANGE} >>").into_bytes()
}
const APPROVAL: &str = "/Type /Sig /Filter /Adobe.PPKLite /SubFilter /ETSI.CAdES.detached";

impl Pdf {
    fn append(&mut self, objects: &[(u32, Vec<u8>)]) {
        let mut rows = String::new();
        let mut prev = String::new();
        if self.last == 0 {
            self.bytes.extend(b"%PDF-1.7\n");
            rows.push_str("0 1\n0000000000 65535 f \n");
        } else {
            prev = format!("/Prev {}", self.last);
        }
        for (id, body) in objects {
            self.size = self.size.max(id + 1);
            rows.push_str(&format!("{id} 1\n{:010} 00000 n \n", self.bytes.len()));
            self.bytes.extend(format!("{id} 0 obj\n").bytes());
            self.bytes.extend(body);
            self.bytes.extend(b"\nendobj\n");
        }
        self.last = self.bytes.len();
        let (size, last) = (self.size, self.last);
        self.bytes.extend(
            format!("xref\n{rows}trailer\n<< /Root 1 0 R /Size {size} {prev} >>\nstartxref\n{last}\n%%EOF\n")
                .bytes(),
        );
    }

    /// Appends objects with one signature among them, and fills it in.
    fn sign(&mut self, objects: &[(u32, Vec<u8>)], make: impl Fn(&[u8], &[u8]) -> Vec<u8>) {
        let start = self.bytes.len();
        self.append(objects);
        let find = |what: &[u8]| {
            let tail = &self.bytes[start..];
            start + tail.windows(what.len()).position(|w| w == what).unwrap()
        };
        let a = find(b"/Contents <00") + 10;
        let b = a + DIGITS + 2;
        let range = find(RANGE.as_bytes());
        let c = self.bytes.len() - b;
        self.bytes[range..range + RANGE.len()]
            .copy_from_slice(format!("[0 {a:010} {b:010} {c:010}]").as_bytes());
        let signed = [&self.bytes[..a], &self.bytes[b..]].concat();
        let made = make(&sha(&signed), &signed);
        assert!(made.len() * 2 <= DIGITS, "{} bytes", made.len());
        for (i, byte) in made.iter().enumerate() {
            let at = a + 1 + 2 * i;
            self.bytes[at..at + 2].copy_from_slice(format!("{byte:02X}").as_bytes());
        }
    }

    fn signed(make: impl Fn(&[u8]) -> Vec<u8>) -> Self {
        Self::signed_as(APPROVAL, make)
    }
    fn signed_as(kind: &str, make: impl Fn(&[u8]) -> Vec<u8>) -> Self {
        let mut pdf = Self::default();
        let text = |s: &str| s.as_bytes().to_vec();
        let widget = "/Type /Annot /Subtype /Widget /FT /Sig /F 4 /P 3 0 R";
        pdf.sign(
            &[
                (1, format!("<< {CATALOG} >>").into_bytes()),
                (2, text("<< /Type /Pages /Count 1 /Kids [3 0 R] >>")),
                (3, text("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Annots [6 0 R 8 0 R] >>")),
                (4, stream(b"q Q")),
                (5, text("<< /Fields [6 0 R 8 0 R] /SigFlags 3 >>")),
                (6, format!("<< {widget} /T (first) /Rect [10 10 90 40] /V 7 0 R >>").into_bytes()),
                (7, signature(kind)),
                (8, format!("<< {widget} /T (second) /Rect [100 10 190 40] >>").into_bytes()),
            ],
            |digest, _| make(digest),
        );
        pdf
    }

    fn approve(&mut self, make: impl Fn(&[u8]) -> Vec<u8>) {
        let id = self.size;
        let widget = format!("<< /Type /Annot /Subtype /Widget /FT /Sig /F 4 /P 3 0 R /T (second) /Rect [100 10 190 40] /V {id} 0 R >>");
        self.sign(
            &[(8, widget.into_bytes()), (id, signature(APPROVAL))],
            |digest, _| make(digest),
        );
    }

    /// Validation material in a DSS, in a revision of its own.
    fn evidence(&mut self, certs: &[&[u8]], ocsps: &[Vec<u8>], crls: &[Vec<u8>]) {
        let dss = self.size;
        let mut next = dss + 1;
        let mut objects = vec![];
        let mut list = |held: &mut String, items: Vec<&[u8]>| {
            for item in items {
                held.push_str(&format!("{next} 0 R "));
                objects.push((next, stream(item)));
                next += 1;
            }
        };
        let [held_certs, held_ocsps, held_crls] = &mut self.held;
        list(held_certs, certs.to_vec());
        list(held_ocsps, ocsps.iter().map(Vec::as_slice).collect());
        list(held_crls, crls.iter().map(Vec::as_slice).collect());
        let [certs, ocsps, crls] = &self.held;
        let body = format!("<< /Certs [{certs}] /OCSPs [{ocsps}] /CRLs [{crls}] >>");
        objects.push((dss, body.into_bytes()));
        objects.push((1, format!("<< {CATALOG} /DSS {dss} 0 R >>").into_bytes()));
        objects.sort_by_key(|(id, _)| *id);
        self.append(&objects);
    }

    fn doc_timestamp(&mut self, make: impl Fn(&[u8]) -> Vec<u8>) {
        let kind = "/Type /DocTimeStamp /SubFilter /ETSI.RFC3161";
        self.sign(&[(self.size, signature(kind))], |_, signed| make(signed));
    }
}

// ---- Levels --------------------------------------------------------------------------------

#[test]
fn rsa_and_p256_valid_baseline_signatures_detect_bb() {
    use std::process::Command;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    for algorithm in [
        &["rsa:2048"][..],
        &["ec", "-pkeyopt", "ec_paramgen_curve:P-256"],
    ] {
        let made = Command::new("openssl")
            .args([
                "req", "-x509", "-nodes", "-days", "2", "-subj", "/CN=Both", "-newkey",
            ])
            .args(algorithm)
            .args(["-addext", "basicConstraints=critical,CA:FALSE", "-keyout"])
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .status()
            .unwrap();
        assert!(made.success());
        let world = World::new();
        let pdf = world.signed();
        // The authored slot takes a real signature after the first one.
        let bytes = certificate::sign_with(
            pdf.bytes.clone(),
            &cert,
            &key,
            certificate::SignRequest {
                target: certificate::SignatureTarget::Slot(
                    &wathaeq_core::Document::open(pdf.bytes, Limits::standalone())
                        .unwrap()
                        .signature_slots()[1],
                ),
                statement: SignatureStatement::default(),
                appearance: Appearance::default(),
            },
        )
        .unwrap();
        let report = verify_offline(&bytes, None).unwrap().document;
        assert_eq!(report.signatures.len(), 2);
        for s in &report.signatures {
            assert_eq!(s.crypto_integrity, Valid);
            assert_eq!(s.profile, PadesProfile::BB);
            assert_eq!(s.profile.label(), Some("PAdES-B-B"));
            assert_eq!(s.claims.sub_filter.as_deref(), Some("ETSI.CAdES.detached"));
            assert_eq!(s.trusted_time, NotChecked);
            assert!(!s.is_fully_verified());
        }
    }

    // The older format never counts as PAdES, whatever its CMS says.
    let world = World::new();
    let old = APPROVAL.replace("ETSI.CAdES.detached", "adbe.pkcs7.detached");
    let pdf = Pdf::signed_as(&old, |digest| cms(&world.signer, digest, &[], &[]));
    let (s, _) = world.first(&pdf);
    assert_eq!(s.crypto_integrity, Valid);
    assert_eq!(s.current_trust, Valid);
    assert_eq!(s.profile, PadesProfile::Unknown);
}

#[test]
fn embedded_self_signed_root_without_anchor_is_indeterminate() {
    let world = World::new();
    let pdf = Pdf::signed(|digest| cms(&world.signer, digest, &[&world.root.cert], &[]));
    let report = verify_offline(&pdf.bytes, None).unwrap();
    let s = &report.document.signatures[0];
    assert_eq!(s.crypto_integrity, Valid);
    assert!(matches!(s.current_trust, Indeterminate(_)));
    assert!(matches!(s.status(), Indeterminate(_)));
    // The way to the root is shown, and nothing in it is called trusted.
    let chain = &report.details[0].chain;
    assert_eq!(
        chain.iter().map(|c| c.role).collect::<Vec<_>>(),
        [ChainRole::Root, ChainRole::Leaf]
    );
    assert!(chain.iter().all(|c| matches!(c.status, Indeterminate(_))));
    assert_eq!(report.details[0].signer.as_deref(), Some("Test Signer"));
    assert_eq!(world.first(&pdf).0.current_trust, Valid);
}

#[test]
fn trusted_leaf_with_missing_revocation_is_never_fully_verified() {
    let world = World::new();
    for pdf in [world.signed(), world.stamped()] {
        let (s, details) = world.first(&pdf);
        assert_eq!(s.current_trust, Valid);
        assert!(matches!(s.revocation, Indeterminate(_)));
        assert!(matches!(s.status(), Indeterminate(_)));
        assert!(!s.is_fully_verified());
        assert_eq!(details.chain[0].status, Valid);
        assert!(matches!(details.chain[1].status, Indeterminate(_)));
    }
}

#[test]
fn intermediates_need_the_right_to_issue() {
    let world = World::new();
    let middle = authority("Test Middle", Some(&world.root), 4);
    let leaf = issue("Leaf", Some(&middle), 5, END, &[usage(0x80)]);
    let pdf = Pdf::signed(|digest| cms(&leaf, digest, &[&middle.cert], &[]));
    let (s, details) = world.first(&pdf);
    assert_eq!(s.current_trust, Valid);
    assert_eq!(
        details.chain.iter().map(|c| c.role).collect::<Vec<_>>(),
        [ChainRole::Root, ChainRole::Intermediate, ChainRole::Leaf]
    );

    let ca = extension("2.5.29.19", true, &seq(&[&der(1, &[255])]));
    let cannot = issue("No Right", Some(&world.root), 6, END, &[ca, usage(0x80)]);
    let leaf = issue("Leaf", Some(&cannot), 7, END, &[usage(0x80)]);
    let pdf = Pdf::signed(|digest| cms(&leaf, digest, &[&cannot.cert], &[]));
    assert!(matches!(
        world.first(&pdf).0.current_trust,
        Indeterminate(_)
    ));
    // A certificate for websites does not sign documents.
    let web = [usage(0x80), purpose("1.3.6.1.5.5.7.3.1")];
    let web = issue("Web", Some(&world.root), 8, END, &web);
    let pdf = Pdf::signed(|digest| cms(&web, digest, &[], &[]));
    assert!(matches!(
        world.first(&pdf).0.current_trust,
        Indeterminate(_)
    ));
}

#[test]
fn expired_today_with_valid_historical_evidence_follows_policy() {
    let world = World::until(ENDED);
    let mut pdf = world.stamped();
    pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
    let root = world.dir.path().join("root.pem");
    for (policy, valid) in [
        (TrustPolicy::AtTrustedTime, true),
        (TrustPolicy::Current, false),
        (TrustPolicy::Both, false),
    ] {
        let verifier = OfflineVerifier::new(Some(&root)).unwrap();
        let report = verifier.with_policy(policy).check(&pdf.bytes).unwrap();
        let s = &report.document.signatures[0];
        assert!(matches!(s.current_trust, Indeterminate(_)));
        assert_eq!(s.historical_trust, Valid);
        assert_eq!(s.trusted_time, Valid);
        assert_eq!(s.is_fully_verified(), valid, "{policy:?}");
        assert!(!report.details[0].active_now);
    }
    // Without a proven time there is nothing to go back to.
    let mut pdf = world.signed();
    pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
    let (s, _) = world.first(&pdf);
    assert_eq!(s.historical_trust, NotChecked);
    assert!(!s.is_fully_verified());
}

// ---- Time ----------------------------------------------------------------------------------

#[test]
fn wrong_timestamp_imprint_or_unauthorized_tsa_fails_trusted_time() {
    let world = World::new();
    let stranger = authority("Stranger", None, 1);
    let strange_clock = issue(
        "Clock",
        Some(&stranger),
        3,
        END,
        &[usage(0x80), purpose(TIME_STAMPING)],
    );
    let no_clock = issue("No Clock", Some(&world.root), 4, END, &[usage(0x80)]);
    let wrong: Stamp<'_> = &|_| token(&world.tsa, b"something else", SIGNED);
    let unauthorized: Stamp<'_> = &|s| token(&no_clock, s, SIGNED);
    let untrusted: Stamp<'_> = &|s| token(&strange_clock, s, SIGNED);
    let future: Stamp<'_> = &|s| token(&world.tsa, s, "20491001000000");
    let garbage: Stamp<'_> = &|_| seq(&[&int(1)]);
    // These are in order, and say something that is not supported.
    let unsupported_alg: Stamp<'_> = &|s| token_with_unknown_hash(&world.tsa, s, &der(5, &[]));
    let with_parameters: Stamp<'_> = &|s| token_with_unknown_hash(&world.tsa, s, &seq(&[&int(1)]));
    let without_certificate: Stamp<'_> = &|s| {
        let extra = Extra {
            bare: true,
            ..Extra::default()
        };
        token_of(&world.tsa, &sha(s), &[int(9), long_time(SIGNED)], extra)
    };
    for stamp in [unsupported_alg, with_parameters, without_certificate] {
        let pdf = Pdf::signed(|digest| cms(&world.signer, digest, &[], &[stamp]));
        let (s, _) = world.first(&pdf);
        assert!(
            matches!(s.trusted_time, Unsupported(_)),
            "{:?}",
            s.trusted_time
        );
    }
    for (stamp, invalid) in [
        (wrong, true),
        (unauthorized, true),
        (future, true),
        (garbage, true),
        (untrusted, false),
        (unsupported_alg, false),
        (with_parameters, false),
        (without_certificate, false),
    ] {
        let pdf = Pdf::signed(|digest| cms(&world.signer, digest, &[], &[stamp]));
        let (s, details) = world.first(&pdf);
        assert_eq!(s.crypto_integrity, Valid);
        assert_ne!(s.trusted_time, Valid);
        assert_ne!(s.trusted_time, NotChecked);
        assert_eq!(matches!(s.trusted_time, Invalid(_)), invalid);
        assert_eq!(s.historical_trust, NotChecked);
        assert_eq!(s.profile, PadesProfile::BB);
        assert_eq!(details.trusted_time_utc, None);
        assert!(!s.is_fully_verified());
    }
}

#[test]
fn valid_signature_timestamp_promotes_to_bt() {
    let world = World::new();
    let (s, details) = world.first(&world.stamped());
    assert_eq!(s.trusted_time, Valid);
    assert_eq!(s.historical_trust, Valid);
    assert_eq!(s.profile, PadesProfile::BT);
    assert_eq!(
        details.trusted_time_utc.as_deref(),
        Some("2024-06-01 12:00:00")
    );
    assert_eq!(details.timestamp_authority.as_deref(), Some("Test Clock"));
}

#[test]
fn valid_covering_doc_timestamp_provides_trusted_time() {
    let world = World::new();
    let mut pdf = world.signed();
    pdf.doc_timestamp(|signed| token(&world.tsa, signed, LATER));
    let report = world.check(&pdf);
    let [s, stamp] = &report.document.signatures[..] else {
        panic!("two signatures")
    };
    assert_eq!(s.trusted_time, Valid);
    assert_eq!(s.profile, PadesProfile::BT);
    assert_eq!(
        report.details[0].trusted_time_utc.as_deref(),
        Some("2024-06-02 12:00:00")
    );
    assert_eq!(stamp.kind, SignatureKind::DocTimeStamp);
    assert_eq!(stamp.crypto_integrity, Valid);
    assert_eq!(stamp.historical_trust, Valid);
    assert_eq!(stamp.trusted_time, Valid);
    // Nobody says that the clock's own certificate was good.
    assert!(!stamp.is_fully_verified());

    let mut wrong = world.signed();
    wrong.doc_timestamp(|_| token(&world.tsa, b"another file", LATER));
    let report = world.check(&wrong).document;
    assert_eq!(report.signatures[0].trusted_time, NotChecked);
    assert!(matches!(report.signatures[1].crypto_integrity, Invalid(_)));
    assert!(matches!(report.overall, Invalid(_)));

    // One that is damaged is wrong. One with an unknown hash is only unknown.
    for damaged in [true, false] {
        let mut pdf = world.signed();
        pdf.doc_timestamp(|signed| {
            if damaged {
                seq(&[&int(1)])
            } else {
                token_with_unknown_hash(&world.tsa, signed, &[])
            }
        });
        let report = world.check(&pdf).document;
        assert_eq!(report.signatures[0].trusted_time, NotChecked);
        let stamp = &report.signatures[1];
        for status in [&stamp.crypto_integrity, &stamp.trusted_time] {
            assert_eq!(matches!(status, Invalid(_)), damaged, "{status:?}");
            assert_eq!(matches!(status, Unsupported(_)), !damaged, "{status:?}");
        }
    }
}

// ---- Revocation ----------------------------------------------------------------------------

#[test]
fn stale_unknown_or_unrelated_ocsp_is_indeterminate() {
    let world = World::new();
    let (root, signer) = (&world.root, &world.signer);
    let mark = extension("1.3.6.1.5.5.7.48.1.5", false, &der(5, &[]));
    let responder = |purpose_id: &str, serial| {
        let extensions = [usage(0x80), purpose(purpose_id), mark.clone()];
        issue("Responder", Some(root), serial, END, &extensions)
    };
    let allowed = responder(OCSP_SIGNING, 10);
    let not_allowed = responder(TIME_STAMPING, 11);
    let stranger = authority("Test Root", None, 1);
    let clock = ocsp(root, root, world.tsa.serial, GOOD, LATER, END);
    let good = |by: &Id| ocsp(by, root, signer.serial, GOOD, LATER, END);
    for (answer, valid) in [
        (good(root), true),
        (good(&allowed), true),
        (good(&not_allowed), false),
        (good(&stranger), false),
        (ocsp(root, root, signer.serial, UNKNOWN, LATER, END), false),
        (ocsp(root, root, 77, GOOD, LATER, END), false),
        (
            ocsp(root, &stranger, signer.serial, GOOD, LATER, END),
            false,
        ),
        // It ended before the signature was made.
        (
            ocsp(root, root, signer.serial, GOOD, START, "20240101000000"),
            false,
        ),
        // It claims to be from the future.
        (
            ocsp(root, root, signer.serial, GOOD, "20490101000000", END),
            false,
        ),
    ] {
        let mut pdf = world.stamped();
        pdf.evidence(&[&root.cert], &[answer, clock.clone()], &[]);
        let (s, _) = world.first(&pdf);
        assert_eq!(s.is_fully_verified(), valid);
        assert_eq!(matches!(s.revocation, Indeterminate(_)), !valid);
        let level = if valid {
            PadesProfile::BLT
        } else {
            PadesProfile::BT
        };
        assert_eq!(s.profile, level);
    }

    // A list from somebody else, a list that has ended and a changed list say nothing.
    let mut changed = world.clean_list();
    let last = changed.len() - 1;
    changed[last] ^= 1;
    for list in [
        crl(&stranger, LATER, Some(END), &[]),
        crl(root, START, Some("20240101000000"), &[]),
        changed,
    ] {
        let mut pdf = world.stamped();
        pdf.evidence(&[&root.cert, &stranger.cert], &[], &[list]);
        assert!(matches!(world.first(&pdf).0.revocation, Indeterminate(_)));
    }
}

#[test]
fn authenticated_ocsp_or_crl_revocation_before_signing_is_invalid() {
    let world = World::new();
    let (root, serial) = (&world.root, world.signer.serial);
    let early = "20240301000000";
    let revoked = |at: &str| within(1, &long_time(at));
    let clock = crl(root, LATER, Some(END), &[]);
    let answer = ocsp(root, root, serial, &revoked(early), LATER, END);
    let list = crl(root, LATER, Some(END), &[(serial, early)]);
    for (ocsps, crls) in [(vec![answer], vec![clock]), (vec![], vec![list])] {
        let mut pdf = world.stamped();
        pdf.evidence(&[&root.cert], &ocsps, &crls);
        let (s, details) = world.first(&pdf);
        assert!(
            matches!(s.revocation, Invalid(_)),
            "a good list does not hide it"
        );
        assert!(matches!(s.status(), Invalid(_)));
        assert_eq!(s.profile, PadesProfile::BT);
        assert!(matches!(details.chain.last().unwrap().status, Invalid(_)));
    }

    // Revoked after the proven time: the signature was made while it was good.
    let after = crl(
        root,
        "20240801000000",
        Some(END),
        &[(serial, "20240701000000")],
    );
    let mut pdf = world.stamped();
    pdf.evidence(&[&root.cert], &[], std::slice::from_ref(&after));
    assert!(world.first(&pdf).0.is_fully_verified());
    // Without a proven time nobody knows which came first.
    let mut pdf = world.signed();
    pdf.evidence(&[&root.cert], &[], &[after]);
    assert!(!world.first(&pdf).0.is_fully_verified());

    // The clock was revoked and no reason says that its key was safe.
    let clock = crl(root, LATER, Some(END), &[(world.tsa.serial, LATER)]);
    let mut pdf = world.stamped();
    pdf.evidence(&[&root.cert], &[], &[clock]);
    let (s, _) = world.first(&pdf);
    assert!(matches!(s.trusted_time, Invalid(_)));
    assert_eq!(s.profile, PadesProfile::BB);
}

#[test]
fn complete_dss_and_trusted_time_promotes_to_blt() {
    let world = World::new();
    let mut pdf = world.stamped();
    pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
    let report = world.check(&pdf);
    let s = &report.document.signatures[0];
    assert_eq!(s.profile, PadesProfile::BLT);
    assert_eq!(s.revocation, Valid);
    assert_eq!(s.status(), Valid);
    assert_eq!(report.document.overall, Valid);
    assert!(report.details[0].chain.iter().all(|c| c.status == Valid));
    // The same document says less to somebody who trusts nobody.
    let nobody = verify_offline(&pdf.bytes, None).unwrap().document;
    assert_eq!(nobody.signatures[0].profile, PadesProfile::BB);
    assert!(matches!(nobody.overall, Indeterminate(_)));
}

#[test]
fn archival_doc_timestamp_covering_dss_promotes_to_blta() {
    let world = World::new();
    let mut pdf = world.stamped();
    pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
    pdf.doc_timestamp(|signed| token(&world.tsa, signed, "20240603120000"));
    let (s, details) = world.first(&pdf);
    assert_eq!(s.profile, PadesProfile::BLTA);
    assert_eq!(s.status(), Valid);
    // The earlier of the two proven times counts.
    assert_eq!(
        details.trusted_time_utc.as_deref(),
        Some("2024-06-01 12:00:00")
    );
}

#[test]
fn dss_added_after_archival_timestamp_does_not_promote_to_blta() {
    let world = World::new();
    let mut pdf = world.stamped();
    pdf.doc_timestamp(|signed| token(&world.tsa, signed, "20240603120000"));
    pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
    let (s, _) = world.first(&pdf);
    assert_eq!(s.profile, PadesProfile::BLT);
    // Covering a DSS that lacks what is needed is not enough either.
    let mut pdf = world.stamped();
    pdf.evidence(&[&world.root.cert], &[], &[]);
    pdf.doc_timestamp(|signed| token(&world.tsa, signed, "20240603120000"));
    let (s, _) = world.first(&pdf);
    assert_eq!(s.profile, PadesProfile::BT);
}

#[test]
fn archival_timestamp_requires_tsa_chain_in_archived_revision_snapshot() {
    let world = World::new();
    let middle = authority("Test Clock Authority", Some(&world.root), 4);
    let uses = [usage(0x80), purpose(TIME_STAMPING)];
    let clock = issue("Far Clock", Some(&middle), 5, END, &uses);
    let lists = [world.clean_list(), crl(&middle, LATER, Some(END), &[])];
    for inside in [true, false] {
        for known in [true, false] {
            // The time comes from inside the signature, or from a document timestamp before the
            // archive. Neither brings the certificate between its authority and the root.
            let mut pdf = if inside {
                Pdf::signed(|digest| {
                    let stamp: Stamp<'_> = &|s| token(&clock, s, SIGNED);
                    cms(&world.signer, digest, &[], &[stamp])
                })
            } else {
                let mut pdf = world.signed();
                pdf.doc_timestamp(|signed| token(&clock, signed, SIGNED));
                pdf
            };
            let mut certs: Vec<&[u8]> = vec![&world.root.cert];
            if known {
                certs.push(&middle.cert);
            }
            pdf.evidence(&certs, &[], &lists);
            pdf.doc_timestamp(|signed| token(&world.tsa, signed, "20240603120000"));
            // Too late for the archive, but in time for the reader.
            pdf.evidence(&[&middle.cert], &[], &[]);
            let (s, _) = world.first(&pdf);
            assert_eq!(s.status(), Valid, "{inside} {known}");
            let level = if known {
                PadesProfile::BLTA
            } else {
                PadesProfile::BLT
            };
            assert_eq!(s.profile, level, "{inside} {known}");
        }
    }
}

#[test]
fn archival_doc_timestamp_own_chain_must_exist_at_archival_revision() {
    const ARCHIVED: &str = "20240603120000";
    let world = World::new();
    let middle = authority("Test Archive Authority", Some(&world.root), 4);
    let uses = [usage(0x80), purpose(TIME_STAMPING)];
    let archive = issue("Archive Clock", Some(&middle), 5, END, &uses);
    let lists = [world.clean_list(), crl(&middle, LATER, Some(END), &[])];
    // The certificate between the clock of the archive and the root can be in the timestamp, in
    // the DSS that it covers, or in one that came too late.
    for (in_token, in_dss) in [(false, false), (true, false), (false, true)] {
        let mut pdf = world.stamped();
        let mut certs: Vec<&[u8]> = vec![&world.root.cert];
        if in_dss {
            certs.push(&middle.cert);
        }
        pdf.evidence(&certs, &[], &lists);
        let more = [middle.cert.as_slice()];
        let more = if in_token { &more[..] } else { &more[..0] };
        pdf.doc_timestamp(|signed| {
            let extra = Extra {
                certs: more,
                ..Extra::default()
            };
            let fields = [int(9), long_time(ARCHIVED)];
            token_of(&archive, &sha(signed), &fields, extra)
        });
        let in_archive = in_token || in_dss;
        if !in_archive {
            assert_eq!(world.first(&pdf).0.profile, PadesProfile::BLT);
            pdf.evidence(&[&middle.cert], &[], &[]);
        }
        let report = world.check(&pdf).document;
        let [s, stamp] = &report.signatures[..] else {
            panic!("two signatures")
        };
        assert_eq!(stamp.trusted_time, Valid, "{in_token} {in_dss}");
        assert_eq!(s.status(), Valid, "{in_token} {in_dss}");
        let level = if in_archive {
            PadesProfile::BLTA
        } else {
            PadesProfile::BLT
        };
        assert_eq!(s.profile, level, "{in_token} {in_dss}");
    }
}

#[test]
fn embedded_signature_timestamp_cms_evidence_is_retained_for_revocation() {
    let world = World::new();
    let middle = authority("Test Clock Authority", Some(&world.root), 4);
    let uses = [usage(0x80), purpose(TIME_STAMPING)];
    let clock = issue("Far Clock", Some(&middle), 5, END, &uses);
    let (all, own) = (world.clean_list(), crl(&middle, LATER, Some(END), &[]));
    for with_dss in [false, true] {
        let lists = if with_dss {
            vec![own.clone()]
        } else {
            vec![own.clone(), all.clone()]
        };
        let mut pdf = Pdf::signed(|digest| {
            let stamp: Stamp<'_> = &|s| {
                let extra = Extra {
                    certs: &[&middle.cert],
                    crls: &lists,
                    ..Extra::default()
                };
                token_of(&clock, &sha(s), &[int(9), long_time(SIGNED)], extra)
            };
            cms(&world.signer, digest, &[], &[stamp])
        });
        if with_dss {
            pdf.evidence(&[], &[], std::slice::from_ref(&all));
        }
        let (s, _) = world.first(&pdf);
        assert_eq!(s.trusted_time, Valid);
        assert_eq!(s.revocation, Valid, "{with_dss}");
        assert_eq!(s.profile, PadesProfile::BLT);
        assert!(s.is_fully_verified());
    }
}

#[test]
fn tampered_embedded_timestamp_not_masked_by_later_doc_timestamp() {
    let world = World::new();
    let wrong: Stamp<'_> = &|_| token(&world.tsa, b"something else", SIGNED);
    let garbage: Stamp<'_> = &|_| seq(&[&int(1)]);
    let trailing: Stamp<'_> = &|s| {
        let fields = [int(9), long_time(SIGNED), octets(&[0])];
        token_of(&world.tsa, &sha(s), &fields, Extra::default())
    };
    for (what, stamp) in [
        ("imprint", wrong),
        ("garbage", garbage),
        ("trailing bytes", trailing),
    ] {
        let mut pdf = Pdf::signed(|digest| cms(&world.signer, digest, &[], &[stamp]));
        pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
        pdf.doc_timestamp(|signed| token(&world.tsa, signed, LATER));
        let report = world.check(&pdf);
        let [s, stamp] = &report.document.signatures[..] else {
            panic!("two signatures")
        };
        assert_eq!(stamp.trusted_time, Valid);
        assert_eq!(s.crypto_integrity, Valid);
        assert!(matches!(s.trusted_time, Invalid(_)), "{what}");
        assert!(matches!(s.status(), Invalid(_)), "{what}");
        assert!(!s.is_fully_verified());
        assert_eq!(s.profile, PadesProfile::BB, "{what}");
        assert_eq!(report.details[0].trusted_time_utc, None);
    }

    // One that is in order but proves nothing here leaves the word to the later one.
    let stranger = authority("Stranger", None, 1);
    let uses = [usage(0x80), purpose(TIME_STAMPING)];
    let clock = issue("Clock", Some(&stranger), 3, END, &uses);
    let untrusted: Stamp<'_> = &|s| token(&clock, s, SIGNED);
    let unknown: Stamp<'_> = &|s| token_with_unknown_hash(&world.tsa, s, &der(5, &[]));
    for (what, stamp) in [("untrusted", untrusted), ("unknown hash", unknown)] {
        let mut pdf = Pdf::signed(|digest| cms(&world.signer, digest, &[], &[stamp]));
        pdf.doc_timestamp(|signed| token(&world.tsa, signed, LATER));
        pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
        let (s, details) = world.first(&pdf);
        assert_eq!(s.trusted_time, Valid, "{what}");
        assert_eq!(s.profile, PadesProfile::BLT, "{what}");
        assert_eq!(
            details.trusted_time_utc.as_deref(),
            Some("2024-06-02 12:00:00")
        );
    }
}

/// What a token holds, made from what it is about.
type Content<'a> = &'a dyn Fn(&[u8]) -> Option<Vec<u8>>;

#[test]
fn malformed_tstinfo_in_unsupported_cms_is_invalid_and_not_masked() {
    let world = World::new();
    let info = |signed: &[u8], length: usize, more: &[u8]| {
        Some(seq(&[
            &int(1),
            &oid("1.2.3.4"),
            &seq(&[&sha256(), &octets(&sha(signed)[..length])]),
            &int(9),
            &long_time(SIGNED),
            more,
        ]))
    };
    let proper: Content<'_> = &|s| info(s, 32, &[]);
    let garbage: Content<'_> = &|_| Some(seq(&[&int(1)]));
    let trailing: Content<'_> = &|s| info(s, 32, &[0]);
    let short: Content<'_> = &|s| info(s, 31, &[]);
    let missing: Content<'_> = &|_| None;
    // The envelope is in order both times, without its certificate or with an unknown hash.
    for unknown_hash in [false, true] {
        for (what, content, good) in [
            ("proper", proper, true),
            ("garbage", garbage, false),
            ("trailing byte", trailing, false),
            ("short imprint", short, false),
            ("no content", missing, false),
        ] {
            let said = format!("{what}, unknown hash: {unknown_hash}");
            let stamp: Stamp<'_> = &|s| {
                let content = content(s);
                let content = content.as_deref();
                let extra = Extra {
                    bare: !unknown_hash,
                    unknown_hash,
                    ..Extra::default()
                };
                let digest = sha(content.unwrap_or_default());
                signed_data(&world.tsa, TST_INFO, content, &digest, extra)
            };
            let sign = || Pdf::signed(|digest| cms(&world.signer, digest, &[], &[stamp]));
            let (s, _) = world.first(&sign());
            if good {
                assert_eq!(
                    s.trusted_time,
                    Unsupported("Timestamp algorithm".into()),
                    "{said}"
                );
                let mut pdf = sign();
                pdf.doc_timestamp(|signed| token(&world.tsa, signed, LATER));
                pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
                let (s, _) = world.first(&pdf);
                assert_eq!(s.trusted_time, Valid, "{said}");
                assert_eq!(s.profile, PadesProfile::BLT, "{said}");
                continue;
            }
            assert!(matches!(s.trusted_time, Invalid(_)), "{said}");
            let mut pdf = sign();
            pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
            pdf.doc_timestamp(|signed| token(&world.tsa, signed, LATER));
            let (s, _) = world.first(&pdf);
            assert_eq!(s.crypto_integrity, Valid);
            assert!(matches!(s.trusted_time, Invalid(_)), "{said}");
            assert!(matches!(s.status(), Invalid(_)), "{said}");
            assert!(!s.is_fully_verified());
            assert_eq!(s.profile, PadesProfile::BB, "{said}");
        }
    }
}

// ---- Strict DER ----------------------------------------------------------------------------

/// Every form below says the same as a proper one to a reader that does not look closely.
#[test]
fn strict_der_rejects_trailing_bytes_out_of_order_fields_and_noncanonical_primitives() {
    signed_attributes_are_read_to_their_end();
    timestamps_are_read_to_their_end();
    ocsp_answers_are_read_to_their_end();
    lists_are_read_to_their_end();
    certificates_are_read_to_their_end();
}

fn signed_attributes_are_read_to_their_end() {
    let world = World::new();
    let signer = &world.signer;
    let hash = octets(&sha(&signer.cert));
    let id = seq(&[&hash]);
    let issuer = seq(&[&within(4, &world.root.name)]);
    let whole = seq(&[&hash, &seq(&[&issuer, &int(signer.serial)])]);
    let issued = |names: &[u8]| {
        let id = seq(&[&hash, &seq(&[names, &int(signer.serial)])]);
        seq(&[&seq(&[&id])])
    };
    let policies = seq(&[&seq(&[&oid("1.2.3")])]);
    let weak = seq(&[
        &seq(&[&oid("1.3.14.3.2.26"), &der(5, &[])]),
        &octets(&sha1(&signer.cert)),
    ]);
    let ess = |value: Vec<u8>| attribute(ESS_V2, &value);
    let named = ess(seq(&[&seq(&[&id])]));
    let one_name = |name: &[u8]| vec![ess(issued(&seq(&[name])))];
    let qualified = |qualifiers: &[u8]| {
        let policy = seq(&[&oid("1.2.3"), qualifiers]);
        vec![ess(seq(&[&seq(&[&id]), &seq(&[&policy])]))]
    };
    let address = der(22, b"https://example.invalid");
    let other_name = [oid("1.2.3"), within(0, &int(1))].concat();
    let practice = seq(&[&oid("1.3.6.1.5.5.7.2.1"), &address]);
    let other = seq(&[&seq(&[&oid("1.2.3"), &octets(b"x")])]);
    for (attributes, good) in [
        (vec![named.clone()], true),
        (vec![ess(seq(&[&seq(&[&whole, &id]), &policies]))], true),
        (vec![ess(seq(&[&seq(&[&seq(&[&hash, &int(1)])])]))], false),
        (vec![ess(seq(&[&seq(&[&seq(&[&hash, &issuer])])]))], false),
        (vec![ess(seq(&[&seq(&[&id, &int(1)])]))], false),
        (vec![ess(seq(&[&seq(&[&id]), &int(1)]))], false),
        (vec![ess(seq(&[&seq(&[&id]), &policies, &int(1)]))], false),
        (vec![ess(seq(&[&seq(&[&weak])]))], false),
        (vec![ess(issued(&issuer))], true),
        (vec![ess(issued(&seq(&[])))], false),
        (vec![ess(issued(&seq(&[&int(1)])))], false),
        (vec![ess(issued(&seq(&[&within(4, &int(1))])))], false),
        (one_name(&within(0, &other_name)), true),
        (one_name(&within(0, &int(1))), false),
        (one_name(&within(0, &oid("1.2.3"))), false),
        (one_name(&within(4, &seq(&[&int(1)]))), false),
        (one_name(&within(4, &seq(&[&der(0x31, &[])]))), false),
        (one_name(&der(0x82, b"example.invalid")), true),
        (one_name(&der(0x82, &[0xFF])), false),
        (one_name(&der(0x87, &[127, 0, 0, 1])), true),
        (one_name(&der(0x87, &[127, 0, 1])), false),
        (one_name(&der(0x88, &[42, 3])), true),
        (one_name(&der(0x88, &[])), false),
        (qualified(&seq(&[&practice])), true),
        (qualified(&seq(&[])), false),
        (qualified(&seq(&[&int(1)])), false),
        (
            qualified(&seq(&[&seq(&[&oid("1.3.6.1.5.5.7.2.1")])])),
            false,
        ),
        (vec![ess(seq(&[&seq(&[&id]), &seq(&[])]))], false),
        (vec![ess(seq(&[&seq(&[&id]), &seq(&[&int(1)])]))], false),
        (
            vec![
                named.clone(),
                attribute(ARCHIVAL, &seq(&[&within(2, &other)])),
            ],
            true,
        ),
        (
            vec![named.clone(), attribute(ARCHIVAL, &seq(&[&int(1)]))],
            false,
        ),
    ] {
        let said = format!("{attributes:02x?}");
        let pdf = Pdf::signed(|digest| {
            let extra = Extra {
                attributes: Some(attributes.clone()),
                ..Extra::default()
            };
            signed_data(signer, DATA, None, digest, extra)
        });
        let (s, _) = world.first(&pdf);
        assert_eq!(s.crypto_integrity == Valid, good, "{said}");
    }
    // One attribute holds one token.
    let pdf = Pdf::signed(|digest| {
        let two: Stamp<'_> = &|s| [token(&world.tsa, s, SIGNED), int(1)].concat();
        cms(signer, digest, &[], &[two])
    });
    assert_ne!(world.first(&pdf).0.crypto_integrity, Valid);
}

fn timestamps_are_read_to_their_end() {
    let world = World::new();
    let at = || long_time(SIGNED);
    let accuracy = seq(&[&int(1), &der(0x80, &[5]), &der(0x81, &[1, 0])]);
    let nonce = int(7);
    let name = der(0x82, b"clock");
    let note = extension("1.2.3", false, &der(5, &[]));
    let demand = extension("1.2.3", true, &der(5, &[]));
    for (fields, good) in [
        (vec![int(9), at()], true),
        (
            vec![
                int(9),
                at(),
                accuracy.clone(),
                der(1, &[255]),
                nonce.clone(),
                within(0, &name),
                within(1, &note),
            ],
            true,
        ),
        (vec![int(9), at(), nonce, accuracy], false),
        (
            vec![int(9), at(), within(0, &within(4, &world.tsa.name))],
            true,
        ),
        (vec![int(9), at(), within(0, &int(1))], false),
        (vec![int(9), at(), within(0, &within(4, &int(1)))], false),
        (vec![int(9), at(), within(0, &within(0, &int(1)))], false),
        (
            vec![int(9), at(), within(0, &within(4, &seq(&[&int(1)])))],
            false,
        ),
        (vec![int(9), at(), within(0, &der(0x82, &[0xFF]))], false),
        (
            vec![int(9), at(), within(0, &der(0x87, &[127, 0, 1]))],
            false,
        ),
        (vec![int(9), at(), seq(&[&der(2, &[0xFF])])], false),
        (vec![int(9), at(), octets(&[0])], false),
        (vec![int(9), time(SIGNED)], false),
        (vec![int(9), at(), der(1, &[1])], false),
        (vec![int(9), at(), der(1, &[0])], false),
        (vec![int(9), at(), within(1, &demand)], false),
        (vec![int(9), at(), der(2, &[0, 1])], false),
        (vec![der(2, &[0, 1]), at()], false),
        (vec![der(2, &[]), at()], false),
        (vec![int(9), at(), seq(&[&der(0x80, &[0])])], false),
        (vec![int(9), at(), seq(&[&der(0x80, &[3, 0xE8])])], false),
        (
            vec![int(9), at(), within(0, &[name.clone(), name].concat())],
            false,
        ),
    ] {
        let pdf = Pdf::signed(|digest| {
            let stamp: Stamp<'_> = &|s| token_of(&world.tsa, &sha(s), &fields, Extra::default());
            cms(&world.signer, digest, &[], &[stamp])
        });
        let (s, _) = world.first(&pdf);
        assert_eq!(s.crypto_integrity, Valid);
        assert_eq!(s.trusted_time == Valid, good, "{fields:02x?}");
    }
}

fn ocsp_answers_are_read_to_their_end() {
    let world = World::new();
    let root = &world.root;
    let clock = ocsp(root, root, world.tsa.serial, GOOD, LATER, END);
    let mine = about(root, &int(world.signer.serial));
    let (from, until) = (long_time(LATER), within(0, &long_time(END)));
    let good = seq(&[&mine, GOOD, &from, &until]);
    // About somebody else, beside a good answer about the signer.
    let beside = |serial: &[u8], status: &[u8]| {
        let other = seq(&[&about(root, serial), status, &from, &until]);
        (from.clone(), vec![good.clone(), other])
    };
    let longer = [int(world.signer.serial), int(1)].concat();
    let revoked = |more: &[u8]| within(1, &[&from, more].concat());
    for (valid, (produced, answers)) in [
        (true, (from.clone(), vec![good.clone()])),
        (true, beside(&int(77), GOOD)),
        (true, beside(&int(77), &revoked(&within(0, &der(10, &[1]))))),
        (
            false,
            (
                from.clone(),
                vec![seq(&[&about(root, &longer), GOOD, &from, &until])],
            ),
        ),
        (false, beside(&[int(77), int(1)].concat(), GOOD)),
        (false, beside(&der(2, &[0, 77]), GOOD)),
        (false, beside(&int(77), &der(0x80, &[0]))),
        (false, beside(&int(77), &der(0x82, &[0]))),
        (false, beside(&int(77), &der(0x83, &[]))),
        (false, beside(&int(77), &revoked(&int(1)))),
        (false, beside(&int(77), &revoked(&within(0, &int(1))))),
        (false, beside(&int(77), &within(1, &time(LATER)))),
        (
            false,
            (
                from.clone(),
                vec![seq(&[&mine, &der(0x80, &[0]), &from, &until])],
            ),
        ),
        (
            false,
            (
                from.clone(),
                vec![seq(&[
                    &mine,
                    GOOD,
                    &from,
                    &within(0, &[long_time(END), int(1)].concat()),
                ])],
            ),
        ),
        (
            false,
            (
                from.clone(),
                vec![seq(&[&mine, GOOD, &time(LATER), &until])],
            ),
        ),
        (false, (time(LATER), vec![good.clone()])),
    ] {
        let mut pdf = world.stamped();
        let answer = ocsp_of(root, &produced, &answers);
        pdf.evidence(&[&root.cert], &[answer, clock.clone()], &[]);
        let (s, _) = world.first(&pdf);
        let said = format!("{answers:02x?}");
        assert_eq!(s.revocation == Valid, valid, "{said}");
        assert_eq!(matches!(s.revocation, Indeterminate(_)), !valid, "{said}");
    }
}

fn lists_are_read_to_their_end() {
    let world = World::new();
    let other = |serial: &[u8], more: &[u8]| vec![seq(&[serial, &time(SIGNED), more])];
    // The list is for the certificates of people, not of authorities.
    let scope = |flag: u8| vec![extension("2.5.29.28", true, &seq(&[&der(0x81, &[flag])]))];
    for (entries, extensions, valid) in [
        (other(&int(77), &[]), vec![], true),
        (vec![], scope(255), true),
        (other(&int(77), &octets(&[])), vec![], false),
        (other(&der(2, &[0, 77]), &[]), vec![], false),
        (vec![], scope(1), false),
        (vec![], scope(0), false),
    ] {
        let mut pdf = world.stamped();
        let list = crl_of(&world.root, LATER, Some(END), &entries, &extensions);
        pdf.evidence(&[&world.root.cert], &[], &[list]);
        let (s, _) = world.first(&pdf);
        assert_eq!(s.revocation == Valid, valid, "{entries:02x?}");
        assert_eq!(matches!(s.revocation, Indeterminate(_)), !valid);
    }
}

fn certificates_are_read_to_their_end() {
    let world = World::new();
    let flagged = |flag: u8| {
        let value = der(3, &[0, 0x80]);
        seq(&[&oid("2.5.29.15"), &der(1, &[flag]), &octets(&value)])
    };
    let basic = |body: &[&[u8]]| extension("2.5.29.19", true, &seq(body));
    let no_check = |value: &[u8]| extension("1.3.6.1.5.5.7.48.1.5", false, value);
    let person =
        |extensions: &[Vec<u8>]| issue("Test Person", Some(&world.root), 9, END, extensions);
    let mut renamed = person(&[usage(0x80)]);
    // The algorithm outside the signed part is another one than inside.
    let inside = ecdsa();
    let at = renamed
        .cert
        .windows(inside.len())
        .rposition(|w| w == inside)
        .unwrap();
    renamed.cert[at + inside.len() - 1] = 3;
    for (id, good) in [
        (
            person(&[flagged(255), basic(&[]), no_check(&der(5, &[]))]),
            true,
        ),
        (person(&[flagged(1)]), false),
        (person(&[flagged(0)]), false),
        (person(&[usage(0x80), basic(&[&der(1, &[0])])]), false),
        (person(&[usage(0x80), basic(&[&int(0), &int(0)])]), false),
        (person(&[usage(0x80), basic(&[&der(2, &[0, 1])])]), false),
        (person(&[usage(0x80), no_check(&int(1))]), false),
        (renamed, false),
    ] {
        let pdf = Pdf::signed(|digest| cms(&id, digest, &[], &[]));
        let (s, _) = world.first(&pdf);
        assert_eq!(s.crypto_integrity == Valid, good, "{:02x?}", id.cert);
    }
}

// ---- Changes -------------------------------------------------------------------------------

#[test]
fn modified_page_content_after_signing_is_invalid() {
    let world = World::new();
    let mut pdf = world.stamped();
    pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
    pdf.append(&[(4, stream(b"q 1 0 0 RG Q"))]);
    let (s, _) = world.first(&pdf);
    assert_eq!(s.crypto_integrity, Valid);
    assert!(matches!(
        s.later_changes,
        ChangeClassification::DisallowedModification(_)
    ));
    assert!(matches!(s.status(), Invalid(_)));

    let mut pdf = world.stamped();
    let at = pdf.bytes.windows(3).position(|w| w == b"q Q").unwrap();
    pdf.bytes[at] = b'n';
    let (s, _) = world.first(&pdf);
    assert!(matches!(s.crypto_integrity, Invalid(_)));
    assert_eq!(s.profile, PadesProfile::Unknown);
}

#[test]
fn permitted_second_approval_preserves_earlier_signature_verdict() {
    let world = World::new();
    let mut pdf = world.stamped();
    pdf.evidence(&[&world.root.cert], &[], &[world.clean_list()]);
    let before = world.first(&pdf).0;
    pdf.approve(|digest| cms(&world.signer, digest, &[], &[]));
    let report = world.check(&pdf).document;
    let first = &report.signatures[0];
    assert_eq!(first.status(), Valid);
    assert_eq!(first.profile, before.profile);
    assert_eq!(first.range_digest, before.range_digest);
    assert!(!first.covers_whole_document);
    let second = &report.signatures[1];
    assert_eq!(second.field_name.as_deref(), Some("second"));
    assert_eq!(second.profile, PadesProfile::BB);
    // One good signature does not speak for the other.
    assert!(!second.is_fully_verified());
    assert_ne!(report.overall, Valid);
}

#[test]
fn another_certificate_with_the_same_key_name_is_noticed() {
    let world = World::new();
    // The signed attributes name the genuine certificate, and the bag has another one with its
    // issuer and number. Its key did not sign.
    let twin = issue("Twin", Some(&world.root), 2, END, &[usage(0x80)]);
    let pdf = Pdf::signed(|digest| {
        let mut made = cms(&world.signer, digest, &[], &[]);
        let at = made
            .windows(world.signer.cert.len())
            .position(|w| w == world.signer.cert)
            .unwrap();
        if twin.cert.len() == world.signer.cert.len() {
            made[at..at + twin.cert.len()].copy_from_slice(&twin.cert);
        } else {
            made[at + 40] ^= 1;
        }
        made
    });
    assert_ne!(world.first(&pdf).0.crypto_integrity, Valid);
}

#[test]
fn an_arabic_name_is_shown_as_it_is() {
    let world = World::new();
    let signer = issue("سارة حدّاد", Some(&world.root), 9, END, &[usage(0x80)]);
    let pdf = Pdf::signed(|digest| cms(&signer, digest, &[], &[]));
    let (s, details) = world.first(&pdf);
    assert_eq!(s.current_trust, Valid);
    assert_eq!(details.signer.as_deref(), Some("سارة حدّاد"));
}
