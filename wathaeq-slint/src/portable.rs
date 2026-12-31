// SPDX-License-Identifier: MPL-2.0
//! File conversions always target a fresh copy. Keep credentials off the worker queue.
use crate::{
    parts::{done, failed, name_of, not_written, say, Said},
    ExportFlightGuard, Markup, PartsWriter, Portable, Session, TabSet, ViewerWindow,
};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use wathaeq_core::{
    archive::{self, Check, Validator},
    export::{export_office, OfficeFormat},
    recipients::{recipient_ids, Identity, Recipient, MAX_IDENTITY_BYTES},
    Allowed, Document, EditSession, Error, Limits,
};
use zeroize::Zeroizing;

fn pick(ar: bool, private: bool) -> Option<Zeroizing<Vec<u8>>> {
    let dialog = rfd::FileDialog::new();
    let path = if private {
        dialog
            .set_title(if ar {
                "اختر مفتاح المستلم الخاص"
            } else {
                "Choose the recipient’s private key"
            })
            .add_filter("PKCS#12 / PEM", &["p12", "pfx", "pem", "key"])
    } else {
        dialog
            .set_title(if ar {
                "اختر شهادة المستلم"
            } else {
                "Choose a recipient certificate"
            })
            .add_filter("X.509", &["cer", "crt", "pem"])
    }
    .pick_file()?;
    crate::read_bounded_local_file(
        &path,
        Limits {
            max_input_bytes: MAX_IDENTITY_BYTES,
            ..Limits::attachment()
        },
    )
    .ok()
    .map(Zeroizing::new)
}

pub(crate) fn describe(win: &ViewerWindow, bytes: &[u8], limits: Limits) {
    if let Some(ids) = recipient_ids(bytes, limits) {
        let n = ids.len();
        let names = ids.iter().take(3).cloned().collect::<Vec<_>>().join("\n");
        let text = if win.get_rtl() {
            format!("عدد المستلمين {n}. اختر شهادة ومفتاحًا مطابقين بصيغة P12 أو PFX أو PEM.\nجهة الإصدار والرقم التسلسلي\n{names}")
        } else {
            format!("{n} recipients. Choose a matching certificate and private key in P12, PFX or PEM format.\nIssuer and serial number\n{names}")
        };
        win.global::<Portable>().set_certificate(text.into());
    }
}

pub(crate) fn unlock(
    win: &ViewerWindow,
    bytes: Vec<u8>,
    secret: &str,
    limits: Limits,
    title: String,
) -> wathaeq_core::Result<Session> {
    if win.global::<Portable>().get_certificate().is_empty() {
        return Session::open_with_password(bytes, secret, limits, title);
    }
    let ar = win.get_rtl();
    let failed = || Error::CertificateRequired { recipients: 0 };
    let data = pick(ar, true).ok_or_else(failed)?;
    let identity = if data.windows(11).any(|w| w == b"PRIVATE KEY")
        && !data.windows(17).any(|w| w == b"BEGIN CERTIFICATE")
    {
        let cert = pick(ar, false).ok_or_else(failed)?;
        Identity::read(&data, Some(&cert), secret)
    } else {
        Identity::read(&data, None, secret)
    }
    .map_err(|_| failed())?;
    let doc =
        Document::open_with_identity(bytes.clone(), &identity, limits).map_err(|_| failed())?;
    // Recovery cannot safely persist a private key. Leave the recovery lock unset.
    Ok(Session::from_document(Arc::new(doc), bytes, title))
}

pub(crate) fn key_error(ar: bool) -> slint::SharedString {
    if ar {
        "الملف محمي بشهادة. تحقّق من المفتاح الخاص وعبارة المرور. لملفات P12 وPFX، استخدم PBES2 مع AES-CBC وSHA-256."
    } else {
        "Certificate-protected PDF. Check the key and passphrase. For P12 or PFX, use PBES2 with AES-CBC and SHA-256."
    }
    .into()
}

struct Job {
    edit: EditSession,
    source: PathBuf,
    writer: Arc<dyn PartsWriter>,
    stop: Arc<AtomicBool>,
    consent: bool,
    kind: String,
    people: Vec<Recipient>,
}

/// Whose check it was, in English and in Arabic.
fn checker(by: Validator) -> (&'static str, &'static str) {
    match by {
        Validator::BuiltIn => ("the built-in check", "الفحص المدمج"),
        Validator::VeraPdf => ("veraPDF", "veraPDF"),
    }
}

/// What to do when a veraPDF that is set up can't start. Empty when that is not so.
fn repair() -> (&'static str, &'static str) {
    if archive::verapdf_broken() {
        (
            " veraPDF could not start. Check that Java is installed and that WATHAEQ_VERAPDF_JAR is the full path of its JAR.",
            " تعذّر تشغيل veraPDF. تأكد من أن Java مثبّتة وأن متغيّر البيئة WATHAEQ_VERAPDF_JAR يحمل المسار الكامل لملف JAR.",
        )
    } else {
        ("", "")
    }
}

/// What a file that passed was not checked for. veraPDF has every rule.
fn limits_of(by: Validator) -> (&'static str, &'static str) {
    match by {
        Validator::BuiltIn => (
            " It does not cover every PDF/A rule.",
            " لا يشمل هذا الفحص كل قواعد PDF/A.",
        ),
        Validator::VeraPdf => ("", ""),
    }
}

impl Job {
    fn run(&self) -> Said {
        let error = || {
            failed(
                "Could not export the entire file. No copy was saved.",
                "تعذّر تصدير الملف كاملًا. لم تُحفظ نسخة.",
            )
        };
        if self.kind == "check" {
            let found = archive::validate(self.edit.base_document(), &self.stop);
            let (en, ar) = checker(found.by);
            return match found.result {
                Check::Passed(level) => {
                    let (rest, rest_ar) = limits_of(found.by);
                    done(
                        format!("The original passes {en} for PDF/A-{level}.{rest}"),
                        format!("اجتاز الملف الأصلي {ar} لمستوى PDF/A-{level}.{rest_ar}"),
                    )
                }
                Check::Violations(items) => {
                    let rules = items.join(", ");
                    failed(
                        &format!("Original fails PDF/A checks ({en}). Review {rules}."),
                        &format!("لم يستوفِ الملف الأصلي قواعد PDF/A ({ar}). راجع {rules}."),
                    )
                }
                Check::Incomplete => {
                    let (rest, rest_ar) = repair();
                    failed(
                        &format!("PDF/A check incomplete ({en}). Conformance is unknown.{rest}"),
                        &format!("لم يكتمل فحص PDF/A ({ar}). تعذّر تحديد المطابقة.{rest_ar}"),
                    )
                }
            };
        }
        if (self.edit.requires_decrypt_consent() || self.edit.protection().is_some())
            && !self.consent
        {
            return failed("Confirm saving an unencrypted Compact copy before changing protection or exporting.",
            "فعّل «تأكيد حفظ نسخة غير مشفرة بوضع مضغوط» قبل تغيير الحماية أو التصدير.");
        }
        let mut archived = None;
        let (suffix, bytes) = match self.kind.as_str() {
            "protect" => match self.edit.save_for_recipients(&self.people, self.consent) {
                Ok(bytes) => ("protected.pdf".into(), bytes),
                Err(_) => {
                    return failed(
                        "Check the permissions and remove duplicate certificates.",
                        "راجع الصلاحيات واحذف الشهادات المكرّرة.",
                    )
                }
            },
            "archive" => {
                let copy = wathaeq_render::formats::archive(&self.edit, self.consent, &self.stop);
                let Ok(copy) = copy else {
                    let (rest, rest_ar) = repair();
                    return failed(
                        &format!(
                            "Could not verify a complete PDF/A-2b copy. Nothing was saved.{rest}"
                        ),
                        &format!("تعذّر التحقق من نسخة PDF/A-2b كاملة. لم يُحفظ شيء.{rest_ar}"),
                    );
                };
                archived = Some((copy.by, copy.rendered));
                ("archive.pdf".into(), copy.bytes)
            }
            kind @ ("epub" | "cbz" | "md" | "txt" | "html") => {
                use wathaeq_core::{export_text, TextExportFormat};
                if !self.edit.may_copy() {
                    return failed("This file restricts copying.", "هذا الملف يقيّد النسخ.");
                }
                let Ok(bytes) = self.edit.live_document().and_then(|doc| {
                    let format = match kind {
                        "epub" => return wathaeq_core::epub::export_epub(&doc),
                        "cbz" => return wathaeq_render::formats::comic(&doc, &self.stop),
                        "md" => TextExportFormat::Markdown,
                        "html" => TextExportFormat::Html,
                        _ => TextExportFormat::PlainText,
                    };
                    export_text(&doc, None, format).map(String::into_bytes)
                }) else {
                    return error();
                };
                (format!("export.{kind}"), bytes)
            }
            kind => {
                let Some(format) = OfficeFormat::parse(kind) else {
                    return error();
                };
                if !self.edit.may_copy() {
                    return failed("This file restricts copying.", "هذا الملف يقيّد النسخ.");
                }
                let Ok(bytes) = self
                    .edit
                    .live_document()
                    .and_then(|doc| export_office(&doc, format))
                else {
                    return error();
                };
                (format!("export.{}", format.extension()), bytes)
            }
        };
        if self.stop.load(Ordering::Relaxed) {
            return error();
        }
        match self.writer.exported(&self.source, &suffix, &bytes) {
            Ok(path) => {
                let file = name_of(&path);
                let Some((by, rendered)) = archived else {
                    return done(format!("Saved {file}."), format!("حُفظ {file}."));
                };
                let ((en, ar), (rest, rest_ar)) = (checker(by), limits_of(by));
                let (pictures, pictures_ar) = if rendered {
                    (" with fixed page images", " بصور ثابتة للصفحات")
                } else {
                    ("", "")
                };
                done(
                    format!("Saved {file}{pictures}. It passes {en} for PDF/A-2b.{rest}"),
                    format!("حُفظ {file}{pictures_ar}، واجتاز {ar} لمستوى PDF/A-2b.{rest_ar}"),
                )
            }
            Err(e) => not_written(&e),
        }
    }
}

pub(crate) fn set_writer(tabs: &Rc<TabSet>, win: &ViewerWindow, writer: Arc<dyn PartsWriter>) {
    let ui = win.global::<Portable>();
    let people = Rc::new(RefCell::new(Vec::<Recipient>::new()));
    let clear = Rc::clone(&people);
    let weak = win.as_weak();
    ui.on_clear(move || {
        clear.borrow_mut().clear();
        if let Some(win) = weak.upgrade() {
            let ui = win.global::<Portable>();
            ui.set_recipients("".into());
            ui.set_result("".into());
        }
    });
    let add = Rc::clone(&people);
    let weak = win.as_weak();
    ui.on_add(move |print, copy, change, comment| {
        let Some(win) = weak.upgrade() else { return };
        let ar = win.get_rtl();
        let Some(bytes) = pick(ar, false) else { return };
        let ui = win.global::<Portable>();
        let allowed = Allowed {
            print,
            copy,
            change,
            comment,
        };
        let result =
            Recipient::new(&bytes, allowed).and_then(|person| Ok((person.label()?, person)));
        let Ok((label, person)) = result else {
            ui.set_result(
                if ar {
                    "اختر شهادة RSA سارية بطول 2048 بت على الأقل."
                } else {
                    "Choose a current RSA certificate of at least 2048 bits."
                }
                .into(),
            );
            return;
        };
        let rights = if ar {
            ["طباعة", "نسخ", "تعديل", "تعليق"]
        } else {
            ["Print", "Copy", "Edit", "Comment"]
        };
        let granted = rights
            .into_iter()
            .zip([print, copy, change, comment])
            .filter_map(|(name, yes)| yes.then_some(name))
            .collect::<Vec<_>>();
        let summary = if granted.is_empty() {
            if ar { "قراءة فقط" } else { "Read only" }.to_owned()
        } else {
            granted.join(", ")
        };
        add.borrow_mut().push(person);
        let previous = ui.get_recipients();
        ui.set_recipients(format!("{previous}\n{label}\n{summary}\n").into());
        ui.set_result("".into());
    });
    let cancel = Rc::new(RefCell::new(Arc::new(AtomicBool::new(false))));
    let stop = Rc::clone(&cancel);
    ui.on_stop(move || stop.borrow().store(true, Ordering::Relaxed));
    let tabs = Rc::downgrade(tabs);
    let weak = win.as_weak();
    ui.on_run(move |kind| {
        let (Some(tabs), Some(win)) = (tabs.upgrade(), weak.upgrade()) else {
            return;
        };
        let ui = win.global::<Portable>();
        if ui.get_busy()
            || win.invoke_finish_typing()
            || !win.global::<Markup>().get_question().is_empty()
        {
            return;
        }
        let Some((source, state)) = tabs.showing() else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        cancel.replace(Arc::clone(&stop));
        let guard = ExportFlightGuard::enter(tabs.exports(), &stop);
        let job = Job {
            edit: state.borrow().edit.snapshot(),
            source,
            writer: Arc::clone(&writer),
            stop,
            consent: win.get_allow_decrypt_save(),
            kind: kind.to_string(),
            people: people.borrow().clone(),
        };
        ui.set_busy(true);
        ui.set_result(
            if win.get_rtl() {
                "جارٍ العمل…"
            } else {
                "Working…"
            }
            .into(),
        );
        let weak = weak.clone();
        let result = std::thread::Builder::new()
            .name("wathaeq-export".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.run()))
                    .unwrap_or_else(|_| failed("Export interrupted.", "توقّف التصدير."));
                drop(guard);
                let _ = weak.upgrade_in_event_loop(move |win| {
                    let ui = win.global::<Portable>();
                    ui.set_busy(false);
                    // Changing tabs clears the result. Never attribute a check to another file.
                    if ui.get_result().is_empty() {
                        return;
                    }
                    say(&win, result);
                    let error = win.get_error_text();
                    ui.set_result(if error.is_empty() {
                        win.get_status()
                    } else {
                        error
                    });
                });
            });
        if result.is_err() {
            ui.set_busy(false);
            ui.set_result(
                if win.get_rtl() {
                    "تعذّر بدء العمل."
                } else {
                    "Could not start export."
                }
                .into(),
            );
        }
    });
}
