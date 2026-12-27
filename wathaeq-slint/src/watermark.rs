// SPDX-License-Identifier: MPL-2.0
//! The inspector keeps the chosen bytes stable between preview and application.
use super::*;

fn rgb(text: &str) -> Option<[f32; 3]> {
    let hex = text.trim().strip_prefix('#').unwrap_or(text.trim());
    if hex.len() != 6 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    Some([16, 8, 0].map(|shift| ((value >> shift) & 255u32) as f32 / 255.))
}

fn page_index(text: &str) -> Option<usize> {
    text.trim()
        .chars()
        .map(|ch| match ch {
            '٠'..='٩' => char::from(b'0' + (ch as u32 - '٠' as u32) as u8),
            '۰'..='۹' => char::from(b'0' + (ch as u32 - '۰' as u32) as u8),
            _ => ch,
        })
        .collect::<String>()
        .parse::<usize>()
        .ok()?
        .checked_sub(1)
}

fn preview(edit: &EditSession, layer: &OverlayLayer, page: usize) -> Result<Image> {
    let mut copy = edit.snapshot();
    copy.add_overlay(layer.clone())?;
    let doc = copy.live_document()?;
    let info = doc.page_info(page)?;
    let scale = 360. / info.width.max(info.height).max(1.);
    let rendered = wathaeq_render::render_checked(
        &doc,
        page,
        scale,
        RenderOptions::default(),
        &AtomicBool::new(false),
    )?;
    if rendered.partial {
        return Err(Error::InvalidPdf("Incomplete preview".into()));
    }
    Ok(Image::from_rgba8(rendered_to_pixels(&rendered)))
}

pub(super) fn wire(win: &ViewerWindow, state: &Rc<RefCell<Session>>, refresh: &RefreshReader) {
    let chosen = Rc::new(RefCell::new(Vec::new()));
    let weak = win.as_weak();
    let target = Rc::clone(&chosen);
    let session = Rc::clone(state);
    win.on_mark_chosen(move |path| {
        let Some(w) = weak.upgrade() else { return };
        if w.get_update_installing() {
            return;
        }
        let file = std::path::Path::new(path.as_str());
        let pdf = file
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
        let limits = session.borrow().edit.limits();
        let result = read_bounded_local_file(file, limits).and_then(|bytes| {
            if pdf {
                let doc = Document::open(bytes.clone(), limits)?;
                if doc.page_count() == 0 || doc.security_report().encryption.encrypted {
                    return Err(Error::InvalidPdf("Unavailable PDF".into()));
                }
            } else {
                wathaeq_core::decode_image(&bytes, limits)?;
            }
            Ok(bytes)
        });
        let Ok(bytes) = result else {
            w.set_error_text(
                if w.get_rtl() {
                    "تعذّر فتح الصورة أو ملف PDF. اختر ملفًا غير مقفل."
                } else {
                    "Cannot open picture or PDF. Choose an unlocked file."
                }
                .into(),
            );
            return;
        };
        *target.borrow_mut() = bytes;
        w.set_mark_ready(false);
        w.set_mark_source(
            file.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref()
                .into(),
        );
        w.set_mark_pdf(pdf);
        w.set_mark_page("1".into());
        w.set_mark_kind(1);
        w.set_watermark_angle(0);
        w.set_error_text("".into());
    });
    let weak = win.as_weak();
    let state = Rc::clone(state);
    let refresh = Rc::clone(refresh);
    win.on_try_mark(move |apply| {
        let Some(w) = weak.upgrade() else { return };
        if w.get_update_installing() || !writing::make_way(&w) {
            return;
        }
        w.set_mark_ready(false);
        let rtl = w.get_rtl();
        let mut s = state.borrow_mut();
        let background = w.get_mark_kind() == 2;
        let content = if background {
            let Some(color) = rgb(&w.get_mark_color()) else {
                w.set_error_text(
                    if rtl {
                        "أدخل لونًا مثل #CDE9FF."
                    } else {
                        "Enter a color such as #CDE9FF."
                    }
                    .into(),
                );
                return;
            };
            WatermarkContent::Background { color }
        } else if w.get_mark_kind() != 1 || chosen.borrow().is_empty() {
            return;
        } else if w.get_mark_pdf() {
            let Some(page_index) = page_index(&w.get_mark_page()) else {
                w.set_error_text(
                    if rtl {
                        "أدخل رقم صفحة يبدأ من ١."
                    } else {
                        "Enter a source page starting at 1."
                    }
                    .into(),
                );
                return;
            };
            WatermarkContent::PdfPage {
                bytes: chosen.borrow().clone(),
                page_index,
            }
        } else {
            WatermarkContent::Image {
                bytes: chosen.borrow().clone(),
            }
        };
        let page = s.selected_pages.first().copied().unwrap_or(0);
        let layer = OverlayLayer::Watermark(WatermarkConfig {
            content,
            angle_deg: w.get_watermark_angle() as f32,
            opacity: w.get_watermark_opacity().clamp(0.05, 1.),
            // The original PDF watermark API fits at 60%, raster at 50%.
            scale: if w.get_mark_pdf() && !background {
                w.get_mark_size() * (0.5 / 0.6)
            } else {
                w.get_mark_size()
            },
            offset_x: w.get_mark_x(),
            offset_y: w.get_mark_y(),
            placement: if background || w.get_watermark_behind() {
                OverlayPlacement::Behind
            } else {
                OverlayPlacement::Above
            },
            tile: !background && w.get_watermark_tile(),
            pages: (!s.selected_pages.is_empty()).then(|| s.selected_organizer_pages()),
            ..Default::default()
        });
        tracing::debug!(background, apply, "Rendering page overlay");
        // Validate against the same page tree before committing to the undo history.
        let Ok(image) = preview(&s.edit, &layer, page) else {
            w.set_error_text(
                if rtl {
                    "تعذّرت المعاينة. تحقق من الملف ورقم الصفحة."
                } else {
                    "Cannot preview. Check the file and source page."
                }
                .into(),
            );
            return;
        };
        w.set_error_text("".into());
        if apply {
            if let Err(err) = s.edit.add_overlay(layer) {
                w.set_error_text(err.to_string().into());
                return;
            }
            refresh(&w, &mut s);
            w.set_status(
                if rtl {
                    "أُضيفت الطبقة. لم تُحفظ بعد."
                } else {
                    "Overlay added. Changes haven't been saved yet."
                }
                .into(),
            );
        } else {
            w.set_mark_preview(image);
            w.set_mark_ready(true);
            w.set_status(
                if rtl {
                    format!("معاينة الصفحة {}", page + 1)
                } else {
                    format!("Preview of page {}", page + 1)
                }
                .into(),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn color_and_source_page_are_strict() {
        assert_eq!(rgb(" #ff00FF "), Some([1., 0., 1.]));
        for bad in ["#fff", "ff00gg", "00١٢", "#ffffff00"] {
            assert_eq!(rgb(bad), None);
        }
        assert_eq!(page_index(" ٢٣ "), Some(22));
        assert_eq!(page_index("۳"), Some(2));
        assert_eq!(page_index("0"), None);
        assert_eq!(page_index("-1"), None);
    }
}
