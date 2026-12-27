// SPDX-License-Identifier: MPL-2.0
//! Page geometry stays in displayed points until a measurement is committed.
use super::{
    markup::{pdf_date, Action, Desk},
    view_to_page, Markup, PageTools, ViewerWindow,
};
use slint::ComponentHandle;
use std::fmt::Write;
use std::rc::Rc;
use wathaeq_core::{
    marks::{measurement_number, Measurement, Unit},
    MarkKind, NewMark, Result,
};

const UNITS: [Unit; 6] = [
    Unit::Millimetres,
    Unit::Centimetres,
    Unit::Metres,
    Unit::Inches,
    Unit::Feet,
    Unit::Points,
];

fn ratio(text: &str) -> Option<f64> {
    let normalized: String = text
        .chars()
        .map(|c| match c {
            '٠'..='٩' => (b'0' + (c as u32 - '٠' as u32) as u8) as char,
            '۰'..='۹' => (b'0' + (c as u32 - '۰' as u32) as u8) as char,
            '٫' => '.',
            _ => c,
        })
        .collect();
    let (paper, real) = normalized
        .split_once([':', '/'])
        .unwrap_or(("1", &normalized));
    let (paper, real) = (
        paper.trim().parse::<f64>().ok()?,
        real.trim().parse::<f64>().ok()?,
    );
    let value = real / paper;
    (paper > 0. && (0.001..=1e6).contains(&value)).then_some(value)
}

fn kind(mode: i32) -> Option<MarkKind> {
    match mode {
        3 => Some(MarkKind::Distance),
        4 => Some(MarkKind::Perimeter),
        5 => Some(MarkKind::Area),
        _ => None,
    }
}

/// Major ticks fall on 1, 2 or 5 times a power of ten, at least 64 logical pixels apart.
fn interval(per_point: f64, zoom: f64) -> f64 {
    let target = 64. * per_point / zoom.max(0.01);
    let base = 10f64.powf(target.log10().floor());
    let multiple = if target <= base {
        1.
    } else if target <= base * 2. {
        2.
    } else if target <= base * 5. {
        5.
    } else {
        10.
    };
    base * multiple / per_point
}

fn trail(points: &[(f32, f32)], closed: bool) -> String {
    let mut commands = String::new();
    for (i, (x, y)) in points.iter().enumerate() {
        write!(
            commands,
            "{} {x:.3} {y:.3} ",
            if i == 0 { "M" } else { "L" }
        )
        .unwrap();
    }
    if closed && points.len() >= 3 {
        commands.push('Z');
    }
    commands
}

pub(crate) fn bind(win: &ViewerWindow, desk: &Rc<Desk>) {
    let ui = win.global::<PageTools>();
    ui.on_number(|value, rtl| measurement_number(f64::from(value), rtl).into());
    ui.on_interval(|per_point, zoom| interval(f64::from(per_point), f64::from(zoom)) as f32);
    ui.on_report(|mode, page, zoom| tracing::debug!(mode, page, zoom, "page inspection tool"));
    let d = Rc::clone(desk);
    ui.on_conversion(move |page, units, scale| {
        let Some(ratio) = ratio(&scale) else {
            return 0.;
        };
        let Some(unit) = UNITS.get(units as usize) else {
            return 0.;
        };
        let Ok(s) = d.parts.state.try_borrow() else {
            return 0.;
        };
        s.doc
            .points_per_unit(page as usize)
            .map_or(0., |pt| (pt * unit.per_point() * ratio) as f32)
    });
    let d = Rc::clone(desk);
    let vertices = std::cell::RefCell::new(Vec::<(f32, f32)>::new());
    ui.on_point(move |action| {
        let Some(win) = d.weak.upgrade() else { return };
        let ui = win.global::<PageTools>();
        let mut path = vertices.borrow_mut();
        if action == 0 {
            path.clear();
            ui.set_trail(Default::default());
            ui.set_result(Default::default());
            ui.set_count(0);
            return;
        }
        let Some(kind) = kind(ui.get_mode()) else {
            return;
        };
        if action == 3 {
            path.pop();
        }
        let xy = (ui.get_pos_x(), ui.get_pos_y());
        let distinct = path
            .last()
            .is_none_or(|&(x, y)| (x - xy.0).hypot(y - xy.1) > 0.001);
        if action == 1 && distinct && path.len() < 4096 {
            path.push(xy);
        }
        ui.set_count(path.len() as i32);
        let finish = action == 2 || (action == 1 && kind == MarkKind::Distance && path.len() == 2);
        let mut points = path.clone();
        if !finish && action == 4 && !points.is_empty() && distinct && points.len() < 4096 {
            points.push(xy);
        }
        ui.set_trail(trail(&points, kind == MarkKind::Area).into());
        ui.set_result(Default::default());
        let (Some(&unit), Some(scale)) = (
            UNITS.get(ui.get_units() as usize),
            ratio(&ui.get_ratio_text()),
        ) else {
            return;
        };
        let page = ui.get_page() as usize;
        let s = d.parts.state.borrow();
        let (Ok(info), Ok(points_per_unit)) = (s.doc.page_info(page), s.doc.points_per_unit(page))
        else {
            return;
        };
        let rotation = s.options.rotation;
        let mut m = Measurement {
            points: points
                .iter()
                .map(|&(x, y)| [f64::from(x), f64::from(y)])
                .collect(),
            unit,
            scale,
            points_per_unit,
        };
        let Ok(label) = m.label(kind, win.get_rtl()) else {
            if finish {
                ui.set_result(
                    if win.get_rtl() {
                        "حدّد نقاطًا مختلفة"
                    } else {
                        "Choose distinct points"
                    }
                    .into(),
                );
            }
            return;
        };
        ui.set_result(label.clone().into());
        if !finish {
            return;
        }
        let converted = points
            .iter()
            .map(|&(x, y)| {
                let (x, y) = view_to_page(info, rotation, x, y);
                s.doc.display_to_user(page, x, y).map(|(x, y)| [x, y])
            })
            .collect::<Result<Vec<_>>>();
        let Ok(converted) = converted else { return };
        m.points = converted;
        drop(s);
        let mark = NewMark {
            kind,
            quads: Vec::new(),
            color: [20, 113, 186],
            text: label,
            author: win.global::<Markup>().get_author().trim().into(),
            date: pdf_date(),
        };
        drop(path);
        if d.request(Action::Measure(page, mark, m)) {
            vertices.borrow_mut().clear();
            ui.set_count(0);
            ui.set_trail(Default::default());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scale_uses_paper_then_real_in_either_script() {
        for (text, value) in [
            ("1:100", 100.),
            ("١ : ٢٥٫٥", 25.5),
            ("5/2", 0.4),
            ("۵۰", 50.),
        ] {
            assert_eq!(ratio(text), Some(value));
        }
        for text in [
            "0",
            "-1",
            "0:5",
            "-1:-1",
            "nan",
            "inf",
            "1:1:1",
            "1:1000001",
        ] {
            assert_eq!(ratio(text), None);
        }
    }
    #[test]
    fn ruler_spacing_remains_readable_at_every_zoom() {
        for unit in UNITS {
            for zoom in [0.1, 0.5, 1., 2., 8.] {
                let spacing = interval(unit.per_point() * 100., zoom);
                assert!((63.99..=160.01).contains(&(spacing * zoom)));
            }
        }
        assert_eq!(
            trail(&[(2., 3.), (4., 5.), (6., 7.)], true),
            "M 2.000 3.000 L 4.000 5.000 L 6.000 7.000 Z"
        );
    }
}
