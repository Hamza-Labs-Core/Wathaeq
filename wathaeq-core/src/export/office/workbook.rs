// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::collections::HashMap;
const S: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";

fn column(mut number: usize) -> String {
    let mut name = String::new();
    while number > 0 {
        number -= 1;
        name.insert(0, (b'A' + (number % 26) as u8) as char);
        number /= 26;
    }
    name
}

// Retain identifiers, leading zeroes and values outside Excel's precision as text.
fn number(s: &str) -> Option<String> {
    let value: String = s
        .chars()
        .map(|c| match c {
            '٠'..='٩' => char::from(b'0' + (c as u32 - '٠' as u32) as u8),
            '۰'..='۹' => char::from(b'0' + (c as u32 - '۰' as u32) as u8),
            '٫' => '.',
            _ => c,
        })
        .collect();
    let digits = value.strip_prefix('-').unwrap_or(&value);
    if digits.starts_with('0') && digits.len() > 1 && !digits.starts_with("0.")
        || digits.len() > 15
        || !digits.bytes().all(|c| c.is_ascii_digit() || c == b'.')
    {
        return None;
    }
    value
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .map(|_| value)
}

pub(super) fn write(
    package: &mut Package,
    pages: impl Iterator<Item = Result<Page>>,
) -> Result<()> {
    let mut sheets = String::new();
    let mut rels = String::new();
    let mut shared = String::new();
    let mut ids = HashMap::<String, usize>::new();
    let mut count = 0;
    let mut last = 0;
    for page in pages {
        let page = page?;
        let n = page.info.index + 1;
        last = n;
        sheets.push_str(&format!(
            r#"<sheet name="Page {n}" sheetId="{n}" r:id="rId{n}"/>"#
        ));
        rels.push_str(&relationship(
            n,
            "worksheet",
            &format!("worksheets/sheet{n}.xml"),
        ));
        let direction = u8::from(page.rtl);
        let mut xml = format!(
            r#"<worksheet xmlns="{S}"><sheetViews><sheetView workbookViewId="0" rightToLeft="{direction}"/></sheetViews><sheetFormatPr defaultColWidth="22" defaultRowHeight="16"/><sheetData>"#
        );
        for (index, mut cells) in page.blocks.into_iter().flat_map(|b| b.rows).enumerate() {
            let n = index + 1;
            if n > 1_048_576 || cells.len() > 16384 {
                return Err(limit());
            }
            if page.rtl {
                cells.reverse();
            }
            xml.push_str(&format!(r#"<row r="{n}">"#));
            for (i, c) in cells.into_iter().enumerate() {
                let address = format!("{}{n}", column(i + 1));
                if let Some(value) = number(&c.text) {
                    xml.push_str(&format!(r#"<c r="{address}" t="n"><v>{value}</v></c>"#));
                } else {
                    if c.text.encode_utf16().count() > 32767 {
                        return Err(limit());
                    }
                    let next = ids.len();
                    let id = ids.entry(c.text).or_insert_with_key(|s| {
                        shared.push_str(&format!(
                            r#"<si><t xml:space="preserve">{}</t></si>"#,
                            escape(s)
                        ));
                        next
                    });
                    count += 1;
                    xml.push_str(&format!(r#"<c r="{address}" t="s"><v>{id}</v></c>"#));
                }
            }
            xml.push_str("</row>");
            if xml.len() + shared.len() > package.remaining {
                return Err(limit());
            }
        }
        xml.push_str("</sheetData></worksheet>");
        package.xml(
            &format!("xl/worksheets/sheet{n}.xml"),
            "spreadsheetml.worksheet",
            &xml,
        )?;
    }
    rels.push_str(&relationship(
        last + 1,
        "sharedStrings",
        "sharedStrings.xml",
    ));
    package.xml(
        "xl/sharedStrings.xml",
        "spreadsheetml.sharedStrings",
        &format!(
            r#"<sst xmlns="{S}" count="{count}" uniqueCount="{}">{shared}</sst>"#,
            ids.len()
        ),
    )?;
    package.relationships("xl/_rels/workbook.xml.rels", &rels)?;
    package.xml("xl/workbook.xml","spreadsheetml.sheet.main",&format!(r#"<workbook xmlns="{S}" xmlns:r="{REL}"><bookViews><workbookView/></bookViews><sheets>{sheets}</sheets></workbook>"#))
}
