// SPDX-License-Identifier: MPL-2.0
//! Interactive AcroForm inspection, RTL Arabic form filling, appearance stream generation,
//! and zero-script safety for Wathaeq (#17).
//!
//! Safety & compatibility guarantees:
//! - Pure-Rust, `#![forbid(unsafe_code)]`, `wasm32`-clean.
//! - **Zero scripts ever execute**: `/CO`, `/AA`, `/A /JavaScript`, and document `/JavaScript`
//!   are strictly inspected and reported in plain English & Arabic (`has_ignored_scripts`) so
//!   the user knows form calculation/validation scripts are intentionally ignored.
//! - **Arabic contextual joining in saved files**: generates self-contained `/AP /N` Form
//!   XObject appearance streams via [`crate::overlay::form_field_appearance`] with real Arabic
//!   joining, Lam-Alef ligatures, BiDi reordering, and `/ToUnicode` CMaps so saved filled forms
//!   display accurately in Poppler, pdf.js, Acrobat Reader, Chrome, and Apple Preview.
//! - Bounded & cycle-safe against hostile PDFs (`MAX_FORM_FIELDS`, `visited` set, `max_depth`).

use crate::document::{Document, Rect};
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::overlay::form_field_appearance;
use crate::security::decode_pdf_string_bounded;
use crate::writer::{convert_dict_preserving_refs, PdfBuilder, PdfVal};
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier,
    String as HString,
};
use hayro_syntax::page::Rotation;
use hayro_syntax::xref::XRef;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Maximum interactive form fields parsed per document (hostile-file safety bound).
pub const MAX_FORM_FIELDS: usize = 2048;

/// Maximum length in bytes of a single filled form text value.
pub const MAX_FORM_VALUE_BYTES: usize = 16 * 1024;

/// Maximum options parsed for a single choice/radio field.
pub const MAX_CHOICE_OPTIONS: usize = 256;

/// Interactive AcroForm field type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormFieldKind {
    /// Single-line or multi-line text input (`/FT /Tx`).
    Text {
        /// True when bit 13 (`1 << 12`) of `/Ff` is set.
        multiline: bool,
        /// Optional `/MaxLen` character cap.
        max_len: Option<usize>,
        /// Text alignment `/Q` (`0` = left, `1` = center, `2` = right).
        quadding: i32,
    },
    /// Toggle checkbox (`/FT /Btn`, not push-button and not radio).
    Checkbox {
        /// PDF name used when checked (e.g. `"Yes"` or `"On"`).
        on_state: String,
    },
    /// Mutually exclusive radio button group (`/FT /Btn` with radio flag bit 16).
    Radio {
        /// Available option names (excluding `"Off"`).
        options: Vec<String>,
    },
    /// Dropdown combo box or scrollable list box (`/FT /Ch`).
    Choice {
        /// Available choice display/export options.
        options: Vec<String>,
        /// True if user may enter custom text (combo box Edit flag bit 19).
        editable: bool,
    },
    /// Cryptographic digital signature field (`/FT /Sig`) — always read-only in form filler.
    SignatureReadOnly,
}

/// Typed value of an interactive AcroForm field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormValue {
    /// Text or choice string value.
    Text(String),
    /// Checkbox on/off state.
    Bool(bool),
    /// Selected radio or choice option name (`""` / `"Off"` when unselected).
    Choice(String),
}

impl FormValue {
    /// Display string representation for UI inputs and summaries.
    pub fn as_display_string(&self) -> String {
        match self {
            Self::Text(s) | Self::Choice(s) => s.clone(),
            Self::Bool(true) => "Yes".to_string(),
            Self::Bool(false) => "Off".to_string(),
        }
    }
}

/// A single interactive AcroForm field discovered in a PDF.
#[derive(Debug, Clone, PartialEq)]
pub struct FormField {
    /// Fully qualified field name (e.g. `"applicant.full_name"`).
    pub name: String,
    /// Human-readable label for UI and screen readers (`/TU` tooltip or leaf `/T`).
    pub label: String,
    /// 0-based page index where the widget appears.
    pub page: usize,
    /// Bounding box in rendered top-left page points.
    pub rect: Rect,
    /// Raw PDF `[x0, y0, x1, y1]` widget rectangle (for `/AP /N` BBox sizing).
    pub pdf_rect: [f64; 4],
    /// Field type and constraints.
    pub kind: FormFieldKind,
    /// Current field value.
    pub value: FormValue,
    /// True if field `/Ff` marks it read-only (bit 1) or it is a signature field.
    pub read_only: bool,
    /// True if field `/Ff` marks it required (bit 2).
    pub required: bool,
    /// True when the field is right-to-left (`/Q == 2` or Arabic/Hebrew label/value).
    pub rtl: bool,
    /// Indirect object number of the widget/field dictionary.
    pub obj_id: u32,
    /// Generation number of the widget/field dictionary.
    pub obj_gen: u16,
    /// Optional parent field object number (when separate from widget, e.g. radio group).
    pub parent_obj_id: Option<(u32, u16)>,
}

/// Result of inspecting a document's `/AcroForm` dictionary and widgets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FormInspection {
    /// Interactive fields in page/document order (bounded by [`MAX_FORM_FIELDS`]).
    pub fields: Vec<FormField>,
    /// True if the form declares any calculation order (`/CO`), field additional actions (`/AA`),
    /// or JavaScript actions — ALL of which Wathaeq strictly ignores and never executes.
    pub has_ignored_scripts: bool,
    /// Number of script entries/hooks detected and ignored.
    pub ignored_script_count: usize,
    /// True if traversal hit [`MAX_FORM_FIELDS`] or recursion depth ceiling.
    pub truncated: bool,
}

impl FormInspection {
    /// Plain-language notice when embedded form scripts are present and ignored.
    pub fn ignored_scripts_notice(&self, arabic: bool) -> String {
        if !self.has_ignored_scripts {
            return String::new();
        }
        if arabic {
            format!(
                "يحتوي النموذج على {} نص برمجي/حساب تلقائي — تم تجاهلها جميعاً ولن تُشغّل أبداً لأمانك.",
                self.ignored_script_count
            )
        } else {
            format!(
                "This form contains {} calculation/validation script(s) — all scripts are ignored and never executed.",
                self.ignored_script_count
            )
        }
    }
}

fn contains_rtl_char(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '\u{0590}'..='\u{08FF}'
                | '\u{FB50}'..='\u{FDFF}'
                | '\u{FE70}'..='\u{FEFF}'
        )
    })
}

fn pdf_rect_to_display(
    raw_page: &hayro_syntax::page::Page<'_>,
    r: [f64; 4],
) -> Rect {
    let crop = raw_page.intersected_crop_box();
    let (base_w, base_h) = raw_page.base_dimensions();
    let x0 = (r[0].min(r[2]) - crop.x0) as f32;
    let x1 = (r[0].max(r[2]) - crop.x0) as f32;
    let y0_top = (base_h as f64 - (r[1].max(r[3]) - crop.y0)) as f32;
    let y1_top = (base_h as f64 - (r[1].min(r[3]) - crop.y0)) as f32;
    let unrot = Rect {
        x: x0.max(0.0),
        y: y0_top.max(0.0),
        w: (x1 - x0).max(1.0),
        h: (y1_top - y0_top).max(1.0),
    };
    match raw_page.rotation() {
        Rotation::None => unrot,
        Rotation::Horizontal => Rect {
            x: (base_h - (unrot.y + unrot.h)).max(0.0),
            y: unrot.x.max(0.0),
            w: unrot.h,
            h: unrot.w,
        },
        Rotation::Flipped => Rect {
            x: (base_w - (unrot.x + unrot.w)).max(0.0),
            y: (base_h - (unrot.y + unrot.h)).max(0.0),
            w: unrot.w,
            h: unrot.h,
        },
        Rotation::FlippedHorizontal => Rect {
            x: unrot.y.max(0.0),
            y: (base_w - (unrot.x + unrot.w)).max(0.0),
            w: unrot.h,
            h: unrot.w,
        },
    }
}

fn read_rect_array(dict: &HDict<'_>) -> Option<[f64; 4]> {
    let arr = dict.get::<HArray<'_>>(b"Rect")?;
    let nums: Vec<f64> = arr
        .iter::<HObject<'_>>()
        .filter_map(|o| match o {
            HObject::Number(n) if n.as_f64().is_finite() => Some(n.as_f64()),
            _ => None,
        })
        .collect();
    if nums.len() >= 4 {
        Some([nums[0], nums[1], nums[2], nums[3]])
    } else {
        None
    }
}

fn count_dict_scripts(dict: &HDict<'_>) -> usize {
    let mut n = 0usize;
    if let Some(aa) = dict.get::<HDict<'_>>(b"AA") {
        // Count every additional-action trigger (/K, /F, /V, /C, /E, /X, /D, /U, /Fo, /Bl)
        n = n.saturating_add(aa.entries().count().max(1));
    }
    if let Some(act) = dict.get::<HDict<'_>>(b"A") {
        let is_js = act
            .get::<HName<'_>>(b"S")
            .as_deref()
            == Some(b"JavaScript")
            || act.contains_key(b"JS");
        if is_js {
            n = n.saturating_add(1);
        }
    }
    n
}

fn read_checkbox_on_state(dict: &HDict<'_>) -> String {
    if let Some(ap) = dict.get::<HDict<'_>>(b"AP") {
        if let Some(n_dict) = ap.get::<HDict<'_>>(b"N") {
            for (k, _) in n_dict.entries() {
                if k.as_ref() != b"Off" {
                    return String::from_utf8_lossy(k.as_ref()).into_owned();
                }
            }
        }
    }
    if let Some(v) = dict.get::<HName<'_>>(b"V") {
        if v.as_ref() != b"Off" {
            return String::from_utf8_lossy(v.as_ref()).into_owned();
        }
    }
    if let Some(as_name) = dict.get::<HName<'_>>(b"AS") {
        if as_name.as_ref() != b"Off" {
            return String::from_utf8_lossy(as_name.as_ref()).into_owned();
        }
    }
    "Yes".to_string()
}

fn read_choice_options(dict: &HDict<'_>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(opt_arr) = dict.get::<HArray<'_>>(b"Opt") else {
        return out;
    };
    for obj in opt_arr.iter::<HObject<'_>>().take(MAX_CHOICE_OPTIONS) {
        match obj {
            HObject::String(s) => out.push(decode_pdf_string_bounded(s.as_bytes(), 512)),
            HObject::Array(pair) => {
                // ISO 32000-1 §12.7.4.4: `[export_val display_val]`
                let mut strings = pair.iter::<HString<'_>>();
                let first = strings
                    .next()
                    .map(|s| decode_pdf_string_bounded(s.as_bytes(), 512));
                let second = strings
                    .next()
                    .map(|s| decode_pdf_string_bounded(s.as_bytes(), 512));
                if let Some(label) = second.or(first) {
                    out.push(label);
                }
            }
            _ => {}
        }
    }
    out
}

#[derive(Clone, Default)]
struct InheritedProps {
    prefix: String,
    ft: Option<Vec<u8>>,
    ff: u32,
    quadding: i32,
    max_len: Option<usize>,
    v_str: Option<String>,
    v_name: Option<String>,
    opt: Vec<String>,
    tu: Option<String>,
    parent_id: Option<(u32, u16)>,
}

/// Inspect all interactive AcroForm fields in `doc` under strict cycle/depth/count bounds,
/// without EVER executing any embedded JavaScript or calculation action.
pub fn read_form_fields(doc: &Document) -> FormInspection {
    let mut report = FormInspection::default();
    let raw = doc.raw_pdf();
    let xref = raw.xref();
    let limits = doc.limits();

    // Build page object-id -> 0-based page index map AND annot obj_id -> page index map.
    let mut page_oid_to_idx: HashMap<ObjectIdentifier, usize> = HashMap::new();
    let mut annot_oid_to_page: HashMap<ObjectIdentifier, usize> = HashMap::new();
    for (pidx, page) in raw.pages().iter().enumerate() {
        if let Some(poid) = page.raw().obj_id() {
            page_oid_to_idx.insert(poid, pidx);
        }
        if let Some(annots) = page.raw().get::<HArray<'_>>(b"Annots") {
            for elem in annots.raw_iter().take(MAX_FORM_FIELDS * 2) {
                if let MaybeRef::Ref(r) = elem {
                    annot_oid_to_page.entry(r.into()).or_insert(pidx);
                }
            }
        }
    }

    let Some(catalog) = xref.get::<HDict<'_>>(xref.root_id()) else {
        return report;
    };
    let Some(acro) = catalog.get::<HDict<'_>>(b"AcroForm") else {
        return report;
    };

    // Detect calculation order `/CO` (JavaScript auto-calculations — strictly ignored!).
    if let Some(co) = acro.get::<HArray<'_>>(b"CO") {
        let n = co.raw_iter().count();
        if n > 0 {
            report.has_ignored_scripts = true;
            report.ignored_script_count = report.ignored_script_count.saturating_add(n);
        }
    }

    // Also reflect document-level blocked JavaScript actions reported by security scanner.
    let sec_js = doc
        .security_report()
        .blocked_actions
        .iter()
        .filter(|a| matches!(a, crate::security::BlockedActionKind::JavaScript))
        .count();
    if sec_js > 0 {
        report.has_ignored_scripts = true;
        report.ignored_script_count = report.ignored_script_count.saturating_add(sec_js);
    }

    let default_q = acro.get::<i32>(b"Q").unwrap_or(0);
    let Some(fields_arr) = acro.get::<HArray<'_>>(b"Fields") else {
        return report;
    };

    let mut visited: HashSet<ObjectIdentifier> = HashSet::new();
    let base_inherited = InheritedProps {
        quadding: default_q,
        ..Default::default()
    };

    #[allow(clippy::too_many_arguments)]
    fn walk_field(
        oid: ObjectIdentifier,
        xref: &XRef,
        raw: &hayro_syntax::Pdf,
        page_oid_to_idx: &HashMap<ObjectIdentifier, usize>,
        annot_oid_to_page: &HashMap<ObjectIdentifier, usize>,
        inherited: &InheritedProps,
        depth: usize,
        max_depth: usize,
        visited: &mut HashSet<ObjectIdentifier>,
        report: &mut FormInspection,
    ) {
        if report.fields.len() >= MAX_FORM_FIELDS || depth > max_depth {
            report.truncated = true;
            return;
        }
        if !visited.insert(oid) {
            return;
        }
        let Some(dict) = xref.get::<HDict<'_>>(oid) else {
            return;
        };

        let scripts_here = count_dict_scripts(&dict);
        if scripts_here > 0 {
            report.has_ignored_scripts = true;
            report.ignored_script_count = report.ignored_script_count.saturating_add(scripts_here);
        }

        let mut cur = inherited.clone();
        if let Some(t) = dict.get::<HString<'_>>(b"T") {
            let leaf = decode_pdf_string_bounded(t.as_bytes(), 256);
            if !leaf.is_empty() {
                if cur.prefix.is_empty() {
                    cur.prefix = leaf;
                } else {
                    cur.prefix = format!("{}.{leaf}", cur.prefix);
                }
            }
        }
        if let Some(tu) = dict.get::<HString<'_>>(b"TU") {
            let s = decode_pdf_string_bounded(tu.as_bytes(), 512);
            if !s.is_empty() {
                cur.tu = Some(s);
            }
        }
        if let Some(ft) = dict.get::<HName<'_>>(b"FT") {
            cur.ft = Some(ft.as_ref().to_vec());
        }
        if let Some(ff) = dict.get::<i32>(b"Ff") {
            cur.ff = ff as u32;
        }
        if let Some(q) = dict.get::<i32>(b"Q") {
            cur.quadding = q;
        }
        if let Some(ml) = dict.get::<i32>(b"MaxLen") {
            if ml > 0 {
                cur.max_len = Some(ml as usize);
            }
        }
        if let Some(vs) = dict.get::<HString<'_>>(b"V") {
            cur.v_str = Some(decode_pdf_string_bounded(vs.as_bytes(), MAX_FORM_VALUE_BYTES));
        } else if let Some(vn) = dict.get::<HName<'_>>(b"V") {
            cur.v_name = Some(String::from_utf8_lossy(vn.as_ref()).into_owned());
        }
        let opts = read_choice_options(&dict);
        if !opts.is_empty() {
            cur.opt = opts;
        }

        // Check if this field has `/Kids`.
        if let Some(kids) = dict.get::<HArray<'_>>(b"Kids") {
            // Special case: Radio group parent whose kids are widget annotations for each option.
            let is_radio = cur.ft.as_deref() == Some(b"Btn") && (cur.ff & (1 << 15)) != 0;
            if is_radio {
                let mut radio_opts = Vec::new();
                let mut first_widget: Option<(usize, [f64; 4], ObjectIdentifier)> = None;
                for elem in kids.raw_iter().take(MAX_CHOICE_OPTIONS) {
                    if let MaybeRef::Ref(r) = elem {
                        let koid: ObjectIdentifier = r.into();
                        if let Some(kd) = xref.get::<HDict<'_>>(koid) {
                            let s_cnt = count_dict_scripts(&kd);
                            if s_cnt > 0 {
                                report.has_ignored_scripts = true;
                                report.ignored_script_count =
                                    report.ignored_script_count.saturating_add(s_cnt);
                            }
                            let on_name = read_checkbox_on_state(&kd);
                            if !radio_opts.contains(&on_name) {
                                radio_opts.push(on_name);
                            }
                            if first_widget.is_none() {
                                if let Some(r_arr) = read_rect_array(&kd) {
                                    let pidx = kd
                                        .get_ref(b"P")
                                        .and_then(|pr| page_oid_to_idx.get(&pr.into()).copied())
                                        .or_else(|| annot_oid_to_page.get(&koid).copied())
                                        .unwrap_or(0);
                                    first_widget = Some((pidx, r_arr, koid));
                                }
                            }
                        }
                    }
                }
                if let Some((pidx, pdf_rect, _)) = first_widget {
                    if let Some(raw_page) = raw.pages().get(pidx) {
                        let name = if cur.prefix.is_empty() {
                            format!("radio_{}", oid.obj_number)
                        } else {
                            cur.prefix.clone()
                        };
                        let label = cur.tu.clone().unwrap_or_else(|| name.clone());
                        let selected = cur
                            .v_name
                            .clone()
                            .filter(|v| v != "Off")
                            .unwrap_or_default();
                        let rtl = cur.quadding == 2
                            || contains_rtl_char(&label)
                            || contains_rtl_char(&selected);
                        report.fields.push(FormField {
                            name,
                            label,
                            page: pidx,
                            rect: pdf_rect_to_display(raw_page, pdf_rect),
                            pdf_rect,
                            kind: FormFieldKind::Radio {
                                options: radio_opts,
                            },
                            value: FormValue::Choice(selected),
                            read_only: (cur.ff & 1) != 0,
                            required: (cur.ff & 2) != 0,
                            rtl,
                            obj_id: oid.obj_number,
                            obj_gen: oid.gen_number.max(0) as u16,
                            parent_obj_id: None,
                        });
                    }
                }
                return;
            }

            let mut child_inh = cur.clone();
            child_inh.parent_id = Some((oid.obj_number, oid.gen_number.max(0) as u16));
            for elem in kids.raw_iter().take(MAX_FORM_FIELDS) {
                if let MaybeRef::Ref(r) = elem {
                    walk_field(
                        r.into(),
                        xref,
                        raw,
                        page_oid_to_idx,
                        annot_oid_to_page,
                        &child_inh,
                        depth + 1,
                        max_depth,
                        visited,
                        report,
                    );
                }
            }
            return;
        }

        // Terminal widget field!
        let Some(pdf_rect) = read_rect_array(&dict) else {
            return;
        };
        let pidx = dict
            .get_ref(b"P")
            .and_then(|pr| page_oid_to_idx.get(&pr.into()).copied())
            .or_else(|| annot_oid_to_page.get(&oid).copied())
            .unwrap_or(0);
        let Some(raw_page) = raw.pages().get(pidx) else {
            return;
        };
        let ft = cur.ft.as_deref().unwrap_or(b"");
        let name = if cur.prefix.is_empty() {
            format!("field_{}", oid.obj_number)
        } else {
            cur.prefix.clone()
        };
        let label = cur.tu.clone().unwrap_or_else(|| name.clone());
        let read_only = (cur.ff & 1) != 0 || ft == b"Sig";
        let required = (cur.ff & 2) != 0;

        let (kind, value) = match ft {
            b"Tx" => {
                let multiline = (cur.ff & (1 << 12)) != 0;
                let text_val = cur.v_str.clone().unwrap_or_default();
                (
                    FormFieldKind::Text {
                        multiline,
                        max_len: cur.max_len,
                        quadding: cur.quadding,
                    },
                    FormValue::Text(text_val),
                )
            }
            b"Btn" => {
                // Ignore push buttons (bit 17 = `1 << 16`).
                if (cur.ff & (1 << 16)) != 0 {
                    return;
                }
                let on_state = read_checkbox_on_state(&dict);
                let checked = cur
                    .v_name
                    .as_deref()
                    .or_else(|| {
                        dict.get::<HName<'_>>(b"AS")
                            .map(|_| "")
                    })
                    .is_some_and(|_| {
                        let active = cur.v_name.clone().or_else(|| {
                            dict.get::<HName<'_>>(b"AS")
                                .map(|n| String::from_utf8_lossy(n.as_ref()).into_owned())
                        });
                        active.is_some_and(|s| !s.is_empty() && s != "Off")
                    });
                (
                    FormFieldKind::Checkbox { on_state },
                    FormValue::Bool(checked),
                )
            }
            b"Ch" => {
                let editable = (cur.ff & (1 << 18)) != 0;
                let val = cur
                    .v_str
                    .clone()
                    .or_else(|| cur.v_name.clone())
                    .unwrap_or_default();
                (
                    FormFieldKind::Choice {
                        options: cur.opt.clone(),
                        editable,
                    },
                    FormValue::Choice(val),
                )
            }
            b"Sig" => (
                FormFieldKind::SignatureReadOnly,
                FormValue::Text(String::new()),
            ),
            _ => return,
        };

        let val_str = value.as_display_string();
        let rtl = cur.quadding == 2 || contains_rtl_char(&label) || contains_rtl_char(&val_str);
        report.fields.push(FormField {
            name,
            label,
            page: pidx,
            rect: pdf_rect_to_display(raw_page, pdf_rect),
            pdf_rect,
            kind,
            value,
            read_only,
            required,
            rtl,
            obj_id: oid.obj_number,
            obj_gen: oid.gen_number.max(0) as u16,
            parent_obj_id: cur.parent_id,
        });
    }

    for elem in fields_arr.raw_iter().take(MAX_FORM_FIELDS) {
        if let MaybeRef::Ref(r) = elem {
            walk_field(
                r.into(),
                xref,
                raw,
                &page_oid_to_idx,
                &annot_oid_to_page,
                &base_inherited,
                0,
                limits.max_depth,
                &mut visited,
                &mut report,
            );
        }
    }

    report
}

/// Build a crisp `/AP /N` Form XObject for a text or choice widget field with Arabic shaping.
fn build_text_appearance_xobject(
    builder: &mut PdfBuilder,
    text: &str,
    pdf_rect: [f64; 4],
    quadding: i32,
    rtl: bool,
    multiline: bool,
) -> Result<u32> {
    let width = (pdf_rect[2] - pdf_rect[0]).abs().max(12.0);
    let height = (pdf_rect[3] - pdf_rect[1]).abs().max(10.0);
    let (fonts_dict, ops) =
        form_field_appearance(builder, text, width, height, quadding, rtl, multiline)?;
    let stream_bytes = format!("/Tx BMC\n{ops}EMC\n").into_bytes();
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&stream_bytes, 6);
    let mut resources = Vec::new();
    if let PdfVal::Dict(ref entries) = fonts_dict {
        if !entries.is_empty() {
            resources.push((b"Font".to_vec(), fonts_dict));
        }
    }
    builder.try_add_object(PdfVal::Stream {
        dict: vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
            (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, width, height)),
            (b"Resources".to_vec(), PdfVal::Dict(resources)),
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
        ],
        data: compressed,
    })
}

/// Build a crisp vector checkmark `/AP /N` Form XObject for a checked checkbox or radio button.
fn build_check_appearance_xobject(
    builder: &mut PdfBuilder,
    pdf_rect: [f64; 4],
    checked: bool,
) -> Result<u32> {
    let w = (pdf_rect[2] - pdf_rect[0]).abs().max(8.0);
    let h = (pdf_rect[3] - pdf_rect[1]).abs().max(8.0);
    let ops = if checked {
        let lw = (w.min(h) * 0.14).clamp(1.0, 3.0);
        format!(
            "q\n0.08 0.28 0.56 RG\n{lw:.2} w\n1 J 1 j\n{:.2} {:.2} m\n{:.2} {:.2} l\n{:.2} {:.2} l\nS\nQ\n",
            w * 0.18,
            h * 0.50,
            w * 0.42,
            h * 0.24,
            w * 0.82,
            h * 0.78,
        )
    } else {
        String::new()
    };
    builder.try_add_object(PdfVal::Stream {
        dict: vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
            (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, w, h)),
            (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
        ],
        data: ops.into_bytes(),
    })
}

/// Apply edited form field values into `builder` for either Incremental or Compact save modes.
///
/// `obj_id_remap`: maps base object IDs to builder object IDs (`None` in incremental mode where
/// original object IDs are preserved directly).
pub(crate) fn apply_form_values_to_builder(
    base_doc: &Document,
    builder: &mut PdfBuilder,
    edits: &BTreeMap<String, FormValue>,
    obj_id_remap: Option<&HashMap<u32, u32>>,
    limits: Limits,
) -> Result<()> {
    if edits.is_empty() {
        return Ok(());
    }
    let inspection = read_form_fields(base_doc);
    let base_xref = base_doc.raw_pdf().xref();

    let resolve_target_id = |base_id: u32, base_gen: u16| -> Option<(u32, u16)> {
        if let Some(map) = obj_id_remap {
            map.get(&base_id).copied().map(|id| (id, 0))
        } else {
            Some((base_id, base_gen))
        }
    };

    let ensure_loaded = |builder: &mut PdfBuilder,
                         base_id: u32,
                         base_gen: u16,
                         target_id: u32,
                         target_gen: u16|
     -> Result<bool> {
        if builder.get_object(target_id).is_some() {
            return Ok(true);
        }
        let oid = ObjectIdentifier::new(base_id, i32::from(base_gen));
        let Some(hdict) = base_xref.get::<HDict<'_>>(oid) else {
            return Ok(false);
        };
        let mut dict = convert_dict_preserving_refs(&hdict, limits.max_depth, &[])?;
        if obj_id_remap.is_some() {
            // Compact mode already loaded reachable objects via copier; if missing, skip safely.
            let _ = &mut dict;
            return Ok(false);
        }
        builder.set_object_with_gen(target_id, target_gen, dict);
        Ok(true)
    };

    for field in &inspection.fields {
        let Some(new_val) = edits.get(&field.name) else {
            continue;
        };
        if field.read_only {
            continue;
        }
        let Some((target_id, target_gen)) = resolve_target_id(field.obj_id, field.obj_gen) else {
            continue;
        };
        if !ensure_loaded(builder, field.obj_id, field.obj_gen, target_id, target_gen)? {
            continue;
        }

        match (&field.kind, new_val) {
            (
                FormFieldKind::Text {
                    multiline,
                    max_len,
                    quadding,
                },
                FormValue::Text(raw_text),
            ) => {
                let mut text = raw_text.clone();
                if let Some(cap) = max_len {
                    text = text.chars().take(*cap).collect();
                }
                if text.len() > MAX_FORM_VALUE_BYTES {
                    return Err(Error::BudgetExceeded(
                        "form field value exceeds MAX_FORM_VALUE_BYTES".to_string(),
                    ));
                }
                let rtl = field.rtl || contains_rtl_char(&text);
                let ap_n_id = build_text_appearance_xobject(
                    builder,
                    &text,
                    field.pdf_rect,
                    *quadding,
                    rtl,
                    *multiline,
                )?;
                if let Some(obj) = builder.get_object_mut(target_id) {
                    obj.dict_set(b"V", PdfVal::text_str(&text));
                    obj.dict_set(
                        b"AP",
                        PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap_n_id))]),
                    );
                }
                if let Some((pid, pgen)) = field.parent_obj_id {
                    if let Some((tpid, tpgen)) = resolve_target_id(pid, pgen) {
                        if ensure_loaded(builder, pid, pgen, tpid, tpgen)? {
                            if let Some(pobj) = builder.get_object_mut(tpid) {
                                pobj.dict_set(b"V", PdfVal::text_str(&text));
                            }
                        }
                    }
                }
            }
            (FormFieldKind::Checkbox { on_state }, FormValue::Bool(checked)) => {
                let state_name = if *checked { on_state.as_str() } else { "Off" };
                let on_ap_id = build_check_appearance_xobject(builder, field.pdf_rect, true)?;
                let off_ap_id = build_check_appearance_xobject(builder, field.pdf_rect, false)?;
                if let Some(obj) = builder.get_object_mut(target_id) {
                    obj.dict_set(b"V", PdfVal::name(state_name.as_bytes()));
                    obj.dict_set(b"AS", PdfVal::name(state_name.as_bytes()));
                    obj.dict_set(
                        b"AP",
                        PdfVal::Dict(vec![(
                            b"N".to_vec(),
                            PdfVal::Dict(vec![
                                (on_state.as_bytes().to_vec(), PdfVal::obj_ref(on_ap_id)),
                                (b"Off".to_vec(), PdfVal::obj_ref(off_ap_id)),
                            ]),
                        )]),
                    );
                }
            }
            (FormFieldKind::Choice { .. }, FormValue::Choice(choice))
            | (FormFieldKind::Choice { .. }, FormValue::Text(choice)) => {
                if choice.len() > MAX_FORM_VALUE_BYTES {
                    return Err(Error::BudgetExceeded(
                        "form choice value exceeds MAX_FORM_VALUE_BYTES".to_string(),
                    ));
                }
                let rtl = field.rtl || contains_rtl_char(choice);
                let ap_n_id =
                    build_text_appearance_xobject(builder, choice, field.pdf_rect, 0, rtl, false)?;
                if let Some(obj) = builder.get_object_mut(target_id) {
                    obj.dict_set(b"V", PdfVal::text_str(choice));
                    obj.dict_set(
                        b"AP",
                        PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap_n_id))]),
                    );
                }
            }
            (FormFieldKind::Radio { .. }, FormValue::Choice(selected)) => {
                let state_name = if selected.trim().is_empty() {
                    "Off"
                } else {
                    selected.as_str()
                };
                if let Some(obj) = builder.get_object_mut(target_id) {
                    obj.dict_set(b"V", PdfVal::name(state_name.as_bytes()));
                }
                // Update `/AS` on each kid widget of the radio group.
                let base_parent_oid =
                    ObjectIdentifier::new(field.obj_id, i32::from(field.obj_gen));
                if let Some(parent_dict) = base_xref.get::<HDict<'_>>(base_parent_oid) {
                    if let Some(kids) = parent_dict.get::<HArray<'_>>(b"Kids") {
                        for elem in kids.raw_iter().take(MAX_CHOICE_OPTIONS) {
                            if let MaybeRef::Ref(r) = elem {
                                let koid: ObjectIdentifier = r.into();
                                let kgen = koid.gen_number.max(0) as u16;
                                let kid_on = base_xref
                                    .get::<HDict<'_>>(koid)
                                    .map(|kd| read_checkbox_on_state(&kd))
                                    .unwrap_or_else(|| "Yes".to_string());
                                let kid_state = if kid_on == state_name {
                                    kid_on.as_str()
                                } else {
                                    "Off"
                                };
                                if let Some((tkid, tkgen)) =
                                    resolve_target_id(koid.obj_number, kgen)
                                {
                                    if ensure_loaded(
                                        builder,
                                        koid.obj_number,
                                        kgen,
                                        tkid,
                                        tkgen,
                                    )? {
                                        if let Some(kobj) = builder.get_object_mut(tkid) {
                                            kobj.dict_set(
                                                b"AS",
                                                PdfVal::name(kid_state.as_bytes()),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}
