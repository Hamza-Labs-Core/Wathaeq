// SPDX-License-Identifier: MPL-2.0
//! Change paper in visual coordinates, keeping every reference to a page or widget intact.
use super::*;

/// Dimensions and margins in points as seen with the page turned.
#[derive(Debug, Clone, Copy)]
pub struct ResizeSpec {
    /// Final visible paper size.
    pub paper: PageSize,
    /// Left, top, right and bottom.
    pub margins: [f32; 4],
    /// Fit the visible original uniformly inside the margins.
    pub scale: bool,
    /// Center the page, or start at the visual upper left when false.
    pub center: bool,
}

fn invalid() -> Error {
    Error::InvalidPdf("invalid paper, margins or page geometry".into())
}

#[derive(Debug, Clone, Copy)]
struct Placement {
    scale: f64,
    x: f64,
    y: f64,
    paper: PdfBox,
    source: PdfBox,
}

impl ResizeSpec {
    fn place(self, limits: Limits, source: PdfBox, turn: u16, unit: f64) -> Result<Placement> {
        let (w, h) = self.paper.dimensions(limits)?;
        let (mut w, mut h) = (f64::from(w), f64::from(h));
        let mut margins = self.margins.map(f64::from);
        if margins.iter().any(|v| !v.is_finite() || *v < 0.) || !unit.is_finite() || unit <= 0. {
            return Err(invalid());
        }
        if matches!(turn, 90 | 270) {
            std::mem::swap(&mut w, &mut h);
        }
        margins.rotate_left(usize::from(turn / 90));
        let [left, top, right, bottom] = margins;
        let (inner_w, inner_h) = (w - left - right, h - top - bottom);
        if inner_w < 1. || inner_h < 1. || source.width() <= 0. || source.height() <= 0. {
            return Err(invalid());
        }
        let scale = if self.scale {
            (inner_w / source.width()).min(inner_h / source.height())
        } else {
            unit
        };
        let spare_x = inner_w - scale * source.width();
        let spare_y = inner_h - scale * source.height();
        // Without scaling, never silently cut off part of the page to make room.
        if spare_x < -0.01 || spare_y < -0.01 || !scale.is_finite() || scale < 1e-9 {
            return Err(invalid());
        }
        let from_right = matches!(turn, 180 | 270);
        let from_top = matches!(turn, 0 | 270);
        let offset = |spare, far| {
            if self.center {
                spare / 2.
            } else if far {
                spare
            } else {
                0.
            }
        };
        let x = left + offset(spare_x, from_right) - scale * source.x0;
        let y = bottom + offset(spare_y, from_top) - scale * source.y0;
        if !x.is_finite() || !y.is_finite() {
            return Err(invalid());
        }
        Ok(Placement {
            scale,
            x,
            y,
            paper: PdfBox::new(0., 0., w, h),
            source,
        })
    }
}

impl Placement {
    fn axis(self, value: f64, vertical: bool) -> f64 {
        self.scale * value + if vertical { self.y } else { self.x }
    }

    fn content(
        self,
        builder: &mut PdfBuilder,
        id: u32,
        doc: &Document,
        index: usize,
    ) -> Result<()> {
        let old = crate::overlay::resolve_flat_contents(
            builder,
            id,
            Some(doc.raw_pdf().xref()),
            doc.limits().max_depth,
        )?;
        let mut contents = Vec::new();
        if !old.is_empty() {
            let Self {
                scale: s,
                x,
                y,
                source: r,
                ..
            } = self;
            // A bigger sheet must not reveal material outside the previous CropBox.
            let prefix = format!(
                "q\n{s:.12} 0 0 {s:.12} {x:.9} {y:.9} cm\n{:.9} {:.9} {:.9} {:.9} re W n\n",
                r.x0,
                r.y0,
                r.width(),
                r.height()
            );
            let mut stream = |data| {
                builder
                    .try_add_object(PdfVal::Stream {
                        dict: Vec::new(),
                        data,
                    })
                    .map(PdfVal::obj_ref)
            };
            contents.push(stream(prefix.into_bytes())?);
            contents.extend(old);
            contents.push(stream(b"\nQ\n".to_vec())?);
        }
        let page = builder.get_object_mut(id).ok_or_else(invalid)?;
        if !contents.is_empty() {
            page.dict_set(b"Contents", PdfVal::Array(contents));
        }
        page.dict_set(b"MediaBox", self.paper.to_pdf_val());
        page.dict_set(b"CropBox", self.paper.to_pdf_val());
        page.dict_remove(b"UserUnit");
        let boxes = page_boxes(doc, index)?;
        for (key, b) in [
            (b"TrimBox".as_slice(), boxes.trim),
            (b"BleedBox", boxes.bleed),
            (b"ArtBox", boxes.art),
        ] {
            if let Some(b) = b {
                let mapped = PdfBox::new(
                    self.axis(b.x0, false),
                    self.axis(b.y0, true),
                    self.axis(b.x1, false),
                    self.axis(b.y1, true),
                );
                page.dict_set(key, mapped.clamp_to(self.paper)?.to_pdf_val());
            }
        }
        Ok(())
    }
}

// Visit references iteratively. In particular, a long chain of outline siblings is
// not recursion, and an annotation can be both a widget and a form's child.
#[derive(Clone, Copy)]
enum Role {
    Page(Option<Placement>),
    Annotation(Option<Placement>),
    Fields,
    Catalog,
    Names,
    Destinations,
    Action,
    Actions,
    Outline,
}

struct Rewrite<'a> {
    doc: &'a Document,
    builder: PdfBuilder,
    placements: HashMap<u32, Placement>,
    pending: Vec<(u32, u16, Role)>,
    seen: HashSet<u32>,
}

impl Rewrite<'_> {
    fn resolve(&self, value: &PdfVal) -> Result<PdfVal> {
        resolve_pdf_val(
            &self.builder,
            Some(self.doc.raw_pdf().xref()),
            value,
            self.doc.limits().max_depth,
        )?
        .map(|(_, v)| v)
        .ok_or_else(invalid)
    }

    fn numbers(
        &self,
        value: &mut PdfVal,
        p: Placement,
        distances: bool,
        depth: usize,
    ) -> Result<()> {
        if depth > self.doc.limits().max_depth {
            return Err(invalid());
        }
        if matches!(value, PdfVal::Ref(..)) {
            *value = self.resolve(value)?;
        }
        if let PdfVal::Array(values) = value {
            for (i, v) in values.iter_mut().enumerate() {
                if matches!(v, PdfVal::Ref(..)) {
                    *v = self.resolve(v)?;
                }
                if let Some(n) = v.as_f64() {
                    *v = PdfVal::Real(if distances {
                        p.scale * n
                    } else {
                        p.axis(n, i % 2 == 1)
                    });
                } else if matches!(v, PdfVal::Array(_)) {
                    self.numbers(v, p, distances, depth + 1)?;
                }
            }
        }
        Ok(())
    }

    fn destination(&self, items: &mut [PdfVal]) -> Result<bool> {
        let [PdfVal::Ref(id, _), PdfVal::Name(kind), args @ ..] = items else {
            return Ok(false);
        };
        let Some(p) = self.placements.get(id) else {
            return Ok(true);
        };
        let axes: &[bool] = match kind.as_slice() {
            b"XYZ" => &[false, true],
            b"FitR" => &[false, true, false, true],
            b"FitH" | b"FitBH" => &[true],
            b"FitV" | b"FitBV" => &[false],
            _ => &[],
        };
        // A null coordinate means "keep the current position". Zoom is dimensionless.
        for (arg, &axis) in args.iter_mut().zip(axes) {
            if let Some(n) = self.resolve(arg)?.as_f64() {
                *arg = PdfVal::Real(p.axis(n, axis));
            }
        }
        Ok(true)
    }

    fn visit(&mut self, value: &mut PdfVal, role: Role, depth: usize) -> Result<()> {
        use Role::*;
        if depth > self.doc.limits().max_depth {
            return Err(invalid());
        }
        match value {
            PdfVal::Ref(id, g) => {
                if self.seen.insert(*id) {
                    self.pending.push((*id, *g, role));
                }
            }
            PdfVal::Array(items) => {
                if matches!(role, Destinations | Action) && self.destination(items)? {
                    return Ok(());
                }
                for item in items {
                    self.visit(item, role, depth + 1)?;
                }
            }
            PdfVal::Dict(entries) => {
                let entry = |name: &[u8]| {
                    entries
                        .iter()
                        .find(|(k, _)| k.as_slice() == name)
                        .map(|(_, v)| v)
                };
                let local = entry(b"S")
                    .is_none_or(|v| matches!(v, PdfVal::Name(n) if n.as_slice() == b"GoTo"));
                // Page annotations are visited first. A widget reachable only via the
                // field tree still identifies its page with /P. Never scale it twice.
                let placement = match role {
                    Annotation(p) => p,
                    Fields => entry(b"P")
                        .and_then(PdfVal::as_ref_num)
                        .and_then(|id| self.placements.get(&id).copied()),
                    _ => None,
                };
                for (key, v) in entries {
                    let key = key.as_slice();
                    if let Some(p) = placement {
                        match key {
                            b"Rect" | b"QuadPoints" | b"Vertices" | b"InkList" | b"L" | b"CL"
                            | b"Path" => self.numbers(v, p, false, 0)?,
                            b"RD" | b"Border" => self.numbers(v, p, true, 0)?,
                            _ => {}
                        }
                    }
                    let next = match (role, key) {
                        (Catalog, b"OpenAction") | (_, b"A") => Action,
                        (Catalog, b"Outlines") => Outline,
                        (Catalog, b"AcroForm") | (Fields, b"Fields" | b"Kids") => Fields,
                        (Catalog, b"Names") => Names,
                        (Catalog | Names, b"Dests") | (_, b"Dest") => Destinations,
                        (Outline, b"First" | b"Next") => Outline,
                        (Page(p), b"Annots") | (Annotation(p), b"Popup") => Annotation(p),
                        (_, b"AA") => Actions,
                        (Actions, _) | (Action, b"Next") => Action,
                        (Action, b"D") if local => Destinations,
                        (Destinations, _) => Destinations,
                        _ => continue,
                    };
                    self.visit(v, next, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(mut self) -> Result<PdfBuilder> {
        while let Some((id, g, role)) = self.pending.pop() {
            let mut value = self.resolve(&PdfVal::Ref(id, g))?;
            if !matches!(value, PdfVal::Array(_) | PdfVal::Dict(_)) {
                continue;
            }
            let before = value.clone();
            self.visit(&mut value, role, 0)?;
            if before != value {
                self.builder.set_object_with_gen(id, g, value);
            }
        }
        Ok(self.builder)
    }
}

fn resized(doc: &Document, selected: &BTreeSet<usize>, spec: ResizeSpec) -> Result<Vec<u8>> {
    let pdf = doc.raw_pdf();
    let limits = doc.limits();
    let info = inspect_pdf_base_xref(pdf, limits)?;
    let mut edit = Rewrite {
        doc,
        builder: PdfBuilder::try_with_start_after(info.max_obj_id)?,
        placements: HashMap::new(),
        pending: Vec::new(),
        seen: HashSet::new(),
    };
    let root = pdf.xref().root_id();
    let root_ref = (root.obj_number, checked_pdf_gen(root.gen_number)?);
    edit.pending.push((root_ref.0, root_ref.1, Role::Catalog));
    // Incoming links can live on any page, including an unchanged one.
    for (index, page) in pdf.pages().iter().enumerate() {
        let oid = page.raw().obj_id().ok_or_else(invalid)?;
        let id = oid.obj_number;
        let g = checked_pdf_gen(oid.gen_number)?;
        let placement = if selected.contains(&index) {
            let b = page.intersected_crop_box();
            let source = PdfBox::new(b.x0, b.y0, b.x1, b.y1);
            let unit = page.raw().get::<f32>(b"UserUnit").unwrap_or(1.);
            let p = spec.place(
                limits,
                source,
                doc.page_info(index)?.rotation,
                f64::from(unit),
            )?;
            let dict = convert_dict_preserving_refs(page.raw(), limits.max_depth, &[])?;
            edit.builder.set_object_with_gen(id, g, dict);
            p.content(&mut edit.builder, id, doc, index)?;
            edit.placements.insert(id, p);
            Some(p)
        } else {
            None
        };
        edit.seen.insert(id);
        edit.pending.push((id, g, Role::Page(placement)));
    }
    let builder = edit.finish()?;
    let info_ref = info
        .info_ref
        .map(|oid| checked_pdf_gen(oid.gen_number).map(|g| (oid.obj_number, g)))
        .transpose()?;
    write_incremental_update(
        pdf.data().as_ref(),
        doc.security_report().encryption.encrypted,
        builder.objects(),
        &info.obj_gens,
        root_ref,
        info_ref,
        info.max_obj_id,
        info.startxref_offset,
        info.uses_xref_stream,
    )
}

impl EditSession {
    /// Resize the zero-based selection in one undo step. Coordinates of later edits are
    /// relative to the new sheet. Refuse an empty selection or a non-fitting unscaled page.
    #[tracing::instrument(level = "info", skip(self, selected), fields(pages = selected.len()))]
    pub fn resize_pages(&mut self, selected: &[usize], spec: ResizeSpec) -> Result<()> {
        self.ensure_base_editable("resize pages")?;
        let selected: BTreeSet<_> = selected.iter().copied().collect();
        if selected.is_empty() || selected.last().is_some_and(|&i| i >= self.page_count()) {
            return Err(invalid());
        }
        // Keep pending overlays separately editable, and lay them out on the new sheet.
        // Materialize comments, widgets and links first so their objects keep the same
        // identity in /Annots, /Fields, /Kids, /Popup and /IRT.
        let mut staged = self.snapshot();
        staged.current.overlays.clear();
        staged.current.overlay_slot_targets.clear();
        let doc = if staged.pages_untouched()
            && staged.current.marks.is_empty()
            && staged.current.properties.is_none()
        {
            Arc::clone(staged.base_document())
        } else {
            let bytes = staged.save_open(SaveOptions {
                mode: SaveMode::Incremental,
                allow_decrypt: false,
            })?;
            Arc::new(Document::open(bytes, self.limits)?)
        };
        if doc.page_count() != self.page_count() {
            return Err(invalid());
        }
        let bytes = resized(&doc, &selected, spec)?;
        let mut next = Self::open(bytes, self.limits)?;
        if next.page_count() != self.page_count() {
            return Err(invalid());
        }
        for (new, old) in next.current.pages.iter_mut().zip(&self.current.pages) {
            new.slot_id = old.slot_id;
        }
        next.current.overlays.clone_from(&self.current.overlays);
        next.current
            .overlay_slot_targets
            .clone_from(&self.current.overlay_slot_targets);
        self.checkpoint(true);
        // Do not invalidate pending redactions on untouched pages. Even resizing to
        // the same paper size can move text when the margins change.
        let revisions = Arc::make_mut(&mut self.geometry_revisions);
        for i in selected {
            revisions.insert(next.current.pages[i].slot_id, self.revision);
        }
        self.sources[0] = next.sources.remove(0);
        self.base_bytes = next.base_bytes;
        self.current = next.current;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MarkKind, NewMark, Rect};

    fn spec() -> ResizeSpec {
        ResizeSpec {
            paper: PageSize::Custom(240., 440.),
            margins: [20.; 4],
            scale: true,
            center: true,
        }
    }

    fn fixture() -> Vec<u8> {
        let ops = "BT /F1 12 Tf 20 180 Td (paper) Tj ET";
        let stream = format!("<< /Length {} >>\nstream\n{ops}\nendstream", ops.len());
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [7 0 R 14 0 R] >> /OpenAction [3 0 R /FitH 140] /Names << /Dests << /Names [(place) 11 0 R] >> >> /Outlines 12 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 300] >>",
            "<< /Type /Page /Parent 2 0 R /CropBox [10 20 110 220] /TrimBox [15 25 105 215] /ArtBox [20 30 100 210] /BleedBox [10 20 110 220] /Resources << /Font << /F1 5 0 R >> >> /Contents 10 0 R /Annots 9 0 R >>",
            "<< /Type /Page /Parent 2 0 R /Annots [<< /Type /Annot /Subtype /Link /Rect [1 2 50 60] /A << /S /GoTo /D [3 0 R /XYZ 40 180 1.5] >> >>] >>",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
            &stream,
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (field) /Rect [20 30 40 50] /P 3 0 R >>",
            "<< /Type /Annot /Subtype /Ink /Rect [30 40 60 70] /InkList [[30 40 60 70]] /Contents (ink) /P 3 0 R >>",
            "[7 0 R 8 0 R << /Type /Annot /Subtype /Link /Rect [20 30 40 50] /QuadPoints [20 50 40 50 20 30 40 30] /Dest [4 0 R /FitV 25] >>]",
            "[6 0 R]",
            "<< /D [3 0 R /FitR 10 20 110 220] >>",
            "<< /Type /Outlines /First 13 0 R /Last 13 0 R /Count 1 >>",
            "<< /Parent 12 0 R /Title (chapter) /Dest [3 0 R /XYZ null 80 null] >>",
            "<< /FT /Tx /T (other) /Kids [15 0 R] >>",
            "<< /Type /Annot /Subtype /Widget /Parent 14 0 R /P 3 0 R /Rect [15 25 25 35] >>",
        ];
        let mut bytes = String::from("%PDF-1.7\n");
        let mut offsets = String::new();
        for (i, object) in objects.iter().enumerate() {
            offsets += &format!("{:010} 00000 n \n", bytes.len());
            bytes += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
        }
        let start = bytes.len();
        let size = objects.len() + 1;
        bytes += &format!("xref\n0 {size}\n0000000000 65535 f \n{offsets}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n");
        bytes.into_bytes()
    }

    fn numbers(dict: &HDict<'_>, key: &[u8]) -> Vec<f32> {
        dict.get::<HArray<'_>>(key)
            .unwrap()
            .filter_iter::<f32>()
            .collect()
    }

    #[test]
    fn both_writers_keep_widgets_links_comments_and_incoming_destinations_aligned() {
        let limits = Limits::standalone();
        let mut edit = EditSession::open(fixture(), limits).unwrap();
        let before = edit.page_places();
        edit.resize_pages(&[0, 0], spec()).unwrap();
        assert_ne!(edit.page_places()[0], before[0]);
        assert_eq!(edit.page_places()[1], before[1]);
        for mode in [SaveMode::Incremental, SaveMode::Compact] {
            let doc = Document::open(edit.save_bytes(mode).unwrap(), limits).unwrap();
            let boxes = page_boxes(&doc, 0).unwrap();
            assert_eq!(boxes.media, PdfBox::new(0., 0., 240., 440.));
            assert_eq!(boxes.crop, boxes.media);
            assert_eq!(boxes.trim, Some(PdfBox::new(30., 30., 210., 410.)));
            assert_eq!(boxes.art, Some(PdfBox::new(40., 40., 200., 400.)));
            assert_eq!(boxes.bleed, Some(PdfBox::new(20., 20., 220., 420.)));
            assert_eq!(doc.page_info(1).unwrap().width, 200.);
            assert_eq!(doc.search("paper").len(), 1);
            let pdf = doc.raw_pdf();
            let first = &pdf.pages()[0];
            let stream = String::from_utf8_lossy(first.page_stream().unwrap());
            assert!(
                stream.contains(" cm")
                    && stream.contains(" re W n")
                    && stream.trim_end().ends_with('Q')
            );
            let catalog = pdf.xref().get::<HDict<'_>>(pdf.xref().root_id()).unwrap();
            let fields = catalog
                .get::<HDict<'_>>(b"AcroForm")
                .unwrap()
                .get::<HArray<'_>>(b"Fields")
                .unwrap();
            let annots = first.raw().get::<HArray<'_>>(b"Annots").unwrap();
            let a: Vec<_> = annots.iter::<HDict<'_>>().collect();
            assert_eq!(
                a[0].obj_id(),
                fields.iter::<HDict<'_>>().next().unwrap().obj_id()
            );
            assert_eq!(numbers(&a[0], b"Rect"), [40., 40., 80., 80.]);
            let child = fields
                .iter::<HDict<'_>>()
                .nth(1)
                .unwrap()
                .get::<HArray<'_>>(b"Kids")
                .unwrap()
                .iter::<HDict<'_>>()
                .next()
                .unwrap();
            assert_eq!(numbers(&child, b"Rect"), [30., 30., 50., 50.]);
            assert_eq!(numbers(&a[1], b"Rect"), [60., 60., 120., 120.]);
            let ink = a[1]
                .get::<HArray<'_>>(b"InkList")
                .unwrap()
                .iter::<HArray<'_>>()
                .next()
                .unwrap();
            assert_eq!(
                ink.filter_iter::<f32>().collect::<Vec<_>>(),
                [60., 60., 120., 120.]
            );
            assert_eq!(
                numbers(&a[2], b"QuadPoints"),
                [40., 80., 80., 80., 40., 40., 80., 40.]
            );
            assert_eq!(numbers(&a[2], b"Dest"), [25.]);
            let links = pdf.pages()[1].raw().get::<HArray<'_>>(b"Annots").unwrap();
            let link = links.iter::<HDict<'_>>().next().unwrap();
            assert_eq!(numbers(&link, b"Rect"), [1., 2., 50., 60.]);
            assert_eq!(
                numbers(&link.get::<HDict<'_>>(b"A").unwrap(), b"D"),
                [80., 340., 1.5]
            );
            assert_eq!(numbers(&catalog, b"OpenAction"), [260.]);
            let named = catalog
                .get::<HDict<'_>>(b"Names")
                .unwrap()
                .get::<HDict<'_>>(b"Dests")
                .unwrap()
                .get::<HArray<'_>>(b"Names")
                .unwrap()
                .filter_iter::<HDict<'_>>()
                .next()
                .unwrap();
            assert_eq!(numbers(&named, b"D"), [20., 20., 220., 420.]);
            let bookmark = catalog
                .get::<HDict<'_>>(b"Outlines")
                .unwrap()
                .get::<HDict<'_>>(b"First")
                .unwrap();
            assert_eq!(numbers(&bookmark, b"Dest"), [140.]);
        }
    }

    #[test]
    fn geometry_is_one_step_between_earlier_and_later_edits_and_recovers() {
        let limits = Limits::standalone();
        let mut edit = EditSession::open(fixture(), limits).unwrap();
        let place = edit.page_id(0);
        let area = Rect {
            x: 10.,
            y: 10.,
            w: 30.,
            h: 10.,
        };
        let quad = edit.base_document().display_quad(0, area).unwrap();
        edit.add_mark(
            0,
            NewMark {
                kind: MarkKind::Highlight,
                quads: vec![quad],
                color: [255, 240, 0],
                text: "here".into(),
                author: String::new(),
                date: String::new(),
            },
        )
        .unwrap();
        let rev = edit.revision();
        edit.resize_pages(&[0], spec()).unwrap();
        let after = edit
            .marks()
            .0
            .into_iter()
            .find(|m| m.text == "here")
            .unwrap();
        assert_eq!(after.quads[0][0], quad[0] * 2.);
        assert_eq!(after.quads[0][1], quad[1] * 2. - 20.);
        assert_eq!(edit.page_id(0), place);
        edit.rotate_pages(&[0], 90).unwrap();
        assert!(edit.undo() && edit.undo());
        assert_eq!(edit.revision(), rev);
        assert_eq!(edit.page_summaries()[0].width, 100.);
        assert!(edit.redo());
        let saved = edit.recovery_bytes(None).unwrap();
        let session = EditSession::from_recovery(&saved, None, limits).unwrap();
        assert_eq!(session.page_summaries()[0].height, 440.);
        assert!(edit.redo());
        assert_eq!(edit.page_summaries()[0].width, 440.);
    }

    #[test]
    fn invalid_or_non_fitting_selections_leave_both_history_stacks_alone() {
        let mut edit = EditSession::open(fixture(), Limits::standalone()).unwrap();
        edit.rotate_pages(&[1], 90).unwrap();
        assert!(edit.undo());
        for invalid in [
            ResizeSpec {
                margins: [f32::NAN; 4],
                ..spec()
            },
            ResizeSpec {
                margins: [-1.; 4],
                ..spec()
            },
            ResizeSpec {
                margins: [121.; 4],
                ..spec()
            },
            ResizeSpec {
                paper: PageSize::Custom(180., 270.),
                scale: false,
                ..spec()
            },
        ] {
            assert!(edit.resize_pages(&[0, 1], invalid).is_err());
        }
        assert!(edit.resize_pages(&[2], spec()).is_err());
        assert!(edit.resize_pages(&[], spec()).is_err());
        assert!(!edit.can_undo() && edit.can_redo() && !edit.is_dirty());
    }

    #[test]
    fn physical_margins_and_upper_left_anchor_follow_each_rotation() {
        let limits = Limits::standalone();
        let spec = ResizeSpec {
            margins: [10., 20., 30., 40.],
            scale: false,
            center: false,
            ..spec()
        };
        let source = PdfBox::new(0., 0., 100., 150.);
        for (turn, x, y) in [
            (0, 10., 270.),
            (90, 20., 10.),
            // The right edge of the PDF is the visual left at 180 degrees.
            (180, 240. - 10. - 100., 20.),
            (270, 320., 80.),
        ] {
            let p = spec.place(limits, source, turn, 1.).unwrap();
            assert_eq!((p.x, p.y), (x, y), "rotation {turn}");

            // The fixture's BleedBox coincides with its off-origin CropBox. Check
            // the actual result through the reader's PDF-to-display transform too.
            let mut edit = EditSession::open(fixture(), limits).unwrap();
            edit.rotate_pages(&[0], i32::from(turn)).unwrap();
            edit.resize_pages(&[0], spec).unwrap();
            let doc = edit.base_document();
            let page = doc.page_info(0).unwrap();
            assert_eq!((page.width, page.height, page.rotation), (240., 440., turn));
            let PdfBox { x0, y0, x1, y1 } = page_boxes(doc, 0).unwrap().bleed.unwrap();
            let visible = doc
                .quad_display(0, &[x0, y0, x1, y0, x0, y1, x1, y1])
                .unwrap();
            assert_eq!((visible.x, visible.y), (10., 20.), "rotation {turn}");
            let size = if matches!(turn, 90 | 270) {
                (200., 100.)
            } else {
                (100., 200.)
            };
            assert_eq!((visible.w, visible.h), size, "rotation {turn}");
        }
        for size in [
            PageSize::A3,
            PageSize::A4,
            PageSize::A5,
            PageSize::Letter,
            PageSize::Legal,
        ] {
            let (w, h) = size.dimensions(limits).unwrap();
            let p = ResizeSpec {
                paper: size,
                ..spec
            }
            .place(limits, source, 90, 1.)
            .unwrap();
            assert_eq!(
                (p.paper.width(), p.paper.height()),
                (f64::from(h), f64::from(w))
            );
        }
    }
}
