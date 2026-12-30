// SPDX-License-Identifier: MPL-2.0
//! Signatures with a certificate, in the window: checking them behind it without any network,
//! what is shown about them, and signing a copy in a box that the document has for it.

use super::{
    page_rect_to_view, ChainRow, Session, SignatureEntry, SignatureFacts, Signatures, SignerRow,
    Signing, SlotBox, SlotRow, Tally, ViewerWindow,
};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use wathaeq_core::signature::{
    certificate::{self, SignRequest, SignatureTarget},
    Appearance,
};
use wathaeq_core::{
    verify_offline, ChainRole, ChangeClassification, OfflineVerifier, RevisionSignatureReport,
    SignatureDetails, SignatureKind, SignatureSlot, SignatureStatement,
    StructuredVerificationReport, TrustPolicy, VerificationStatus,
};

type Found = Result<StructuredVerificationReport, String>;
pub(crate) type Boxes = Rc<RefCell<HashMap<usize, Rc<VecModel<SlotBox>>>>>;

// The states of `ui/signatures.slint`.
const UNSIGNED: i32 = 0;
const VALID: i32 = 1;
const UNCONFIRMED: i32 = 2;
const INVALID: i32 = 3;
const CHECKING: i32 = 4;

/// What is known about the signatures of one document. It has no `Debug`, so that nothing prints
/// whose they are.
#[derive(Default)]
pub(crate) struct SignState {
    slots: RefCell<Vec<SignatureSlot>>,
    /// The state of the document in which the boxes were read.
    read: Cell<Option<u64>>,
    found: RefCell<Option<Found>>,
    /// A file that was chosen and cannot be used, in the words of the core.
    unusable: RefCell<Option<String>>,
    /// Somebody asked for a check that the changes here, or the encryption, rule out.
    blocked: Cell<bool>,
    shown: Cell<usize>,
    trusted: RefCell<Option<PathBuf>>,
    certificate: RefCell<Option<PathBuf>>,
    private_key: RefCell<Option<PathBuf>>,
}

fn level(status: &VerificationStatus) -> i32 {
    match status {
        VerificationStatus::Valid => VALID,
        VerificationStatus::Invalid(_) => INVALID,
        _ => UNCONFIRMED,
    }
}

impl Session {
    fn edited(&self) -> bool {
        self.edit.is_dirty() || self.edit.revision() != 0
    }

    /// Why the file cannot be checked or signed as it is now.
    fn sign_obstacle(&self, a: usize) -> Option<&'static str> {
        if self.edited() {
            Some(
                [
                    "Save your changes, then open the saved file to check or sign it.",
                    "احفظ تغييراتك، ثم افتح الملف المحفوظ لفحصه أو توقيعه.",
                ][a],
            )
        } else if self.edit.requires_decrypt_consent() {
            Some(
                [
                    "Signatures in an encrypted file can't be checked or added here.",
                    "لا يمكن هنا فحص التوقيعات في ملف مشفر أو إضافتها إليه.",
                ][a],
            )
        } else {
            None
        }
    }

    /// The state of one checked signature. What holds for the file that was opened says nothing
    /// about it with changes.
    fn level_of(&self, report: &RevisionSignatureReport) -> i32 {
        match level(&report.status()) {
            VALID if self.edited() => UNCONFIRMED,
            other => other,
        }
    }

    pub(crate) fn signature_tally(&self) -> Option<Tally> {
        let found = self.signs.found.borrow();
        let Some(Ok(report)) = found.as_ref() else {
            return None;
        };
        let signatures = &report.document.signatures;
        if signatures.is_empty() {
            return None;
        }
        let count = |wanted: i32| {
            signatures
                .iter()
                .filter(|s| self.level_of(s) == wanted)
                .count()
        };
        Some(Tally {
            total: signatures.len(),
            valid: count(VALID),
            invalid: count(INVALID),
        })
    }

    fn read_slots(&self) {
        if self.signs.read.replace(Some(self.doc_revision)) != Some(self.doc_revision) {
            *self.signs.slots.borrow_mut() = self.doc.signature_slots();
        }
    }
}

/// Keeps text that runs the other way from mixing with what is around it.
fn apart(text: &str) -> String {
    format!("\u{2068}{text}\u{2069}")
}

fn status_text(state: i32, a: usize) -> &'static str {
    match state {
        VALID => ["Valid signature", "توقيع صالح"][a],
        INVALID => ["Not valid", "غير صالح"][a],
        CHECKING => ["Checking…", "جارٍ الفحص…"][a],
        UNSIGNED => ["Not signed", "غير موقّعة"][a],
        _ => ["Not confirmed", "غير مؤكد"][a],
    }
}

/// The reasons that the core gives, in words.
fn explain(why: &str, a: usize) -> Option<&'static str> {
    Some(
        match why {
            "Digest mismatch" => [
                "The signed part of the file was changed after signing.",
                "تغيّر الجزء الموقّع من الملف بعد التوقيع.",
            ],
            "Signature failed" => [
                "The signature was not made with this certificate.",
                "لم يُنشأ هذا التوقيع بهذه الشهادة.",
            ],
            "Signing certificate mismatch" => [
                "The signature names a different certificate from the one it holds.",
                "يذكر التوقيع شهادة غير الشهادة التي يحملها.",
            ],
            "Expired or not yet active" => [
                "The certificate was outside its dates.",
                "كانت الشهادة خارج فترة صلاحيتها.",
            ],
            "Certificate usage" => [
                "The certificate is not meant for signing documents.",
                "الشهادة غير مخصصة لتوقيع المستندات.",
            ],
            "Untrusted" => [
                "The certificate does not lead to one that you trust.",
                "لا تصل سلسلة الشهادة إلى شهادة تثق بها.",
            ],
            "Timestamp imprint mismatch" => [
                "The timestamp belongs to something else.",
                "الختم الزمني يخص شيئًا آخر.",
            ],
            "Timestamp signature failed" => [
                "The timestamp itself is not genuine.",
                "الختم الزمني نفسه غير سليم.",
            ],
            "Timestamp algorithm" => [
                "The timestamp uses a method that is not supported.",
                "يستخدم الختم الزمني طريقة غير مدعومة.",
            ],
            "Unreadable timestamp" => ["The timestamp can't be read.", "تتعذّر قراءة الختم الزمني."],
            "Unauthorized timestamp authority" => [
                "The timestamp comes from a certificate that may not issue timestamps.",
                "صدر الختم الزمني بشهادة لا يحق لها إصدار أختام زمنية.",
            ],
            "Untrusted timestamp authority" => [
                "The timestamp does not lead to an authority that you trust.",
                "لا يعود الختم الزمني إلى جهة تثق بها.",
            ],
            "Timestamp authority revoked" => [
                "The certificate behind the timestamp was revoked.",
                "أُلغيت شهادة الجهة التي أصدرت الختم الزمني.",
            ],
            "Timestamp from the future" => [
                "The timestamp lies in the future.",
                "تاريخ الختم الزمني في المستقبل.",
            ],
            "No revocation evidence" => [
                "The file doesn't show whether the certificate was revoked.",
                "لا يبيّن الملف هل أُلغيت الشهادة أم لا.",
            ],
            "Revoked" => ["The certificate was revoked.", "أُلغيت الشهادة."],
            "Legacy SHA-1" => [
                "It uses SHA-1, which is too weak to rely on.",
                "يستخدم \u{2068}SHA-1\u{2069}، وهي طريقة أضعف من أن يُعتمد عليها.",
            ],
            "CMS" | "unsupported signature type or subfilter" => [
                "This kind of signature is not supported.",
                "هذا النوع من التوقيعات غير مدعوم.",
            ],
            _ => return None,
        }[a],
    )
}

fn reason(status: &VerificationStatus, a: usize) -> &'static str {
    match status {
        VerificationStatus::Invalid(why) => {
            explain(why, a).unwrap_or(["The signature is damaged.", "التوقيع تالف."][a])
        }
        VerificationStatus::Indeterminate(why) | VerificationStatus::Unsupported(why) => {
            explain(why, a).unwrap_or(["This could not be checked.", "تعذّر فحص هذا."][a])
        }
        VerificationStatus::NotChecked => ["Not checked", "لم يُفحص"][a],
        VerificationStatus::Valid => "",
    }
}

/// Why the verdict is what it is.
fn note(s: &RevisionSignatureReport, edited: bool, a: usize) -> String {
    let status = s.status();
    match level(&status) {
        VALID if edited => [
            "It was valid when the file was opened. The file was changed here since then.",
            "كان صالحًا عند فتح الملف، لكن الملف عُدّل هنا بعد ذلك.",
        ][a]
            .into(),
        VALID if s.covers_whole_document => [
            "The file has not changed since it was signed, and you trust the certificate behind it.",
            "لم يتغيّر الملف منذ توقيعه، والشهادة التي وراءه موثوقة لديك.",
        ][a]
            .into(),
        VALID => [
            "It covers an earlier version of the file. Only permitted changes came after it.",
            "يغطي التوقيع نسخة سابقة من الملف، ولم تأتِ بعدها إلا تغييرات مسموحة.",
        ][a]
            .into(),
        INVALID => {
            let changed = matches!(
                s.later_changes,
                ChangeClassification::DisallowedModification(_)
            );
            let broken = [&s.structural_integrity, &s.crypto_integrity]
                .iter()
                .any(|v| level(v) == INVALID);
            if changed && !broken {
                [
                    "The file was changed after signing in a way that is not permitted.",
                    "عُدّل الملف بعد التوقيع تعديلًا غير مسموح.",
                ][a]
                    .into()
            } else {
                reason(&status, a).into()
            }
        }
        _ => {
            if s.crypto_integrity != VerificationStatus::Valid {
                return match &s.crypto_integrity {
                    VerificationStatus::NotChecked => {
                        ["It was not checked.", "لم يُفحص هذا التوقيع."][a].into()
                    }
                    other => reason(other, a).into(),
                };
            }
            let mut out = vec![[
                "The signed part of the file has not changed, but not everything about the signature could be confirmed.",
                "لم يتغيّر الجزء الموقّع من الملف، لكن تعذّر تأكيد كل ما يخص التوقيع.",
            ][a]];
            let trust = match s.trust_policy {
                TrustPolicy::Current => &s.current_trust,
                _ => &s.historical_trust,
            };
            if *trust != VerificationStatus::Valid && *trust != VerificationStatus::NotChecked {
                out.push(reason(trust, a));
            }
            if matches!(s.later_changes, ChangeClassification::Unverifiable(_)) {
                out.push(
                    [
                        "What changed after signing could not be checked.",
                        "تعذّر فحص ما تغيّر بعد التوقيع.",
                    ][a],
                );
            }
            out.join(" ")
        }
    }
}

/// A PDF date as people write it. Anything else is left out.
fn said_time(raw: &str) -> Option<String> {
    let d = raw.strip_prefix("D:").unwrap_or(raw);
    let digits = d.bytes().take_while(u8::is_ascii_digit).count();
    if digits < 8 {
        return None;
    }
    let mut out = format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..8]);
    if digits >= 12 {
        out.push_str(&format!(" {}:{}", &d[8..10], &d[10..12]));
        let zone: String = d[digits..]
            .chars()
            .filter(|c| matches!(c, '+' | '-' | 'Z' | '0'..='9'))
            .take(5)
            .collect();
        if zone.starts_with('Z') {
            out.push_str(" UTC");
        } else if zone.len() == 5 && zone.starts_with(['+', '-']) {
            out.push_str(&format!(" {}:{}", &zone[..3], &zone[3..]));
        }
    }
    Some(out)
}

fn signer_name(s: &RevisionSignatureReport, d: &SignatureDetails, a: usize) -> String {
    let unproven = ["not proven", "غير مثبت"][a];
    match (&d.signer, &s.claims.name) {
        (Some(name), _) => apart(name),
        (None, Some(name)) => format!("{} ({unproven})", apart(name)),
        _ => ["Unknown", "غير معروف"][a].into(),
    }
}

fn row_name(s: &RevisionSignatureReport, d: &SignatureDetails, a: usize) -> String {
    if s.kind == SignatureKind::DocTimeStamp {
        return ["Document timestamp", "ختم زمني للمستند"][a].into();
    }
    let known = d.signer.as_ref().or(s.claims.name.as_ref());
    known
        .or(s.field_name.as_ref())
        .map_or_else(|| ["Unknown", "غير معروف"][a].into(), |n| apart(n))
}

fn facts(
    s: &RevisionSignatureReport,
    d: &SignatureDetails,
    state: i32,
    edited: bool,
    a: usize,
) -> SignatureFacts {
    let stale = edited && level(&s.status()) == VALID;
    let date = match (&d.trusted_time_utc, &s.claims.time) {
        (Some(time), _) => apart(&format!("{time} UTC")),
        (None, Some(time)) => said_time(time).map_or_else(
            || ["Unknown", "غير معروف"][a].into(),
            |time| {
                format!(
                    "{} ({})",
                    apart(&time),
                    [
                        "by the signer's computer, not proven",
                        "حسب ساعة جهاز الموقّع، غير مثبت",
                    ][a]
                )
            },
        ),
        _ => ["Not given", "غير مذكور"][a].into(),
    };
    let format = match (s.profile.label(), &s.claims.sub_filter) {
        (Some(level), Some(kind)) => apart(&format!("{level} · {kind}")),
        (Some(level), None) => apart(level),
        (None, Some(kind)) => apart(kind),
        _ => ["Unknown", "غير معروفة"][a].into(),
    };
    let digest = if s.range_digest == [0; 32] {
        ["Unknown", "غير معروفة"][a].into()
    } else {
        let groups: Vec<String> = s
            .range_digest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair.iter().map(|b| format!("{b:02x}")).collect())
            .collect();
        apart(&groups.join(" "))
    };
    let stamp = match &s.trusted_time {
        VerificationStatus::Valid => {
            let time = d.trusted_time_utc.as_deref().unwrap_or_default();
            let time = apart(&format!("{time} UTC"));
            match &d.timestamp_authority {
                Some(authority) => format!("{time}\n{}", apart(authority)),
                None => time,
            }
        }
        VerificationStatus::NotChecked => {
            ["No trusted timestamp", "لا يوجد ختم زمني موثوق"][a].into()
        }
        other => reason(other, a).into(),
    };
    let revocation = match &s.revocation {
        VerificationStatus::Valid => [
            "Not revoked, by the evidence in the file",
            "لم تُلغَ، حسب الأدلة الموجودة في الملف",
        ][a]
            .into(),
        other => reason(other, a).to_string(),
    };
    let claim = |text: &Option<String>| text.as_deref().map(apart).unwrap_or_default();
    SignatureFacts {
        state,
        status: if stale {
            ["Changed since the check", "عُدّل الملف بعد الفحص"][a]
        } else {
            status_text(state, a)
        }
        .into(),
        note: note(s, edited, a).into(),
        signer: signer_name(s, d, a).into(),
        date: date.into(),
        reason: claim(&s.claims.reason).into(),
        location: claim(&s.claims.location).into(),
        format: format.into(),
        digest: digest.into(),
        stamp: stamp.into(),
        stamp_state: level(&s.trusted_time),
        revocation: revocation.into(),
        revocation_state: level(&s.revocation),
    }
}

fn chain(d: &SignatureDetails, a: usize) -> Vec<ChainRow> {
    d.chain
        .iter()
        .enumerate()
        .map(|(depth, node)| {
            let role = match node.role {
                ChainRole::Root => ["Root", "الجذر"],
                ChainRole::Intermediate => ["Issuer", "المُصدر"],
                ChainRole::Leaf => ["Signer", "الموقّع"],
            }[a];
            let day = |time: &str| apart(time.get(..10).unwrap_or(time));
            let mut about = format!(
                "{} {} {} · {} {}",
                day(&node.not_before_utc),
                ["to", "إلى"][a],
                day(&node.not_after_utc),
                ["Serial", "الرقم التسلسلي"][a],
                apart(&node.serial_hex),
            );
            if node.status != VerificationStatus::Valid
                && node.status != VerificationStatus::NotChecked
            {
                about.push('\n');
                about.push_str(reason(&node.status, a));
            }
            ChainRow {
                role: role.into(),
                name: apart(&node.subject).into(),
                note: about.into(),
                state: level(&node.status),
                depth: depth as i32,
            }
        })
        .collect()
}

/// The half of a message of the core that is in the language of the window.
fn half(text: &str, a: usize) -> Option<&str> {
    let (en, ar) = text.split_once(" / ")?;
    Some([en, ar][a])
}

fn check_problem(err: &str, a: usize) -> String {
    half(err, a).map_or_else(
        || {
            [
                "The earlier versions of this file can't be read, so its signatures can't be checked.",
                "تتعذّر قراءة النسخ السابقة من هذا الملف، لذلك لا يمكن فحص توقيعاته.",
            ][a]
                .into()
        },
        str::to_owned,
    )
}

fn sign_problem(err: &str, a: usize) -> String {
    if let Some(text) = half(err, a) {
        return text.to_owned();
    }
    if err.contains("compressed") {
        return [
            "This file keeps the box in a compressed part, where it can't be signed here.",
            "يحفظ هذا الملف الخانة في جزء مضغوط، ولا يمكن توقيعها هنا.",
        ][a]
            .into();
    }
    if a == 1 {
        "تعذّر التوقيع في هذه الخانة.".into()
    } else {
        format!("This box couldn't be signed ({err}).")
    }
}

/// The names of the files only: where they are is nobody's business on a shared screen.
fn file_name(path: &RefCell<Option<PathBuf>>) -> slint::SharedString {
    path.borrow()
        .as_deref()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().as_ref().into())
        .unwrap_or_default()
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    Rc::new(VecModel::from(rows)).into()
}

/// Show what is known about the signatures now, in the language of the window.
pub(crate) fn sync(win: &ViewerWindow, session: &Session) {
    let ui = win.global::<Signatures>();
    let a = usize::from(win.get_rtl());
    let edited = session.edited();
    let checking = ui.get_checking();
    session.read_slots();
    let signs = &session.signs;
    let found = signs.found.borrow();
    let report = match found.as_ref() {
        Some(Ok(report)) if !checking => Some(report),
        _ => None,
    };

    let problem = if signs.blocked.get() {
        session.sign_obstacle(a).unwrap_or_default().to_string()
    } else if let Some(err) = signs.unusable.borrow().as_deref() {
        check_problem(err, a)
    } else if let (Some(Err(err)), false) = (found.as_ref(), checking) {
        check_problem(err, a)
    } else {
        String::new()
    };
    ui.set_problem(problem.into());
    ui.set_trusted(file_name(&signs.trusted));
    ui.set_certificate(file_name(&signs.certificate));
    ui.set_private_key(file_name(&signs.private_key));

    // Before the check only what the file claims is known.
    let waiting = if checking { CHECKING } else { UNCONFIRMED };
    let mut entries = Vec::new();
    // By the name of the field: which signature is in it, and its state.
    let mut in_field: HashMap<&str, (i32, i32)> = HashMap::new();
    if let Some(report) = report {
        for (i, (s, d)) in report
            .document
            .signatures
            .iter()
            .zip(&report.details)
            .enumerate()
        {
            let state = session.level_of(s);
            if let Some(field) = s.field_name.as_deref() {
                in_field.insert(field, (i as i32, state));
            }
            let time = d.trusted_time_utc.clone();
            let time = time.or_else(|| s.claims.time.as_deref().and_then(said_time));
            entries.push((row_name(s, d, a), time.unwrap_or_default(), state));
        }
    } else {
        for (i, s) in session.doc.security_report().signatures.iter().enumerate() {
            in_field.insert(&s.field_name, (i as i32, waiting));
            let name = s.signer_name.as_deref().unwrap_or(&s.field_name);
            let time = s.signing_time.as_deref().and_then(said_time);
            entries.push((apart(name), time.unwrap_or_default(), waiting));
        }
    }

    let shown = signs.shown.get().min(entries.len().saturating_sub(1));
    signs.shown.set(shown);
    ui.set_shown(shown as i32);
    let known = report.and_then(|r| {
        Some((
            r.document.signatures.get(shown)?,
            r.details.get(shown)?,
            entries.get(shown)?.2,
        ))
    });
    match known {
        Some((s, d, state)) => {
            ui.set_facts(facts(s, d, state, edited, a));
            ui.set_chain(model(chain(d, a)));
        }
        None => {
            let unknown = ["Not checked yet", "لم يُفحص بعد"][a];
            ui.set_facts(SignatureFacts {
                state: waiting,
                status: status_text(waiting, a).into(),
                signer: entries
                    .get(shown)
                    .map(|e| e.0.as_str().into())
                    .unwrap_or_default(),
                date: unknown.into(),
                format: unknown.into(),
                digest: unknown.into(),
                stamp: unknown.into(),
                stamp_state: waiting,
                revocation: unknown.into(),
                revocation_state: waiting,
                ..SignatureFacts::default()
            });
            ui.set_chain(ModelRc::default());
        }
    }

    // The least good of them, and of the document as a whole.
    let rank = |state: i32| [0, 1, 3, 4, 2][state.clamp(0, 4) as usize];
    let whole = report
        .filter(|r| !r.document.signatures.is_empty() && !edited)
        .map(|r| level(&r.document.overall));
    let overall = entries
        .iter()
        .map(|e| e.2)
        .chain(whole)
        .max_by_key(|s| rank(*s))
        .unwrap_or(UNSIGNED);
    ui.set_overall(overall);
    ui.set_verdict(
        if entries.is_empty() {
            ["No signatures", "لا توجد توقيعات"][a]
        } else {
            match overall {
                VALID => ["All signatures are valid", "كل التوقيعات صالحة"][a],
                INVALID => ["A signature is not valid", "يوجد توقيع غير صالح"][a],
                CHECKING => ["Checking the signatures…", "جارٍ فحص التوقيعات…"][a],
                _ => ["Not everything is confirmed", "لم يُؤكد كل شيء"][a],
            }
        }
        .into(),
    );

    let mut rows = Vec::new();
    let mut boxes: HashMap<usize, Vec<SlotBox>> = HashMap::new();
    for (index, slot) in signs.slots.borrow().iter().enumerate() {
        let Ok(info) = session.doc.page_info(slot.page) else {
            continue;
        };
        let (entry, state) = if slot.signed {
            in_field
                .get(slot.name.as_str())
                .copied()
                .unwrap_or((-1, waiting))
        } else {
            (-1, UNSIGNED)
        };
        let name = apart(&slot.name);
        let said = if state == UNSIGNED && slot.locked {
            ["Locked", "مقفلة"][a]
        } else {
            status_text(state, a)
        };
        let page = slot.page + 1;
        let place = [format!("Page {page}"), format!("الصفحة {page}")][a].clone();
        let r = page_rect_to_view(info, session.options.rotation, slot.rect);
        boxes.entry(slot.page).or_default().push(SlotBox {
            index: index as i32,
            entry,
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
            state,
            open: slot.is_open(),
            spoken: if slot.is_open() {
                format!("{}: {name}", ["Sign here", "وقّع هنا"][a])
            } else {
                format!("{name}: {said}")
            }
            .into(),
        });
        rows.push(SlotRow {
            index: index as i32,
            entry,
            page: slot.page as i32,
            y: r.y,
            spoken: format!("{}{name}, {place}, {said}", ["Go to ", "انتقل إلى "][a]).into(),
            name: name.into(),
            status: format!("{place} · {said}").into(),
            state,
            open: slot.is_open(),
        });
    }
    ui.set_slots(model(rows));
    {
        let mut kept = session.sign_boxes.borrow_mut();
        kept.clear();
        kept.extend(
            boxes
                .into_iter()
                .map(|(page, list)| (page, Rc::new(VecModel::from(list)))),
        );
    }
    ui.set_version(ui.get_version().wrapping_add(1));

    win.set_signatures(model(
        entries
            .iter()
            .map(|(name, detail, state)| SignatureEntry {
                signer: name.into(),
                detail: detail.into(),
                state: *state,
                status: status_text(*state, a).into(),
            })
            .collect(),
    ));
    ui.set_signers(model(
        entries
            .into_iter()
            .map(|(name, _, state)| {
                let status = status_text(state, a);
                SignerRow {
                    spoken: format!("{name}: {status}").into(),
                    name: name.into(),
                    status: status.into(),
                    state,
                }
            })
            .collect(),
    ));
    super::show_security(win, session);
}

/// Nothing of the last file stays while another one comes.
pub(crate) fn clear(win: &ViewerWindow) {
    let ui = win.global::<Signatures>();
    ui.set_available(false);
    ui.set_generation(ui.get_generation().wrapping_add(1));
    ui.set_checking(false);
    ui.set_slot(-1);
    ui.set_focused(-1);
    ui.set_problem("".into());
    ui.set_trouble("".into());
    ui.set_name("".into());
    ui.set_reason("".into());
    ui.set_location("".into());
    ui.set_signers(ModelRc::default());
    ui.set_chain(ModelRc::default());
    ui.set_slots(ModelRc::default());
}

/// An answer of the thread that checks, with the number of its check.
type Inbox = Arc<Mutex<Option<(i32, Found)>>>;

struct Desk {
    weak: slint::Weak<ViewerWindow>,
    state: Rc<RefCell<Session>>,
    inbox: Inbox,
}

impl Desk {
    fn check(&self) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let ui = win.global::<Signatures>();
        // Whatever an earlier check still finds is about other roots or an older file.
        let generation = ui.get_generation().wrapping_add(1);
        ui.set_generation(generation);
        let session = self.state.borrow();
        let blocked = session.sign_obstacle(0).is_some();
        session.signs.blocked.set(blocked);
        session.signs.unusable.take();
        ui.set_checking(!blocked);
        if !blocked {
            let doc = Arc::clone(session.document());
            let trusted = session.signs.trusted.borrow().clone();
            let (weak, inbox) = (self.weak.clone(), Arc::clone(&self.inbox));
            let spawned = std::thread::Builder::new()
                .name("wathaeq-signatures".into())
                .spawn(move || {
                    // Whatever happens, the window must not wait for ever.
                    let work = std::panic::AssertUnwindSafe(|| {
                        verify_offline(doc.raw_pdf().data().as_ref(), trusted.as_deref())
                    });
                    let found = std::panic::catch_unwind(work)
                        .unwrap_or_else(|_| Err("the check stopped".into()));
                    {
                        let mut inbox = inbox.lock().unwrap_or_else(PoisonError::into_inner);
                        if inbox.as_ref().is_none_or(|(g, _)| *g <= generation) {
                            *inbox = Some((generation, found));
                        }
                    }
                    let _ = weak.upgrade_in_event_loop(move |win| {
                        win.global::<Signatures>().invoke_arrived(generation);
                    });
                });
            if spawned.is_err() {
                ui.set_checking(false);
                *session.signs.found.borrow_mut() = Some(Err("no thread".into()));
            }
        }
        sync(&win, &session);
    }

    fn arrived(&self, generation: i32) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let ui = win.global::<Signatures>();
        if generation != ui.get_generation() {
            return;
        }
        let found = {
            let mut inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
            inbox.take_if(|(g, _)| *g == generation)
        };
        let Some((_, found)) = found else { return };
        ui.set_checking(false);
        let session = self.state.borrow();
        *session.signs.found.borrow_mut() = Some(found);
        sync(&win, &session);
    }

    fn chosen(&self, which: i32, path: &str) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        if path.is_empty() {
            return;
        }
        let path = PathBuf::from(path);
        let session = self.state.borrow();
        let signs = &session.signs;
        match which {
            0 => {
                // A file that is no list of certificates must not take the place of a good one.
                let usable = OfflineVerifier::new(Some(&path));
                *signs.unusable.borrow_mut() = usable.as_ref().err().cloned();
                if usable.is_ok() {
                    *signs.trusted.borrow_mut() = Some(path);
                    self.check();
                    return;
                }
            }
            1 => *signs.certificate.borrow_mut() = Some(path),
            _ => *signs.private_key.borrow_mut() = Some(path),
        }
        win.global::<Signatures>().set_trouble("".into());
        sync(&win, &session);
    }

    fn start(&self, index: i32) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let session = self.state.borrow();
        let a = usize::from(win.get_rtl());
        if let Some(obstacle) = session.sign_obstacle(a) {
            win.set_error_text(obstacle.into());
            return;
        }
        let slots = session.signs.slots.borrow();
        let Some(slot) = usize::try_from(index).ok().and_then(|i| slots.get(i)) else {
            return;
        };
        if !slot.is_open() {
            return;
        }
        win.set_error_text("".into());
        win.global::<Signing>().set_open(false);
        let ui = win.global::<Signatures>();
        ui.set_trouble("".into());
        let page = slot.page + 1;
        ui.set_slot_name(
            if a == 1 {
                format!("{}، الصفحة {page}", apart(&slot.name))
            } else {
                format!("{}, page {page}", apart(&slot.name))
            }
            .into(),
        );
        ui.set_slot(index);
    }

    /// Write the signed copy to a new file and open that.
    fn sign_to(&self, dest: &str) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let ui = win.global::<Signatures>();
        let a = usize::from(win.get_rtl());
        if dest.is_empty() {
            return;
        }
        let signed = {
            let session = self.state.borrow();
            let slots = session.signs.slots.borrow();
            let slot = usize::try_from(ui.get_slot())
                .ok()
                .and_then(|i| slots.get(i));
            let certificate = session.signs.certificate.borrow();
            let key = session.signs.private_key.borrow();
            let (Some(slot), Some(certificate), Some(key)) =
                (slot, certificate.as_deref(), key.as_deref())
            else {
                return;
            };
            if let Some(obstacle) = session.sign_obstacle(a) {
                Err(obstacle.to_string())
            } else {
                let (name, reason, location) = (ui.get_name(), ui.get_reason(), ui.get_location());
                let request = SignRequest {
                    target: SignatureTarget::Slot(slot),
                    statement: SignatureStatement {
                        name: name.trim(),
                        reason: reason.trim(),
                        location: location.trim(),
                    },
                    appearance: Appearance {
                        text: name.trim().to_owned(),
                        ..Appearance::default()
                    },
                };
                let pdf = session.document().raw_pdf().data().as_ref().to_vec();
                certificate::sign_with(pdf, certificate, key, request)
                    .map_err(|e| sign_problem(&e, a))
            }
        };
        let written = signed.and_then(|data| {
            wathaeq_core::write_atomic_create_new(Path::new(dest), &data).map_err(|_| {
                [
                    "The copy couldn't be saved. Choose a new file name in a folder you can write to.",
                    "تعذّر حفظ النسخة. اختر اسمًا جديدًا في مجلد يمكنك الكتابة فيه.",
                ][a]
                    .to_string()
            })
        });
        match written {
            Ok(_) => {
                ui.set_slot(-1);
                ui.set_trouble("".into());
                win.set_status(
                    [
                        "Signed copy saved. The open file has not changed.",
                        "حُفظت نسخة موقّعة. لم يتغيّر الملف المفتوح.",
                    ][a]
                        .into(),
                );
                // The copy comes to this window with callbacks of its own, which cannot take the
                // place of this one while it runs. There the signatures are checked from the start.
                let (weak, dest) = (self.weak.clone(), slint::SharedString::from(dest));
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(win) = weak.upgrade() {
                        win.invoke_open_document(dest);
                    }
                });
            }
            Err(message) => ui.set_trouble(message.into()),
        }
    }
}

/// Ask for a PEM file. `None` when nothing was chosen.
fn ask(which: i32, a: usize) -> Option<PathBuf> {
    let title = match which {
        0 => ["Certificates that you trust", "شهادات تثق بها"],
        1 => [
            "Signer certificate chain (PEM)",
            "سلسلة شهادة الموقّع (\u{2068}PEM\u{2069})",
        ],
        _ => [
            "Unencrypted PKCS#8 PEM private key",
            "المفتاح الخاص غير المشفر (\u{2068}PKCS#8 PEM\u{2069})",
        ],
    }[a];
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter("PEM", &["pem", "crt", "cer", "key"])
        .pick_file()
}

/// Wire the window to the signatures of a document, and check them if there are any.
pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
    let ui = win.global::<Signatures>();
    clear(win);
    ui.set_available(true);
    let desk = Rc::new(Desk {
        weak: win.as_weak(),
        state: Rc::clone(state),
        inbox: Inbox::default(),
    });
    let boxes: Boxes = Rc::clone(&state.borrow().sign_boxes);
    ui.on_boxes(move |page, _| {
        let page = page.max(0) as usize;
        match boxes.borrow().get(&page) {
            Some(model) => Rc::clone(model).into(),
            None => ModelRc::default(),
        }
    });
    let d = Rc::clone(&desk);
    ui.on_check(move || d.check());
    let d = Rc::clone(&desk);
    ui.on_arrived(move |generation| d.arrived(generation));
    let d = Rc::clone(&desk);
    ui.on_choose(move |index| {
        let Some(win) = d.weak.upgrade() else { return };
        let session = d.state.borrow();
        session.signs.shown.set(index.max(0) as usize);
        sync(&win, &session);
    });
    let d = Rc::clone(&desk);
    ui.on_start(move |index| d.start(index));
    let d = Rc::clone(&desk);
    ui.on_pick(move |which| {
        let Some(win) = d.weak.upgrade() else { return };
        if let Some(path) = ask(which, usize::from(win.get_rtl())) {
            d.chosen(which, &path.to_string_lossy());
        }
    });
    let d = Rc::clone(&desk);
    ui.on_chosen(move |which, path| d.chosen(which, &path));
    let d = Rc::clone(&desk);
    ui.on_forget_trusted(move || {
        d.state.borrow().signs.trusted.take();
        d.check();
    });
    let d = Rc::clone(&desk);
    ui.on_apply(move || {
        let Some(win) = d.weak.upgrade() else { return };
        let dest = rfd::FileDialog::new()
            .set_title(
                [
                    "Save signed copy to a new file",
                    "حفظ النسخة الموقّعة في ملف جديد",
                ][usize::from(win.get_rtl())],
            )
            .add_filter("PDF", &["pdf"])
            .set_file_name("signed.pdf")
            .save_file();
        if let Some(dest) = dest {
            d.sign_to(&dest.to_string_lossy());
        }
    });
    let d = Rc::clone(&desk);
    ui.on_sign_to(move |dest| d.sign_to(&dest));

    let unchecked = {
        let session = state.borrow();
        let fresh = session.signs.found.borrow().is_none();
        fresh
            && !session.doc.security_report().signatures.is_empty()
            && session.sign_obstacle(0).is_none()
    };
    if unchecked {
        desk.check();
    } else {
        sync(win, &state.borrow());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_dates_are_read_and_nonsense_is_not() {
        for (raw, said) in [
            ("D:20261223101500Z", Some("2026-12-23 10:15 UTC")),
            ("D:20261223101500+03'00'", Some("2026-12-23 10:15 +03:00")),
            ("20261223", Some("2026-12-23")),
            ("D:2026", None),
            ("بالأمس", None),
            ("", None),
        ] {
            assert_eq!(said_time(raw).as_deref(), said, "{raw}");
        }
    }

    #[test]
    fn only_a_status_that_passed_everything_is_valid() {
        use VerificationStatus::*;
        assert_eq!(level(&Valid), VALID);
        assert_eq!(level(&Invalid("Revoked".into())), INVALID);
        for open in [
            NotChecked,
            Indeterminate("No revocation evidence".into()),
            Unsupported("CMS".into()),
        ] {
            assert_eq!(level(&open), UNCONFIRMED);
        }
    }

    #[test]
    fn every_message_is_in_the_language_of_the_window() {
        assert_eq!(half("Invalid PEM / ملف شهادة تالف", 0), Some("Invalid PEM"));
        assert_eq!(
            half("Invalid PEM / ملف شهادة تالف", 1),
            Some("ملف شهادة تالف")
        );
        for err in ["compressed reserved signature widget", "stale slot"] {
            assert!(sign_problem(err, 1)
                .chars()
                .all(|c| !c.is_ascii_alphabetic()));
        }
    }
}
