// SPDX-License-Identifier: MPL-2.0
//! Signature boxes and certificate signatures through the real window: finding a box, signing a
//! copy in it, and never saying more about a signature than was proven.
mod common;

use common::{click, find, key, on_ui_thread, press_button, settle, wait_until};
use slint::{platform::Key, ComponentHandle, Model};
use std::path::{Path, PathBuf};
use wathaeq_core::{verify_offline, PadesProfile, VerificationStatus};
use wathaeq_slint::{Signatures, Signing, ViewerWindow};

const UNSIGNED: i32 = 0;
const UNCONFIRMED: i32 = 2;
const INVALID: i32 = 3;

/// Pages of 400 by 300 points, each with one empty box for a signature.
fn form(names: &[&str]) -> Vec<u8> {
    let n = names.len();
    let list = |first: usize| -> String { (0..n).map(|i| format!("{} 0 R ", first + i)).collect() };
    let mut bodies = vec![
        format!(
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [{}] >> >>",
            list(3 + n)
        ),
        format!("<< /Type /Pages /Count {n} /Kids [{}] >>", list(3)),
    ];
    for i in 0..n {
        bodies.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << >> /Annots [{} 0 R] >>",
            3 + n + i
        ));
    }
    for (i, name) in names.iter().enumerate() {
        bodies.push(format!(
            "<< /Type /Annot /Subtype /Widget /FT /Sig /T ({name}) /F 4 /P {} 0 R /Rect [40 160 200 210] >>",
            3 + i
        ));
    }
    let mut out = String::from("%PDF-1.7\n");
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in bodies.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
    }
    let (start, size) = (out.len(), bodies.len() + 1);
    out += &format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

/// A folder with a certificate for one person and its key. It goes away with this.
struct Folder(PathBuf);

impl Folder {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("wathaeq-sign-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let made = std::process::Command::new("openssl")
            .current_dir(&dir)
            .args(["req", "-x509", "-nodes", "-days", "2", "-newkey", "ec"])
            .args(["-pkeyopt", "ec_paramgen_curve:P-256", "-subj", "/CN=Sara"])
            .args(["-addext", "basicConstraints=critical,CA:FALSE"])
            .args(["-keyout", "key.pem", "-out", "cert.pem"])
            .status()
            .unwrap();
        assert!(made.success());
        Self(dir)
    }
    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().into()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(bytes: Vec<u8>, rtl: bool) -> ViewerWindow {
    let (ui, _) = common::window(bytes, "Agreement.pdf", rtl);
    settle(ui.window());
    ui
}

fn checked(ui: &ViewerWindow) {
    wait_until("answer about the signatures", || {
        !ui.global::<Signatures>().get_checking()
    });
    settle(ui.window());
}

/// Sign the first box through the window, and return the copy.
fn signed(ui: &ViewerWindow, folder: &Folder, name: &str) -> Vec<u8> {
    let sig = ui.global::<Signatures>();
    sig.invoke_start(0);
    assert_eq!(sig.get_slot(), 0);
    sig.set_name("Sara".into());
    sig.set_reason("Approval".into());
    sig.invoke_chosen(1, folder.path("cert.pem").into());
    sig.invoke_chosen(2, folder.path("key.pem").into());
    sig.invoke_sign_to(folder.path(name).into());
    assert_eq!(sig.get_trouble(), "");
    assert_eq!(sig.get_slot(), -1);
    std::fs::read(folder.path(name)).unwrap()
}

#[test]
fn an_empty_box_asks_for_a_signature_in_both_languages() {
    on_ui_thread(|| {
        for (rtl, on_page, title) in [
            (
                false,
                "Sign here: \u{2068}buyer\u{2069}",
                "Sign with a certificate",
            ),
            (true, "وقّع هنا: \u{2068}buyer\u{2069}", "التوقيع بشهادة"),
        ] {
            let ui = open(form(&["buyer"]), rtl);
            let sig = ui.global::<Signatures>();
            assert!(sig.get_available());
            let boxes = sig.invoke_boxes(0, sig.get_version());
            assert_eq!(boxes.row_count(), 1);
            let slot = boxes.row_data(0).unwrap();
            assert!(slot.open && slot.state == UNSIGNED && slot.entry == -1);
            assert!((slot.x - 40.).abs() < 0.1 && (slot.y - 90.).abs() < 0.1);
            assert!((slot.w - 160.).abs() < 0.1 && (slot.h - 50.).abs() < 0.1);
            assert_eq!(sig.invoke_boxes(1, 0).row_count(), 0);

            click(ui.window(), on_page);
            settle(ui.window());
            assert_eq!(sig.get_slot(), 0);
            assert!(find(ui.window(), title).is_some());
            // Its form takes the place of the picture panel, and Escape closes it.
            assert!(!ui.global::<Signing>().get_open());
            key(ui.window(), Key::Escape);
            settle(ui.window());
            assert_eq!(sig.get_slot(), -1);
            let _ = ui.hide();
        }
    });
}

#[test]
fn signing_in_a_box_writes_a_new_file_that_is_honest_about_its_level() {
    on_ui_thread(|| {
        let folder = Folder::new("box");
        let pdf = form(&["buyer"]);
        let ui = open(pdf.clone(), false);
        let copy = signed(&ui, &folder, "signed.pdf");
        assert!(copy.starts_with(&pdf));
        assert!(!ui.get_dirty());

        let report = verify_offline(&copy, None).unwrap().document;
        let [s] = &report.signatures[..] else {
            panic!("one signature")
        };
        assert_eq!(s.field_name.as_deref(), Some("buyer"));
        assert_eq!(s.claims.sub_filter.as_deref(), Some("ETSI.CAdES.detached"));
        assert_eq!(s.claims.name.as_deref(), Some("Sara"));
        assert_eq!(s.claims.reason.as_deref(), Some("Approval"));
        assert_eq!(s.crypto_integrity, VerificationStatus::Valid);
        assert_eq!(s.profile, PadesProfile::BB);

        // A file that is there already stays as it is, and the form stays open to try again.
        let sig = ui.global::<Signatures>();
        sig.invoke_start(0);
        sig.invoke_sign_to(folder.path("signed.pdf").into());
        assert_ne!(sig.get_trouble(), "");
        assert_eq!(sig.get_slot(), 0);
        assert_eq!(std::fs::read(folder.path("signed.pdf")).unwrap(), copy);

        // Where the key is on this computer is not shown.
        assert_eq!(sig.get_private_key(), "key.pem");
        let _ = ui.hide();
    });
}

#[test]
fn a_signature_without_proof_is_never_called_valid() {
    on_ui_thread(|| {
        let folder = Folder::new("proof");
        let ui = open(form(&["buyer"]), false);
        let copy = signed(&ui, &folder, "signed.pdf");
        let _ = ui.hide();
        for (rtl, unconfirmed, shield) in [
            (false, "Not confirmed", "Unverified signatures (1)"),
            (true, "غير مؤكد", "توقيعات غير متحققة (1)"),
        ] {
            let ui = open(copy.clone(), rtl);
            let sig = ui.global::<Signatures>();
            for trusted in [false, true] {
                if trusted {
                    // Even a root that is trusted proves neither the time nor that the
                    // certificate was not revoked.
                    sig.invoke_chosen(0, folder.path("cert.pem").into());
                    assert_eq!(sig.get_trusted(), "cert.pem");
                }
                checked(&ui);
                assert_eq!(sig.get_problem(), "");
                assert_eq!(sig.get_overall(), UNCONFIRMED);
                assert_eq!(ui.get_security_label(), shield);
                assert_eq!(ui.get_security_state(), 1);
                let facts = sig.get_facts();
                assert_eq!(facts.state, UNCONFIRMED);
                assert_eq!(facts.status, unconfirmed);
                assert_eq!(facts.stamp_state, UNCONFIRMED);
                assert_eq!(facts.revocation_state, UNCONFIRMED);
                assert!(facts.format.contains("PAdES-B-B"));
                assert_eq!(facts.signer, "\u{2068}Sara\u{2069}");
                assert!(facts.digest.starts_with('\u{2068}') && facts.digest.ends_with('\u{2069}'));
                assert!(sig.get_chain().row_count() > 0);
                let slot = sig.invoke_boxes(0, sig.get_version()).row_data(0).unwrap();
                assert!(!slot.open && slot.state == UNCONFIRMED && slot.entry == 0);
            }
            // The state is said in words, on the page and in the panel, not only coloured.
            let on_page = format!("\u{2068}buyer\u{2069}: {unconfirmed}");
            click(ui.window(), &on_page);
            settle(ui.window());
            assert!(sig.get_open());
            let in_panel = format!("\u{2068}Sara\u{2069}: {unconfirmed}");
            assert!(find(ui.window(), &in_panel).is_some());
            assert!(find(ui.window(), unconfirmed).is_some());
            let _ = ui.hide();
        }

        // One changed byte in the signed part.
        let mut broken = copy.clone();
        let at = broken.windows(9).position(|w| w == b"0 400 300").unwrap();
        broken[at + 8] = b'1';
        let ui = open(broken, false);
        checked(&ui);
        let sig = ui.global::<Signatures>();
        assert_eq!(sig.get_overall(), INVALID);
        assert_eq!(sig.get_facts().status, "Not valid");
        assert_eq!(ui.get_security_state(), 2);
        assert_eq!(ui.get_security_label(), "Signatures that are not valid (1)");
        let _ = ui.hide();
    });
}

#[test]
fn an_answer_to_an_earlier_check_is_dropped() {
    on_ui_thread(|| {
        let folder = Folder::new("stale");
        let ui = open(form(&["buyer"]), false);
        let copy = signed(&ui, &folder, "signed.pdf");
        let _ = ui.hide();

        let ui = open(copy, false);
        checked(&ui);
        let sig = ui.global::<Signatures>();
        let earlier = sig.get_generation();
        sig.invoke_check();
        assert!(sig.get_checking());
        assert_ne!(sig.get_generation(), earlier);
        assert_eq!(sig.get_signers().row_data(0).unwrap().status, "Checking…");
        sig.invoke_arrived(earlier);
        assert!(sig.get_checking());
        checked(&ui);
        assert_eq!(sig.get_overall(), UNCONFIRMED);
        let _ = ui.hide();
    });
}

#[test]
fn the_list_of_boxes_leads_to_the_page_and_gives_it_the_keyboard() {
    on_ui_thread(|| {
        let ui = open(form(&["buyer", "seller"]), false);
        let sig = ui.global::<Signatures>();
        sig.set_open(true);
        settle(ui.window());
        assert!(find(ui.window(), "This file has no signatures.").is_some());
        press_button(
            ui.window(),
            "Go to \u{2068}seller\u{2069}, Page 2, Not signed",
        );
        wait_until("box on the second page", || {
            settle(ui.window());
            ui.get_current_page() == 2
                && find(ui.window(), "Sign here: \u{2068}seller\u{2069}").is_some()
        });
        assert_eq!(sig.get_focused(), 1);
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert_eq!(sig.get_slot(), 1);
        assert_eq!(sig.get_slot_name(), "\u{2068}seller\u{2069}, page 2");
        let _ = ui.hide();
    });
}

#[test]
fn a_file_with_changes_is_neither_signed_nor_called_valid() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let ui = open(form(&["buyer"]), rtl);
            let sign = ui.global::<Signing>();
            sign.invoke_start();
            sign.set_mode(1);
            sign.set_typed("Sara".into());
            sign.invoke_add(0, 250.);
            settle(ui.window());
            assert!(ui.get_dirty());

            let sig = ui.global::<Signatures>();
            sig.invoke_start(0);
            assert_eq!(sig.get_slot(), -1);
            assert_ne!(ui.get_error_text(), "");
            sig.invoke_check();
            assert!(!sig.get_checking());
            assert_ne!(sig.get_problem(), "");
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_file_that_holds_no_certificates_is_refused_in_the_language_of_the_window() {
    on_ui_thread(|| {
        let folder = Folder::new("refused");
        std::fs::write(folder.path("list.pem"), "nothing").unwrap();
        for (rtl, wrong) in [(false, "Expected"), (true, "يلزم")] {
            let ui = open(form(&["buyer"]), rtl);
            let sig = ui.global::<Signatures>();
            sig.invoke_chosen(0, folder.path("list.pem").into());
            assert!(sig.get_problem().starts_with(wrong), "rtl: {rtl}");
            assert_eq!(sig.get_trusted(), "");
            assert!(!Path::new(sig.get_problem().as_str()).is_absolute());
            let _ = ui.hide();
        }
    });
}

/// The form with a signature of an old kind in its box, which rests on SHA-1 and says that it is
/// from Sara.
fn old_signature() -> Vec<u8> {
    const RANGE: &str = "[0 0000000000 0000000000 0000000000]";
    const GAP: &str = "<3003020101000000>";
    let mut out = form(&["buyer"]);
    let text = String::from_utf8(out.clone()).unwrap();
    let start = text.rsplit_once("startxref\n").unwrap().1;
    let start = start.lines().next().unwrap().to_owned();
    let mut rows = String::new();
    for (id, body) in [
        (4, "<< /Type /Annot /Subtype /Widget /FT /Sig /T (buyer) /F 4 /P 3 0 R /Rect [40 160 200 210] /V 5 0 R >>".to_owned()),
        (5, format!("<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.sha1 /Name (Sara) /Contents {GAP} /ByteRange {RANGE} >>")),
    ] {
        rows += &format!("{id} 1\n{:010} 00000 n \n", out.len());
        out.extend(format!("{id} 0 obj\n{body}\nendobj\n").bytes());
    }
    let xref = out.len();
    out.extend(
        format!("xref\n{rows}trailer\n<< /Size 6 /Root 1 0 R /Prev {start} >>\nstartxref\n{xref}\n%%EOF\n")
            .bytes(),
    );
    let find = |what: &str| {
        let found = out.windows(what.len()).position(|w| w == what.as_bytes());
        found.unwrap()
    };
    let (range, a) = (find(RANGE), find(GAP));
    let b = a + GAP.len();
    let numbers = format!("[0 {a:010} {b:010} {:010}]", out.len() - b);
    out[range..range + RANGE.len()].copy_from_slice(numbers.as_bytes());
    out
}

#[test]
fn arabic_ui_isolates_embedded_ltr_tokens() {
    on_ui_thread(|| {
        for (rtl, certificate, key, hash) in [
            (
                false,
                "Choose the certificate (PEM)",
                "Choose the private key (PEM)",
                "Document hash (SHA-256)",
            ),
            (
                true,
                "اختيار شهادة الموقّع (\u{2068}PEM\u{2069})",
                "اختيار المفتاح الخاص (\u{2068}PEM\u{2069})",
                "بصمة المستند (\u{2068}SHA-256\u{2069})",
            ),
        ] {
            let ui = open(form(&["buyer"]), rtl);
            ui.global::<Signatures>().invoke_start(0);
            settle(ui.window());
            let words = ["\u{2068}PAdES-B-B\u{2069}", certificate, key];
            for (i, said) in words.into_iter().enumerate() {
                assert!(find(ui.window(), said).is_some(), "words {i}, rtl: {rtl}");
            }
            assert!(find(ui.window(), "PAdES-B-B").is_none());
            let _ = ui.hide();

            let ui = open(old_signature(), rtl);
            checked(&ui);
            let sig = ui.global::<Signatures>();
            let facts = sig.get_facts();
            let weak = if rtl {
                "\u{2068}SHA-1\u{2069}"
            } else {
                "SHA-1"
            };
            assert!(facts.note.contains(weak), "note, rtl: {rtl}");
            sig.set_open(true);
            settle(ui.window());
            let said = format!("{hash}: {}", facts.digest);
            assert!(find(ui.window(), &said).is_some(), "hash, rtl: {rtl}");

            // The name of the signer is set apart once, in the list at the side too. The panel
            // says the same, so it is closed for this. The box on the page has another name.
            let row = ui.get_signatures().row_data(0).unwrap();
            assert_eq!(row.signer, "\u{2068}Sara\u{2069}");
            let said = format!("{}: {}", row.signer, row.status);
            sig.set_open(false);
            settle(ui.window());
            assert!(find(ui.window(), &said).is_none(), "early, rtl: {rtl}");
            ui.invoke_run_command("signatures".into());
            sig.set_open(false);
            settle(ui.window());
            assert!(find(ui.window(), &said).is_some(), "list, rtl: {rtl}");
            let _ = ui.hide();
        }
    });
}
