// SPDX-License-Identifier: MPL-2.0
use super::*;

const P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const GROUP: &str = r#"<p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>"#;
const GEOMETRY: &str = r#"<a:prstGeom prst="rect"><a:avLst/></a:prstGeom>"#;

fn theme() -> String {
    let mut colors = String::new();
    for (name, rgb) in [
        ("dk1", "000000"),
        ("lt1", "FFFFFF"),
        ("dk2", "243444"),
        ("lt2", "EEEEEE"),
        ("accent1", "267378"),
        ("accent2", "825435"),
        ("accent3", "41754B"),
        ("accent4", "546391"),
        ("accent5", "AC5B48"),
        ("accent6", "99752A"),
        ("hlink", "0000FF"),
        ("folHlink", "800080"),
    ] {
        colors.push_str(&format!(r#"<a:{name}><a:srgbClr val="{rgb}"/></a:{name}>"#));
    }
    let fonts = r#"<a:latin typeface="Arial"/><a:ea typeface=""/><a:cs typeface="Arial"/>"#;
    let fill = r#"<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>"#;
    let fills = fill.repeat(3);
    let lines = format!(r#"<a:ln w="12700">{fill}</a:ln>"#).repeat(3);
    let effects = "<a:effectStyle><a:effectLst/></a:effectStyle>".repeat(3);
    format!(
        r#"<a:theme xmlns:a="{DRAW}" name="Wathaeq"><a:themeElements><a:clrScheme name="Wathaeq">{colors}</a:clrScheme><a:fontScheme name="Arial"><a:majorFont>{fonts}</a:majorFont><a:minorFont>{fonts}</a:minorFont></a:fontScheme><a:fmtScheme name="Wathaeq"><a:fillStyleLst>{fills}</a:fillStyleLst><a:lnStyleLst>{lines}</a:lnStyleLst><a:effectStyleLst>{effects}</a:effectStyleLst><a:bgFillStyleLst>{fills}</a:bgFillStyleLst></a:fmtScheme></a:themeElements></a:theme>"#
    )
}

fn paragraph(text: &str, size: u32, bold: bool) -> String {
    let direction = if rtl(text) {
        r#"rtl="1" algn="r""#
    } else {
        r#"rtl="0" algn="l""#
    };
    let bold = u8::from(bold);
    let text = escape(text);
    format!(
        r#"<a:p><a:pPr {direction}/><a:r><a:rPr sz="{size}" b="{bold}"><a:solidFill><a:srgbClr val="000000"/></a:solidFill><a:latin typeface="Arial"/><a:cs typeface="Arial"/></a:rPr><a:t>{text}</a:t></a:r></a:p>"#
    )
}

fn shapes(
    package: &mut Package,
    page: Page,
    width: f32,
    height: f32,
    media: &mut usize,
    rels: &mut String,
) -> Result<String> {
    let scale = (width / page.info.width).min(height / page.info.height);
    let position = |r: Rect| {
        let x = (r.x * scale + (width - page.info.width * scale) * 0.5).round() as i64;
        let y = (r.y * scale + (height - page.info.height * scale) * 0.5).round() as i64;
        let w = (r.w * scale).max(1.) as u32;
        let h = (r.h * scale).max(1.) as u32;
        format!(r#"<a:off x="{x}" y="{y}"/><a:ext cx="{w}" cy="{h}"/>"#)
    };
    let mut xml = String::new();
    let mut id = 1;
    for p in page.pictures {
        id += 1;
        *media += 1;
        let path = package.picture("ppt", &p, *media)?;
        rels.push_str(&relationship(id, "image", &format!("../{path}")));
        let pos = position(p.rect);
        xml.push_str(&format!(r#"<p:pic><p:nvPicPr><p:cNvPr id="{id}" name="Image {id}"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed="rId{id}"/><a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr><a:xfrm>{pos}</a:xfrm>{GEOMETRY}</p:spPr></p:pic>"#));
    }
    for block in page.blocks {
        id += 1;
        let pos = position(block.rect);
        let size = (block.size * scale / 127.).clamp(100., 400000.) as u32;
        let first = &block.rows[0];
        if first.len() == 1 {
            let p = paragraph(&first[0].text, size, block.heading);
            xml.push_str(&format!(r#"<p:sp><p:nvSpPr><p:cNvPr id="{id}" name="Text {id}"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm>{pos}</a:xfrm>{GEOMETRY}<a:noFill/></p:spPr><p:txBody><a:bodyPr lIns="0" rIns="0" tIns="0" bIns="0"><a:normAutofit/></a:bodyPr><a:lstStyle/>{p}</p:txBody></p:sp>"#));
        } else {
            xml.push_str(&format!(r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="{id}" name="Table {id}"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm>{pos}</p:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tblPr/><a:tblGrid>"#));
            for (j, c) in first.iter().enumerate() {
                let right = first
                    .get(j + 1)
                    .map_or(block.rect.x + block.rect.w, |c| c.rect.x);
                let w = ((right - c.rect.x) * scale).max(1.) as u32;
                xml.push_str(&format!(r#"<a:gridCol w="{w}"/>"#));
            }
            xml.push_str("</a:tblGrid>");
            let h = (block.rect.h * scale / block.rows.len() as f32).max(1.) as u32;
            for cells in block.rows {
                xml.push_str(&format!(r#"<a:tr h="{h}">"#));
                for c in cells {
                    let p = paragraph(&c.text, size, false);
                    xml.push_str(&format!(r#"<a:tc><a:txBody><a:bodyPr/><a:lstStyle/>{p}</a:txBody><a:tcPr marL="0" marR="0" marT="0" marB="0"/></a:tc>"#));
                }
                xml.push_str("</a:tr>");
            }
            xml.push_str("</a:tbl></a:graphicData></a:graphic></p:graphicFrame>");
        }
        if xml.len() > package.remaining {
            return Err(limit());
        }
    }
    Ok(xml)
}

pub(super) fn write(
    package: &mut Package,
    pages: impl Iterator<Item = Result<Page>>,
    first: PageInfo,
) -> Result<()> {
    let ns = format!(r#"xmlns:p="{P}" xmlns:a="{DRAW}" xmlns:r="{REL}""#);
    let map = r#"<p:clrMap accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" bg1="lt1" bg2="lt2" tx1="dk1" tx2="dk2" hlink="hlink" folHlink="folHlink"/>"#;
    package.xml("ppt/theme/theme1.xml", "theme", &theme())?;
    package.xml("ppt/slideMasters/slideMaster1.xml","presentationml.slideMaster",&format!(r#"<p:sldMaster {ns}><p:cSld><p:spTree>{GROUP}</p:spTree></p:cSld>{map}<p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst></p:sldMaster>"#))?;
    package.relationships(
        "ppt/slideMasters/_rels/slideMaster1.xml.rels",
        &(relationship(1, "slideLayout", "../slideLayouts/slideLayout1.xml")
            + &relationship(2, "theme", "../theme/theme1.xml")),
    )?;
    package.xml("ppt/slideLayouts/slideLayout1.xml","presentationml.slideLayout",&format!(r#"<p:sldLayout {ns} type="blank"><p:cSld name="Blank"><p:spTree>{GROUP}</p:spTree></p:cSld></p:sldLayout>"#))?;
    package.relationships(
        "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
        &relationship(1, "slideMaster", "../slideMasters/slideMaster1.xml"),
    )?;
    let mut ids = String::new();
    let mut rels = relationship(1, "slideMaster", "slideMasters/slideMaster1.xml");
    let mut media = 0;
    let width = (first.width * 12700.).clamp(914400., 51206400.) as u32;
    let height = (first.height * 12700.).clamp(914400., 51206400.) as u32;
    for page in pages {
        let page = page?;
        let n = page.info.index + 1;
        ids.push_str(&format!(
            r#"<p:sldId id="{}" r:id="rId{}"/>"#,
            n + 255,
            n + 1
        ));
        rels.push_str(&relationship(
            n + 1,
            "slide",
            &format!("slides/slide{n}.xml"),
        ));
        let mut links = relationship(1, "slideLayout", "../slideLayouts/slideLayout1.xml");
        let content = shapes(
            package,
            page,
            width as f32,
            height as f32,
            &mut media,
            &mut links,
        )?;
        package.xml(
            &format!("ppt/slides/slide{n}.xml"),
            "presentationml.slide",
            &format!(
                r#"<p:sld {ns}><p:cSld><p:spTree>{GROUP}{content}</p:spTree></p:cSld></p:sld>"#
            ),
        )?;
        package.relationships(&format!("ppt/slides/_rels/slide{n}.xml.rels"), &links)?;
    }
    package.relationships("ppt/_rels/presentation.xml.rels", &rels)?;
    package.xml("ppt/presentation.xml","presentationml.presentation.main",&format!(r#"<p:presentation {ns}><p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst><p:sldIdLst>{ids}</p:sldIdLst><p:sldSz cx="{width}" cy="{height}"/><p:notesSz cx="6858000" cy="9144000"/></p:presentation>"#))
}
