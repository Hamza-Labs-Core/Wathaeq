// SPDX-License-Identifier: MPL-2.0
//! UTF-8 CommonMark with tables. Raw HTML and link destinations are inert.
use crate::create::flow::{Flow, Style};
use crate::publication::{invalid, limit, traced};
use crate::{Limits, Result};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

pub fn open_to_pdf(bytes: &[u8], limits: Limits) -> Result<Vec<u8>> {
    traced("markdown", "open", || {
        let limits = limits.clamped();
        if bytes.len()
            > limits
                .max_input_bytes
                .min(limits.max_stream_bytes)
                .min(16 << 20)
        {
            return Err(limit());
        }
        let md = std::str::from_utf8(bytes)
            .map_err(|_| invalid())?
            .trim_start_matches('\u{feff}');
        let mut flow = Flow::new(limits)?;
        let mut styles = Vec::new();
        let mut style = Style::default();
        let mut lists = Vec::new();
        let mut cell = false;
        for event in Parser::new_ext(md, Options::ENABLE_TABLES) {
            match event {
                Event::Start(tag) => {
                    if styles.len() >= limits.max_depth {
                        return Err(limit());
                    }
                    styles.push(style);
                    match tag {
                        Tag::Heading { level, .. } => {
                            flow.flush()?;
                            style.heading = level as usize;
                        }
                        Tag::Strong => style.bold = true,
                        Tag::Emphasis => style.italic = true,
                        Tag::BlockQuote(_) => {
                            flow.flush()?;
                            style.quote = true;
                        }
                        Tag::CodeBlock(_) => {
                            flow.flush()?;
                            style.code = true;
                        }
                        Tag::List(start) => {
                            flow.flush()?;
                            lists.push(start);
                        }
                        Tag::Item => {
                            flow.flush()?;
                            if let Some(Some(n)) = lists.last_mut() {
                                flow.text(style, &format!("{n}. "));
                                *n = n.saturating_add(1);
                            } else {
                                flow.text(style, "- ")
                            }
                        }
                        Tag::TableHead | Tag::TableRow => {
                            flow.flush()?;
                            cell = false;
                            style.bold = matches!(tag, Tag::TableHead);
                        }
                        Tag::TableCell => {
                            if cell {
                                flow.text(style, " | ")
                            }
                            cell = true;
                        }
                        _ => {}
                    }
                }
                Event::End(tag) => {
                    match tag {
                        TagEnd::List(_) => {
                            lists.pop();
                            flow.flush()?;
                        }
                        TagEnd::Paragraph
                        | TagEnd::Heading(_)
                        | TagEnd::Item
                        | TagEnd::BlockQuote(_)
                        | TagEnd::CodeBlock
                        | TagEnd::TableRow
                        | TagEnd::TableHead => flow.flush()?,
                        _ => {}
                    }
                    style = styles.pop().ok_or_else(invalid)?;
                }
                Event::Text(text) => flow.text(style, &text),
                Event::Code(code) => flow.text(
                    Style {
                        code: true,
                        ..style
                    },
                    &code,
                ),
                Event::SoftBreak => flow.text(style, " "),
                Event::HardBreak | Event::Rule => flow.flush()?,
                _ => {}
            }
        }
        flow.flush()?;
        if let Some(first) = flow.headings.first() {
            flow.info.title = first.title.clone();
        }
        flow.finish(vec![])
    })
}
