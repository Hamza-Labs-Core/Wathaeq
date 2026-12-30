// SPDX-License-Identifier: MPL-2.0
//! The log says that signatures were made and checked, and nothing about whose they are.
#![cfg(all(
    feature = "write-text",
    feature = "logging",
    not(target_arch = "wasm32")
))]
use wathaeq_core::{create, logging::init_file_logging, signature::*, Limits, PageSize, Rect};

#[test]
fn signing_and_checking_are_logged_without_names_reasons_paths_or_keys() {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("logs");
    let guard = init_file_logging(logs.clone(), "signatures.log")
        .unwrap()
        .unwrap();
    let keys = dir.path().join("pathCanary");
    std::fs::create_dir(&keys).unwrap();
    let made = std::process::Command::new("openssl")
        .current_dir(&keys)
        .args(["req", "-x509", "-nodes", "-days", "2", "-newkey", "ec"])
        .args(["-pkeyopt", "ec_paramgen_curve:P-256", "-subj"])
        .arg("/CN=nameCanary/emailAddress=mailCanary@example.invalid")
        .args(["-addext", "basicConstraints=critical,CA:FALSE"])
        .args(["-keyout", "key.pem", "-out", "cert.pem"])
        .status()
        .unwrap();
    assert!(made.success());
    let (cert, key) = (keys.join("cert.pem"), keys.join("key.pem"));
    let blank = create::blank(1, PageSize::Letter, Limits::standalone()).unwrap();
    let request = || certificate::SignRequest {
        target: certificate::SignatureTarget::New(FieldSlot {
            name: "fieldCanary".into(),
            page: 0,
            rect: Rect {
                x: 20.,
                y: 20.,
                w: 120.,
                h: 40.,
            },
        }),
        statement: SignatureStatement {
            name: "signerCanary",
            reason: "reasonCanary",
            location: "placeCanary",
        },
        appearance: Appearance {
            text: "lookCanary".into(),
            ..Appearance::default()
        },
    };
    let signed = certificate::sign_with(blank.clone(), &cert, &key, request()).unwrap();
    let report = verify_offline(&signed, Some(&cert)).unwrap();
    assert_eq!(report.details[0].signer.as_deref(), Some("nameCanary"));
    certificate::check(&signed, Some(&cert), false).unwrap();
    // Failures are no reason to say more.
    let mut broken = signed;
    let at = broken.windows(4).position(|w| w == b"0000").unwrap();
    broken[at] = b'F';
    let _ = verify_offline(&broken, None);
    assert!(certificate::sign_with(blank, &key, &cert, request()).is_err());
    drop(guard);

    let log = std::fs::read_dir(&logs)
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect::<String>();
    assert!(log.contains("document signed"), "{log}");
    assert!(log.contains("signature checked"), "{log}");
    for private in ["Canary", "BEGIN", "example.invalid", "cert.pem"] {
        assert!(!log.contains(private), "{private}: {log}");
    }
}
