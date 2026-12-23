// SPDX-License-Identifier: MPL-2.0
//! A course registration form in either language, with every kind of field.
use std::fmt::Write;

pub(super) const FONT: &[u8] = include_bytes!("../../assets/fonts/Alexandria-UI.ttf");
const PAGE: (f32, f32) = (595., 842.);

pub struct Words {
    title: &'static str,
    place: &'static str,
    you: &'static str,
    pub name: &'static str,
    pub birth: &'static str,
    pub email: &'static str,
    pub city: &'static str,
    pub cities: [&'static str; 4],
    course: &'static str,
    pub level: &'static str,
    levels: [&'static str; 3],
    pub days: &'static str,
    day_names: [&'static str; 4],
    pub notes: &'static str,
    pub agree: &'static str,
}

pub fn words(rtl: bool) -> Words {
    if rtl {
        Words {
            title: "استمارة التسجيل في دورة الخط العربي",
            place: "مركز واحة الفنون",
            you: "بيانات المتدرب",
            name: "الاسم الكامل",
            birth: "تاريخ الميلاد",
            email: "البريد الإلكتروني",
            city: "المدينة",
            cities: ["دبي", "القاهرة", "عمّان", "الرباط"],
            course: "الدورة",
            level: "المستوى",
            levels: ["مبتدئ", "متوسط", "متقدم"],
            days: "الأيام المناسبة",
            day_names: ["الأحد", "الثلاثاء", "الخميس", "السبت"],
            notes: "ملاحظات",
            agree: "أوافق على شروط التسجيل",
        }
    } else {
        Words {
            title: "Calligraphy course registration",
            place: "Oasis Arts Centre",
            you: "About you",
            name: "Full name",
            birth: "Date of birth",
            email: "Email",
            city: "City",
            cities: ["Dubai", "Cairo", "Amman", "Rabat"],
            course: "The course",
            level: "Level",
            levels: ["Beginner", "Intermediate", "Advanced"],
            days: "Days that suit you",
            day_names: ["Sunday", "Tuesday", "Thursday", "Saturday"],
            notes: "Notes",
            agree: "I agree to the registration terms",
        }
    }
}

pub(super) struct Page {
    pub(super) rtl: bool,
    pub(super) content: String,
    pub(super) fields: Vec<String>,
}

impl Page {
    /// Left edge of something `w` wide that starts `x` from the reading side.
    fn left(&self, x: f32, w: f32) -> f32 {
        if self.rtl {
            PAGE.0 - x - w
        } else {
            x
        }
    }

    pub(super) fn text(&mut self, x: f32, y: f32, size: f32, ink: &str, text: &str) {
        let face = harfrust::FontRef::new(FONT).unwrap();
        let data = harfrust::ShaperData::new(&face);
        let shaper = data.shaper(&face).build();
        let mut buffer = harfrust::UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        let line = shaper.shape(buffer, Default::default());
        let scale = size / shaper.units_per_em() as f32;
        let width: i32 = line.glyph_positions().iter().map(|p| p.x_advance).sum();
        let mut at = self.left(x, width as f32 * scale);
        write!(self.content, "BT {ink} rg /F1 {size} Tf ").unwrap();
        for (info, pos) in line.glyph_infos().iter().zip(line.glyph_positions()) {
            write!(
                self.content,
                "1 0 0 1 {} {} Tm <{:04x}> Tj ",
                at + pos.x_offset as f32 * scale,
                PAGE.1 - y + pos.y_offset as f32 * scale,
                info.glyph_id
            )
            .unwrap();
            at += pos.x_advance as f32 * scale;
        }
        self.content.push_str("ET\n");
    }

    fn field(&mut self, x: f32, y: f32, w: f32, h: f32, outline: bool, rest: &str) {
        let left = self.left(x, w);
        let bottom = PAGE.1 - y - h;
        if outline {
            writeln!(
                self.content,
                "0.99 0.99 1 rg 0.72 0.77 0.82 RG 0.8 w {left} {bottom} {w} {h} re B"
            )
            .unwrap();
        }
        let quad = if self.rtl { "/Q 2" } else { "" };
        self.fields.push(format!(
            "<< /Type /Annot /Subtype /Widget /F 4 /P 3 0 R {quad} \
             /Rect [{left} {bottom} {} {}] {rest} >>",
            left + w,
            bottom + h
        ));
    }
}

/// UTF-16 text as a hex string.
fn hex(text: &str) -> String {
    let mut out = "<feff".to_string();
    for unit in text.encode_utf16() {
        write!(out, "{unit:04x}").unwrap();
    }
    out + ">"
}

/// `level` is the DocMDP level the author certified the file with, 0 for none.
pub fn bytes(rtl: bool, level: u8) -> Vec<u8> {
    after(rtl, level, 0)
}

/// The same form behind some blank pages.
pub fn after(rtl: bool, level: u8, blanks: usize) -> Vec<u8> {
    const INK: &str = "0.12 0.18 0.24";
    const TEAL: &str = "0.05 0.36 0.40";
    let w = words(rtl);
    let mut p = Page {
        rtl,
        content: "0.05 0.36 0.40 rg 0 722 595 120 re f\n".into(),
        fields: Vec::new(),
    };
    p.text(48., 62., 22., "1 1 1", w.title);
    p.text(48., 92., 12., "0.80 0.92 0.92", w.place);
    p.text(48., 160., 14., TEAL, w.you);
    let field = |label: &str, rest: &str| format!("/T {} {rest}", hex(label));
    let box_font = "/DA (/F1 12 Tf 0.12 0.18 0.24 rg)";

    p.text(48., 190., 11., INK, w.name);
    p.field(
        48.,
        198.,
        240.,
        28.,
        true,
        &field(w.name, &format!("/FT /Tx /Ff 2 {box_font}")),
    );
    p.text(307., 190., 11., INK, w.birth);
    let date =
        "/FT /Tx /AA << /F << /S /JavaScript /JS (AFDate_FormatEx\\(\"dd/mm/yyyy\"\\);) >> >>";
    p.field(
        307.,
        198.,
        240.,
        28.,
        true,
        &field(w.birth, &format!("{date} {box_font}")),
    );
    p.text(48., 252., 11., INK, w.email);
    p.field(
        48.,
        260.,
        240.,
        28.,
        true,
        &field(w.email, &format!("/FT /Tx /Ff 2 {box_font}")),
    );
    p.text(307., 252., 11., INK, w.city);
    let cities: String = w.cities.iter().map(|c| hex(c)).collect();
    p.field(
        307.,
        260.,
        240.,
        28.,
        true,
        &field(
            w.city,
            &format!("/FT /Ch /Ff 131072 /Opt [{cities}] {box_font}"),
        ),
    );

    p.text(48., 330., 14., TEAL, w.course);
    p.text(48., 360., 11., INK, w.level);
    let first_radio = p.fields.len();
    for (i, name) in w.levels.iter().enumerate() {
        let x = 48. + 166. * i as f32;
        p.field(
            x,
            370.,
            16.,
            16.,
            false,
            &format!("/Parent 9 0 R /AS /Off /AP << /N << /L{i} 5 0 R /Off 6 0 R >> >>"),
        );
        p.text(x + 24., 382., 11., INK, name);
    }
    p.text(48., 416., 11., INK, w.days);
    for (i, name) in w.day_names.iter().enumerate() {
        let x = 48. + 124.5 * i as f32;
        p.field(
            x,
            426.,
            16.,
            16.,
            false,
            &field(
                name,
                "/FT /Btn /V /Off /AS /Off /AP << /N << /Yes 7 0 R /Off 8 0 R >> >>",
            ),
        );
        p.text(x + 24., 438., 11., INK, name);
    }
    p.text(48., 474., 11., INK, w.notes);
    p.field(
        48.,
        482.,
        499.,
        110.,
        true,
        &field(w.notes, &format!("/FT /Tx /Ff 4096 {box_font}")),
    );
    p.field(
        48.,
        618.,
        16.,
        16.,
        false,
        &field(
            w.agree,
            "/FT /Btn /Ff 2 /V /Off /AS /Off /AP << /N << /Yes 7 0 R /Off 8 0 R >> >>",
        ),
    );
    p.text(72., 630., 11., INK, w.agree);

    let stream = |dict: &str, data: &[u8]| {
        let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
        out.extend_from_slice(data);
        out.extend_from_slice(b"\nendstream");
        out
    };
    let look = |draw: &str| {
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 16 16]",
            draw.as_bytes(),
        )
    };
    let ring = "0.99 0.99 1 rg 0.45 0.53 0.6 RG 1 w \
        15 8 m 15 11.9 11.9 15 8 15 c 4.1 15 1 11.9 1 8 c 1 4.1 4.1 1 8 1 c 11.9 1 15 4.1 15 8 c b ";
    let dot = "0.05 0.36 0.40 rg 12 8 m 12 10.2 10.2 12 8 12 c 5.8 12 4 10.2 4 8 c \
        4 5.8 5.8 4 8 4 c 10.2 4 12 5.8 12 8 c f";
    let square = "0.99 0.99 1 rg 0.45 0.53 0.6 RG 1 w 1 1 14 14 re b ";
    let tick = "0.05 0.36 0.40 RG 2 w 4 8 m 7 4.8 l 12.3 11.5 l S";
    let widgets = 15;
    let refs = |range: std::ops::Range<usize>| -> String {
        range.map(|i| format!("{} 0 R ", widgets + i)).collect()
    };
    let radios = first_radio..first_radio + 3;
    let all = refs(0..p.fields.len());
    let fields = format!(
        "{}9 0 R {}",
        refs(0..radios.start),
        refs(radios.end..p.fields.len())
    );
    let perms = if level > 0 {
        "/Perms << /DocMDP 14 0 R >>"
    } else {
        ""
    };
    let blank = widgets + p.fields.len();
    let before: String = (blank..blank + blanks)
        .map(|i| format!("{i} 0 R "))
        .collect();
    let mut objects: Vec<Vec<u8>> =
        vec![
        format!(
            "<< /Type /Catalog /Pages 2 0 R {perms} /AcroForm << /Fields [{fields}] \
             /DA (/F1 12 Tf 0 g) /DR << /Font << /F1 10 0 R >> >> >> >>"
        )
        .into(),
        format!("<< /Type /Pages /Kids [{before}3 0 R] /Count {} >>", blanks + 1).into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Annots [{all}] \
             /Resources << /Font << /F1 10 0 R >> >> >>"
        )
        .into(),
        stream("", p.content.as_bytes()),
        look(&format!("{ring}{dot}")),
        look(ring),
        look(&format!("{square}{tick}")),
        look(square),
        format!(
            "<< /FT /Btn /Ff 32770 /T {} /V /Off /Kids [{}] >>",
            hex(w.level),
            refs(radios)
        )
        .into(),
        "<< /Type /Font /Subtype /Type0 /BaseFont /Alexandria /Encoding /Identity-H \
         /DescendantFonts [11 0 R] >>"
            .into(),
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Alexandria /CIDToGIDMap /Identity \
         /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
         /FontDescriptor 12 0 R >>"
            .into(),
        "<< /Type /FontDescriptor /FontName /Alexandria /Flags 4 /FontBBox [-1000 -500 2000 1200] \
         /ItalicAngle 0 /Ascent 968 /Descent -251 /CapHeight 700 /StemV 80 /FontFile2 13 0 R >>"
            .into(),
        stream(&format!("/Length1 {}", FONT.len()), FONT),
        // A file that is not certified has no signature at all.
        if level == 0 {
            "null".into()
        } else {
            format!(
                "<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached \
                 /Contents <3000> /ByteRange [0 0 0 0] /Reference [<< /TransformMethod /DocMDP \
                 /TransformParams << /P {level} >> >>] >>"
            )
        }
        .into(),
    ];
    assert_eq!(objects.len() + 1, widgets);
    objects.extend(p.fields.into_iter().map(String::into_bytes));
    for _ in 0..blanks {
        objects.push("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] >>".into());
    }

    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in objects.iter().enumerate() {
        writeln!(table, "{:010} 00000 n ", out.len()).unwrap();
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let (start, size) = (out.len(), objects.len() + 1);
    out.extend_from_slice(
        format!(
            "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
        )
        .as_bytes(),
    );
    out
}
