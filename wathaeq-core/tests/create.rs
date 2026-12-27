// SPDX-License-Identifier: MPL-2.0
use wathaeq_core::{
    create,
    image_io::{encode_jpeg, encode_png},
    Document, EditSession, Limits, PageSize,
};

fn dimensions(bytes: Vec<u8>) -> Vec<(u32, u32)> {
    let doc = Document::open(bytes, Limits::attachment()).unwrap();
    (0..doc.page_count())
        .map(|i| {
            let page = doc.page_info(i).unwrap();
            (page.width.round() as u32, page.height.round() as u32)
        })
        .collect()
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn blank_starts_unsaved_without_a_phantom_undo_step() {
    let limits = Limits::attachment();
    let pdf = create::blank(3, PageSize::Custom(792., 612.), limits).unwrap();
    assert_eq!(dimensions(pdf.clone()), vec![(792, 612); 3]);
    let mut edit = EditSession::open(pdf, limits).unwrap();
    edit.mark_new();
    assert!(edit.is_dirty());
    assert!(!edit.can_undo());
    edit.rotate_pages(&[1], 90).unwrap();
    assert!(edit.undo());
    assert!(edit.is_dirty());
    edit.mark_saved();
    assert!(!edit.is_dirty());
    assert!(create::blank(0, PageSize::Letter, limits).is_err());
    assert!(create::blank(limits.max_pages + 1, PageSize::A4, limits).is_err());
}

#[test]
fn picture_order_repetitions_density_and_original_jpeg_survive() {
    let limits = Limits::attachment();
    let mut jpeg = encode_jpeg(60, 30, &[255; 60 * 30 * 4], 85).unwrap();
    jpeg[13..18].copy_from_slice(&[1, 0, 144, 0, 144]);
    let png = encode_png(19, 44, &[100; 19 * 44 * 4]).unwrap();
    let pdf = create::pictures([Ok(png.clone()), Ok(jpeg.clone()), Ok(png)], None, limits).unwrap();
    assert!(contains(&pdf, b"/DCTDecode"));
    assert!(contains(&pdf, b"/DeviceRGB"));
    assert!(contains(&pdf, &jpeg));
    assert_eq!(dimensions(pdf), [(19, 44), (30, 15), (19, 44)]);
}

#[test]
fn exif_turns_the_page_without_rewriting_the_photo() {
    let jpeg = encode_jpeg(40, 20, &[120; 40 * 20 * 4], 87).unwrap();
    for turn in 1..=8 {
        let mut photo = jpeg[..2].to_vec();
        photo.extend_from_slice(
            b"\xff\xe1\x00\x22Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0",
        );
        photo.extend([turn, 0, 0, 0, 0, 0, 0, 0]);
        photo.extend_from_slice(&jpeg[2..]);
        let pdf = create::pictures([Ok(photo.clone())], None, Limits::attachment()).unwrap();
        assert!(contains(&pdf, &photo));
        assert_eq!(
            dimensions(pdf),
            [if turn > 4 { (20, 40) } else { (40, 20) }]
        );
    }
}

#[test]
fn paper_centres_the_picture_inside_the_margin_and_rejects_bad_input() {
    let limits = Limits::attachment();
    let png = encode_png(40, 20, &[255; 40 * 20 * 4]).unwrap();
    let pdf = create::pictures([Ok(png.clone())], Some((PageSize::Letter, 18.)), limits).unwrap();
    assert!(contains(&pdf, b"576 0 0 288 18 252 cm"));
    assert_eq!(dimensions(pdf), [(612, 792)]);
    for margin in [306., -1., f32::NAN] {
        assert!(
            create::pictures([Ok(png.clone())], Some((PageSize::Letter, margin)), limits).is_err()
        );
    }
    assert!(create::pictures([], None, limits).is_err());
    assert!(create::pictures([Ok(png), Ok(vec![1])], None, limits).is_err());
}
