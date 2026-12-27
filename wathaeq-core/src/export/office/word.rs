// SPDX-License-Identifier: MPL-2.0
use super::*;

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

fn paragraph(s: &str, heading: bool) -> String {
    let style = if heading {
        r#"<w:pStyle w:val="Heading1"/>"#
    } else {
        ""
    };
    let (direction, run) = if rtl(s) {
        ("<w:bidi/>", "<w:rtl/>")
    } else {
        ("", "")
    };
    let s = escape(s);
    format!(
        r#"<w:p><w:pPr>{style}{direction}</w:pPr><w:r><w:rPr>{run}</w:rPr><w:t xml:space="preserve">{s}</w:t></w:r></w:p>"#
    )
}

fn table(body: &mut String, block: &Block) {
    body.push_str("<w:tbl><w:tblPr><w:tblW w:w=\"5000\" w:type=\"pct\"/></w:tblPr><w:tblGrid>");
    for _ in &block.rows[0] {
        body.push_str("<w:gridCol/>");
    }
    body.push_str("</w:tblGrid>");
    for cells in &block.rows {
        body.push_str("<w:tr>");
        for cell in cells {
            body.push_str("<w:tc>");
            body.push_str(&paragraph(&cell.text, false));
            body.push_str("</w:tc>");
        }
        body.push_str("</w:tr>");
    }
    body.push_str("</w:tbl>");
}

fn image(
    body: &mut String,
    package: &mut Package,
    rels: &mut String,
    id: usize,
    p: &Picture,
) -> Result<()> {
    let path = package.picture("word", p, id)?;
    rels.push_str(&relationship(id, "image", &path));
    let scale = (468. / p.rect.w).min(648. / p.rect.h).min(1.) * 12700.;
    let w = (p.rect.w * scale).max(1.) as u32;
    let h = (p.rect.h * scale).max(1.) as u32;
    body.push_str(&format!(r#"<w:p><w:r><w:drawing><wp:inline><wp:extent cx="{w}" cy="{h}"/><wp:docPr id="{id}" name="Image {id}"/><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic><pic:nvPicPr><pic:cNvPr id="{id}" name="Image {id}"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed="rId{id}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{w}" cy="{h}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>"#));
    Ok(())
}

pub(super) fn write(
    package: &mut Package,
    pages: impl Iterator<Item = Result<Page>>,
) -> Result<()> {
    package.xml("word/styles.xml","wordprocessingml.styles",&format!(r#"<w:styles xmlns:w="{W}"><w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:basedOn w:val="Normal"/><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:rPr><w:b/><w:bCs/><w:sz w:val="32"/><w:szCs w:val="32"/></w:rPr></w:style></w:styles>"#))?;
    let mut body = format!(
        r#"<w:document xmlns:w="{W}" xmlns:r="{REL}" xmlns:a="{DRAW}" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><w:body>"#
    );
    let mut rels = relationship(1, "styles", "styles.xml");
    let mut id = 1;
    for page in pages {
        let mut page = page?;
        if page.info.index != 0 {
            body.push_str(r#"<w:p><w:r><w:br w:type="page"/></w:r></w:p>"#);
        }
        page.pictures.sort_by(|a, b| a.rect.y.total_cmp(&b.rect.y));
        let mut pictures = page.pictures.iter().peekable();
        for block in page.blocks {
            while let Some(p) = pictures.next_if(|p| p.rect.y <= block.rect.y) {
                id += 1;
                image(&mut body, package, &mut rels, id, p)?;
            }
            if block.rows[0].len() > 1 {
                table(&mut body, &block);
            } else {
                body.push_str(&paragraph(&block.rows[0][0].text, block.heading));
            }
        }
        for p in pictures {
            id += 1;
            image(&mut body, package, &mut rels, id, p)?;
        }
        if body.len() + rels.len() > package.remaining {
            return Err(limit());
        }
    }
    body.push_str("</w:body></w:document>");
    package.relationships("word/_rels/document.xml.rels", &rels)?;
    package.xml("word/document.xml", "wordprocessingml.document.main", &body)
}
