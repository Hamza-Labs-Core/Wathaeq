// SPDX-License-Identifier: MPL-2.0
//! Smaller copies: photos get no finer than the page needs, everything else stays as it is.
use std::fmt::Write as _;
use std::sync::atomic::AtomicBool;
use wathaeq_core::{
    encode_jpeg, extract_embedded_images, Allowed, Document, EditSession, Error, Limits,
    Protection, SaveMode, Smaller,
};

/// A stream object with these entries.
fn stream(entries: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< {entries} /Length {} >>\nstream\n", data.len()).into_bytes();
    out.extend(data);
    out.extend(b"\nendstream");
    out
}

/// A file of these objects. The first one is the catalog.
fn file(objects: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, object) in objects.iter().enumerate() {
        writeln!(table, "{:010} 00000 n ", out.len()).unwrap();
        out.extend(format!("{} 0 obj\n", i + 1).into_bytes());
        out.extend(object);
        out.extend(b"\nendobj\n");
    }
    let (count, start) = (objects.len() + 1, out.len());
    out.extend(
        format!(
            "xref\n0 {count}\n{table}trailer\n<< /Size {count} /Root 1 0 R >>\n\
             startxref\n{start}\n%%EOF\n"
        )
        .into_bytes(),
    );
    out
}

/// Pages of 400 x 300 points with a line of text and this content. Every page can use the
/// pictures as `/P1`, `/P2` and so on.
fn book(pages: &[&str], pictures: &[Vec<u8>]) -> Vec<u8> {
    let first = 4 + 2 * pages.len();
    let kids: String = (0..pages.len())
        .map(|i| format!("{} 0 R ", 4 + 2 * i))
        .collect();
    let named: String = (0..pictures.len())
        .map(|i| format!("/P{} {} 0 R ", i + 1, first + i))
        .collect();
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", pages.len()).into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    for (i, content) in pages.iter().enumerate() {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {} 0 R \
                 /Resources << /Font << /F1 3 0 R >> /XObject << {named} >> >> >>",
                5 + 2 * i
            )
            .into_bytes(),
        );
        let content = format!("BT /F1 12 Tf 20 280 Td (Leaf {i}) Tj ET {content}");
        objects.push(stream("", content.as_bytes()));
    }
    objects.extend_from_slice(pictures);
    file(&objects)
}

/// Pixels that change a little everywhere, as in a photo.
fn grain(w: usize, h: usize, seed: u32) -> Vec<u8> {
    let mut noise = seed;
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let add = (noise >> 27) as usize;
            let byte = |v: usize| (v % 220 + add) as u8;
            out.extend([byte(x * 200 / w), byte(y * 200 / h), byte((x + y) / 9), 255]);
        }
    }
    out
}

/// A photo of 1200 x 900 pixels.
fn photo(seed: u32, more: &str) -> Vec<u8> {
    let data = encode_jpeg(1200, 900, &grain(1200, 900, seed), 92).unwrap();
    stream(
        &format!(
            "/Type /XObject /Subtype /Image /Width 1200 /Height 900 /ColorSpace /DeviceRGB \
             /BitsPerComponent 8 /Filter /DCTDecode {more}"
        ),
        &data,
    )
}

fn open(bytes: &[u8]) -> Document {
    Document::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn session(bytes: &[u8]) -> EditSession {
    EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn shrink(edit: &EditSession) -> Result<Smaller, Error> {
    let mut last = 0.0;
    edit.smaller(false, &AtomicBool::new(false), &mut |done| {
        assert!((last..=1.0).contains(&done), "{last} {done}");
        last = done;
    })
}

/// Width and height of the pictures of a page.
fn sizes(bytes: &[u8], page: usize) -> Vec<(u32, u32)> {
    let mut all = extract_embedded_images(&open(bytes), Some(&[page])).unwrap();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all.iter().map(|i| (i.width, i.height)).collect()
}

fn texts(bytes: &[u8]) -> Vec<String> {
    let doc = open(bytes);
    (0..doc.page_count())
        .map(|i| doc.page_text(i).unwrap().text.clone())
        .collect()
}

fn count(bytes: &[u8], part: &[u8]) -> usize {
    bytes.windows(part.len()).filter(|w| *w == part).count()
}

#[test]
fn a_photo_gets_as_fine_as_the_page_needs() {
    // Two inches wide on the first page, and three on the second.
    let small = "q 144 0 0 108 20 20 cm /P1 Do Q";
    let large = "q 216 0 0 162 20 20 cm /P1 Do Q";
    for (pages, size) in [
        (vec![small], (300, 225)),
        (vec![small, large], (450, 338)),
        (vec![large, small], (450, 338)),
    ] {
        let before = book(&pages, &[photo(1, "")]);
        let new = shrink(&session(&before)).unwrap();
        assert_eq!((new.before, new.pictures), (before.len(), 1));
        assert!(new.bytes.len() < before.len() / 3, "{}", new.bytes.len());
        assert_eq!(sizes(&new.bytes, 0), [size]);
        assert_eq!(texts(&new.bytes), texts(&before));
        // A second time there is nothing left to take.
        let again = shrink(&session(&new.bytes)).unwrap();
        assert_eq!(again.pictures, 0);
        assert_eq!(sizes(&again.bytes, 0), [size]);
    }
}

#[test]
fn a_photo_that_is_shown_large_keeps_its_pixels() {
    let before = book(&["q 400 0 0 300 0 0 cm /P1 Do Q"], &[photo(1, "")]);
    // 216 to an inch.
    let new = shrink(&session(&before)).unwrap();
    assert_eq!(sizes(&new.bytes, 0), [(1200, 900)]);
}

#[test]
fn one_damaged_or_huge_picture_does_not_stop_the_others() {
    let small = "q 144 0 0 108 20 20 cm /P1 Do Q";
    let other = "q 100 0 0 100 0 0 cm /P2 Do Q";
    let kind = "/Type /XObject /Subtype /Image /ColorSpace /DeviceRGB /BitsPerComponent 8";
    let damaged = stream(
        &format!("{kind} /Width 600 /Height 400 /Filter /DCTDecode"),
        &[b'x'; 20_000],
    );
    let huge = stream(
        &format!("{kind} /Width 60000 /Height 40000 /Filter /DCTDecode"),
        &[b'x'; 20_000],
    );
    for broken in [damaged, huge] {
        let before = book(&[small, other], &[photo(1, ""), broken]);
        let new = shrink(&session(&before)).unwrap();
        assert_eq!(new.pictures, 1);
        assert!(new.bytes.len() < before.len() / 2);
        let one = open(&new.bytes);
        let size = b"/Width 300";
        assert_eq!(count(&new.bytes, size), 1);
        assert_eq!(one.page_count(), 2);
        // The other one is still there, as it was.
        assert_eq!(count(&new.bytes, &[b'x'; 20_000]), 1);
    }
}

#[test]
fn a_page_that_is_too_heavy_keeps_its_own_photos_only() {
    let small = "q 144 0 0 108 20 20 cm /P1 Do Q";
    let page = |content: usize, pictures: &str| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {content} 0 R \
             /Resources << /XObject << {pictures} >> >> >>"
        )
        .into_bytes()
    };
    // The content of the second page cannot be unpacked.
    let broken = stream("/Filter /FlateDecode", &[7; 400]);
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec(),
        page(5, "/P1 7 0 R"),
        page(6, "/P1 8 0 R"),
        stream("", small.as_bytes()),
        broken,
        photo(1, ""),
        photo(2, ""),
    ];
    let new = shrink(&session(&file(&objects))).unwrap();
    assert_eq!(new.pictures, 1);
    assert_eq!(count(&new.bytes, b"/Width 300"), 1);
    assert_eq!(count(&new.bytes, b"/Width 1200"), 1);
}

#[test]
fn colours_that_are_changed_when_drawn_are_not_changed_twice() {
    let function = b"<< /FunctionType 2 /N 1 /Domain [0 1] /C0 [1] /C1 [0] >>".to_vec();
    for (turned, pictures) in [
        ("6 0 R", 0),
        ("[6 0 R 6 0 R 6 0 R 6 0 R]", 0),
        ("/Identity", 1),
    ] {
        let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources \
                 << /XObject << /P1 5 0 R >> /ExtGState << /G << /TR {turned} >> >> >> >>"
            )
            .into_bytes(),
            stream("", b"/G gs q 144 0 0 108 20 20 cm /P1 Do Q"),
            photo(1, ""),
            function.clone(),
        ];
        let new = shrink(&session(&file(&objects))).unwrap();
        assert_eq!(new.pictures, pictures, "{turned}");
    }
}

#[test]
fn a_photo_is_as_fine_as_where_it_is_hidden_or_only_printed() {
    let small = "q 144 0 0 108 20 20 cm /P1 Do Q";
    let large = "q 216 0 0 162 20 20 cm /P1 Do Q";
    let layer = format!("{small} /OC /L BDC {large} EMC");
    let stamp = |flags: u32| {
        format!(
            "/Annots [<< /Type /Annot /Subtype /Stamp /Rect [0 0 400 300] /F {flags} \
             /AP << /N 7 0 R >> >>]"
        )
    };
    let off = "/OCProperties << /OCGs [6 0 R] /D << /OFF [6 0 R] >> >>";
    for (layers, notes, content, size) in [
        (off, String::new(), layer.as_str(), (450, 338)),
        ("", stamp(4), small, (450, 338)),
        // Only printed, and hidden.
        ("", stamp(4 | 32), small, (450, 338)),
        ("", stamp(2), small, (450, 338)),
        ("", String::new(), small, (300, 225)),
    ] {
        let objects = [
            format!("<< /Type /Catalog /Pages 2 0 R {layers} >>").into_bytes(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R {notes} \
                 /Resources << /XObject << /P1 5 0 R >> /Properties << /L 6 0 R >> >> >>"
            )
            .into_bytes(),
            stream("", content.as_bytes()),
            photo(1, ""),
            b"<< /Type /OCG /Name (Hidden) >>".to_vec(),
            stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 400 300] \
                 /Resources << /XObject << /P1 5 0 R >> >>",
                large.as_bytes(),
            ),
        ];
        let new = shrink(&session(&file(&objects))).unwrap();
        assert_eq!(sizes(&new.bytes, 0), [size], "{layers} {notes}");
        // Were the hidden ones shown now, the photo would not have been touched.
        assert_eq!(new.pictures, 1);
    }
}

#[test]
fn a_photo_in_a_pattern_or_a_mask_is_left_alone() {
    let small = "q 144 0 0 108 20 20 cm /P1 Do Q";
    let tile = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 300 300] \
         /XStep 300 /YStep 300 /Resources << /XObject << /P 6 0 R >> >>",
        b"q 300 0 0 300 0 0 cm /P Do Q",
    );
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources \
          << /XObject << /P1 6 0 R >> /Pattern << /T 5 0 R >> >> >>"
            .to_vec(),
        stream(
            "",
            format!("/Pattern cs /T scn 0 0 400 300 re f {small}").as_bytes(),
        ),
        tile,
        photo(1, ""),
    ];
    let new = shrink(&session(&file(&objects))).unwrap();
    assert_eq!((new.pictures, sizes(&new.bytes, 0)), (0, vec![(1200, 900)]));
}

#[test]
fn drawings_masks_and_unusual_pictures_stay_exactly_as_they_are() {
    let kind = "/Type /XObject /Subtype /Image /Width 600 /Height 400";
    // Boxes in plain colours, as in a screenshot.
    let drawing: Vec<u8> = (0..600 * 400)
        .flat_map(|i| {
            let (x, y) = (i % 600 / 40, i / 600 / 40);
            [(x * 17) as u8, (y * 25) as u8, ((x + y) % 2 * 255) as u8]
        })
        .collect();
    let noisy = |bytes: usize| -> Vec<u8> {
        let grain = grain(600, 400, 5);
        grain.iter().cycle().take(bytes).copied().collect()
    };
    let rgb = "/ColorSpace /DeviceRGB /BitsPerComponent 8";
    for (entries, data) in [
        (rgb.to_string(), drawing),
        // Four inks, few shades, pixels of one colour left out, one bit, and a stencil.
        (
            "/ColorSpace /DeviceCMYK /BitsPerComponent 8".into(),
            noisy(600 * 400 * 4),
        ),
        (
            "/ColorSpace /DeviceGray /BitsPerComponent 4".into(),
            noisy(300 * 400),
        ),
        (format!("{rgb} /Mask [9 9 9 9 9 9]"), noisy(600 * 400 * 3)),
        (
            "/ColorSpace /DeviceGray /BitsPerComponent 1".into(),
            noisy(75 * 400),
        ),
        (
            "/ImageMask true /BitsPerComponent 1".into(),
            noisy(75 * 400),
        ),
    ] {
        let picture = stream(&format!("{kind} {entries}"), &data);
        let before = book(&["q 72 0 0 48 20 20 cm /P1 Do Q"], &[picture]);
        let new = shrink(&session(&before)).unwrap();
        assert_eq!(new.pictures, 0, "{entries}");
        let [old, new] =
            [&before, &new.bytes].map(|b| extract_embedded_images(&open(b), None).unwrap());
        assert_eq!(old.len(), new.len());
        for (old, new) in old.iter().zip(&new) {
            assert_eq!((old.width, old.height), (new.width, new.height));
            assert!(old.bytes == new.bytes, "{entries}");
        }
    }
}

#[test]
fn a_photo_without_losses_becomes_one_with_and_keeps_its_mask() {
    let pixels = grain(600, 400, 3);
    let rgb: Vec<u8> = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let kind = "/Type /XObject /Subtype /Image /Width 600 /Height 400 /BitsPerComponent 8";
    let mask: Vec<u8> = (0..600 * 400).map(|i| (i % 600 / 3) as u8).collect();
    let before = book(
        &["q 144 0 0 96 20 20 cm /P1 Do Q"],
        &[
            stream(&format!("{kind} /ColorSpace /DeviceRGB /SMask 7 0 R"), &rgb),
            stream(&format!("{kind} /ColorSpace /DeviceGray"), &mask),
        ],
    );
    let new = shrink(&session(&before)).unwrap();
    assert_eq!(new.pictures, 1);
    assert!(new.bytes.len() < before.len() / 10);
    // The mask is as fine as it was, and the picture is seen through it.
    let all = extract_embedded_images(&open(&new.bytes), None).unwrap();
    assert!(all.iter().any(|i| (i.width, i.height) == (600, 400)));
    assert_eq!(count(&new.bytes, b"/SMask"), 1);
}

#[test]
fn what_is_there_twice_is_kept_once() {
    let two = "q 400 0 0 300 0 0 cm /P1 Do Q q 400 0 0 300 0 0 cm /P2 Do Q";
    let one = photo(1, "");
    let before = book(&[two], &[one.clone(), one.clone()]);
    let new = shrink(&session(&before)).unwrap();
    assert_eq!(count(&new.bytes, b"/DCTDecode"), 1);
    assert!(new.bytes.len() < before.len() * 6 / 10);
    // Two that differ stay two.
    let before = book(&[two], &[one, photo(2, "")]);
    let new = shrink(&session(&before)).unwrap();
    assert_eq!(count(&new.bytes, b"/DCTDecode"), 2);
}

#[test]
fn changes_that_are_not_saved_are_in_the_copy() {
    let before = book(
        &["q 144 0 0 108 20 20 cm /P1 Do Q", "", ""],
        &[photo(1, "")],
    );
    let mut edit = session(&before);
    edit.delete_pages(&[1]).unwrap();
    edit.rotate_pages(&[0], 90).unwrap();
    let new = shrink(&edit).unwrap();
    let doc = open(&new.bytes);
    assert_eq!(doc.page_count(), 2);
    assert_eq!(doc.page_info(0).unwrap().rotation, 90);
    assert!(doc.page_text(1).unwrap().text.contains("Leaf 2"));
    assert!(edit.is_dirty());
}

#[test]
fn a_copy_with_new_pages_is_compared_with_the_file_that_has_them() {
    let mut edit = session(&book(&[""], &[]));
    let scans = book(&["q 144 0 0 108 20 20 cm /P1 Do Q"], &[photo(1, "")]);
    edit.insert_from_document(1, open(&scans).into(), None)
        .unwrap();
    let new = shrink(&edit).unwrap();
    assert_eq!(new.pictures, 1);
    assert!(new.before > photo(1, "").len());
    assert!(new.bytes.len() < new.before / 3);
}

#[test]
fn a_password_stays_and_is_never_dropped_unasked() {
    let word: String = ('a'..='h').collect();
    let none = String::new();
    let before = book(&["q 144 0 0 108 20 20 cm /P1 Do Q"], &[photo(1, "")]);
    let mut edit = session(&before);
    let lock = Protection::new(&word, &none, Allowed::default()).unwrap();
    edit.protect(Some(lock)).unwrap();
    let new = shrink(&edit).unwrap();
    assert_eq!(new.pictures, 1);
    let refused = Document::open(new.bytes.clone(), Limits::standalone());
    assert!(matches!(refused, Err(Error::PasswordRequired)));
    let doc = Document::open_with_password(new.bytes.clone(), &word, Limits::standalone());
    assert!(doc.unwrap().page_text(0).unwrap().text.contains("Leaf 0"));

    let edit = EditSession::open_with_password(new.bytes, &word, Limits::standalone()).unwrap();
    assert!(matches!(
        shrink(&edit),
        Err(Error::EncryptionUnsupported(_))
    ));
}

#[test]
fn the_copy_of_a_signed_file_does_not_claim_to_be_signed() {
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] /SigFlags 3 >> \
          /Perms << /DocMDP 5 0 R >> >>"
            .to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [4 0 R] >>".to_vec(),
        b"<< /Type /Annot /Subtype /Widget /FT /Sig /T (Signed) /V 5 0 R /P 3 0 R \
          /Rect [20 20 200 80] /AP << /N 6 0 R >> >>"
            .to_vec(),
        b"<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached \
          /Contents <3000> /ByteRange [0 10 20 30] >>"
            .to_vec(),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 180 60]",
            b"0 0 1 rg 0 0 180 60 re f",
        ),
    ];
    let before = file(&objects);
    assert_eq!(open(&before).security_report().signatures.len(), 1);
    let new = shrink(&session(&before)).unwrap();
    let doc = open(&new.bytes);
    assert!(doc.security_report().signatures.is_empty());
    // What the signature looks like is still there.
    let paints = &doc.page_text(0).unwrap().paints;
    assert_eq!(paints.len(), 1, "{paints:?}");
}

#[test]
fn cancelled() {
    let before = book(&["q 144 0 0 108 20 20 cm /P1 Do Q"], &[photo(1, "")]);
    let edit = session(&before);
    let stop = AtomicBool::new(true);
    let new = edit.smaller(false, &stop, &mut |_| {});
    assert!(matches!(new, Err(Error::Cancelled)));
}

fn sample(lang: &str) -> Vec<u8> {
    let path = format!(
        "{}/../docs/samples/agreement-{lang}.pdf",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(path).unwrap()
}

#[test]
fn a_real_document_stays_the_same() {
    for lang in ["en", "ar"] {
        let before = sample(lang);
        let new = shrink(&session(&before)).unwrap();
        assert_eq!(texts(&new.bytes), texts(&before));
        let (old, new) = (open(&before), open(&new.bytes));
        assert_eq!(old.outline().len(), new.outline().len());
        assert_eq!(old.metadata().title, new.metadata().title);
        // It is no larger than a compact save.
        let plain = session(&before).save_bytes(SaveMode::Compact).unwrap();
        assert!(new.raw_pdf().data().as_ref().len() <= plain.len());
    }
}

/// Files for the job `other-readers`, which opens them with other PDF programs.
#[test]
#[ignore = "writes files to WATHAEQ_SMALLER"]
fn smaller_files_for_other_readers() {
    let dir = std::path::PathBuf::from(std::env::var_os("WATHAEQ_SMALLER").unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let scan = book(
        &["q 200 0 0 150 20 20 cm /P1 Do Q", "/P2 Do"],
        &[photo(1, ""), photo(1, "")],
    );
    for (name, bytes) in [("en", sample("en")), ("ar", sample("ar")), ("scan", scan)] {
        let new = shrink(&session(&bytes)).unwrap();
        std::fs::write(dir.join(format!("{name}.source")), bytes).unwrap();
        std::fs::write(dir.join(format!("{name}.pdf")), new.bytes).unwrap();
    }
}
