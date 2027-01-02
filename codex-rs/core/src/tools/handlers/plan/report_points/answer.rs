//! Owns reading the headings and listed points of an answer from its Markdown.

use pulldown_cmark::Event;
use pulldown_cmark::HeadingLevel;
use pulldown_cmark::Options;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;
use std::collections::BTreeSet;

/// Enough to recognize a point. The answer itself is in the conversation.
const SHOWN_CHARS: usize = 120;
const UNTITLED: &str = "without a heading";


pub(super) struct Section {
    pub(super) heading: String,
    /// None for a list, which stands under the heading above it.
    pub(super) level: Option<HeadingLevel>,
    pub(super) points: Vec<String>,
}

/// In their order. Each list follows the heading that it stands under.
pub(super) fn sections(answer: &str) -> Vec<Section> {
    Reader::default().read(answer)
}

fn has_word(text: &str) -> bool {
    text.split(|c: char| !c.is_alphabetic()).any(|word| word.chars().count() > 3)
}

fn shortened(text: &str) -> String {
    match text.char_indices().nth(SHOWN_CHARS) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}

/// The rows of one list or table as points.
fn points(rows: &[Vec<String>]) -> Vec<String> {
    let columns = rows.iter().map(Vec::len).max().unwrap_or_default();
    // A priority or an area that several rows share names none of them.
    let names_rows = |column: &usize| {
        let cells = rows.iter().filter_map(|row| row.get(*column)).filter(|cell| has_word(cell)).collect::<Vec<_>>();
        cells.len() == rows.len() && cells.iter().collect::<BTreeSet<_>>().len() == rows.len()
    };
    let naming = (0..columns).find(names_rows);
    rows.iter().filter_map(|row| {
        let column = naming.or_else(|| row.iter().position(|cell| has_word(cell)))?;
        let (name, rest) = (row.get(column)?, &row[column + 1..]);
        // It measures something and asks for nothing.
        let is_data = rest.iter().any(|cell| cell.contains(|c: char| c.is_ascii_digit()))
            && !rest.iter().any(|cell| has_word(cell));
        if is_data || !has_word(name) {
            return None;
        }
        let numbered = row.iter().take_while(|cell| !cell.contains(char::is_alphabetic)).count();
        Some(shortened(&row[numbered..].join(" | ")))
    }).collect()
}

/// Reads headings and the rows of top-level lists and tables. What a row nests stays with it, and
/// quotes and code are examples.
#[derive(Default)]
struct Reader {
    sections: Vec<Section>,
    /// How many elements are open.
    depth: usize,
    /// Of the list or table that is open.
    rows: Option<Vec<Vec<String>>>,
    /// The cells of a table row, or the one text of anything else.
    cells: Vec<String>,
    /// The paragraph before a list says what the list is.
    lead_in: String,
}

impl Reader {
    fn read(mut self, text: &str) -> Vec<Section> {
        for event in Parser::new_ext(text, Options::ENABLE_TABLES) {
            match event {
                Event::Start(tag) => self.open(&tag),
                Event::End(tag) => self.close(tag),
                Event::Text(text) | Event::Code(text) => self.add(&text),
                Event::SoftBreak | Event::HardBreak => self.add(" "),
                _ => {}
            }
        }
        self.sections
    }

    fn open(&mut self, tag: &Tag<'_>) {
        if self.depth == 0 {
            self.cells = vec![String::new()];
            self.rows = matches!(tag, Tag::List(_) | Tag::Table(_)).then(Vec::new);
        } else if self.depth == 1 && self.rows.is_some() {
            self.cells.clear();
            if matches!(tag, Tag::Item) {
                self.cells.push(String::new());
            }
        } else if matches!(tag, Tag::TableCell) {
            self.cells.push(String::new());
        } else if matches!(tag, Tag::List(_) | Tag::Paragraph | Tag::CodeBlock(_) | Tag::BlockQuote(_)) {
            // Only the first line of an item names it.
            self.add("\n");
        }
        self.depth += 1;
    }

    fn add(&mut self, text: &str) {
        if let Some(cell) = self.cells.last_mut() {
            cell.push_str(text);
        }
    }

    fn close(&mut self, tag: TagEnd) {
        self.depth -= 1;
        match tag {
            TagEnd::Heading(level) if self.depth == 0 => {
                let heading = std::mem::take(&mut self.cells).concat().trim().to_owned();
                self.sections.push(Section { heading, level: Some(level), points: Vec::new() });
                self.lead_in.clear();
            }
            TagEnd::Paragraph if self.depth == 0 => self.lead_in = std::mem::take(&mut self.cells).concat(),
            TagEnd::Item | TagEnd::TableRow if self.depth == 1 => {
                let cells = std::mem::take(&mut self.cells).iter()
                    .map(|cell| cell.trim().lines().next().unwrap_or_default().trim().to_owned())
                    .collect();
                if let Some(rows) = &mut self.rows {
                    rows.push(cells);
                }
            }
            TagEnd::List(_) | TagEnd::Table if self.depth == 0 => {
                let points = points(&self.rows.take().unwrap_or_default());
                let heading = self.heading_of_list();
                self.sections.push(Section { heading, level: None, points });
            }
            _ => {}
        }
    }

    /// The heading above the list, with the sentence that introduces it.
    fn heading_of_list(&mut self) -> String {
        let lead_in = std::mem::take(&mut self.lead_in);
        let lead_in = lead_in.trim();
        let start = [". ", "! ", "? "].iter().filter_map(|end| Some(lead_in.rfind(end)? + end.len())).max();
        let introduced = lead_in[start.unwrap_or_default()..].strip_suffix(':').filter(|sentence| has_word(sentence));
        let above = self.sections.iter().rev().find(|section| section.level.is_some());
        match (above, introduced) {
            (Some(above), Some(sentence)) => format!("{}: {sentence}", above.heading),
            (Some(above), None) => above.heading.clone(),
            (None, Some(sentence)) => sentence.to_owned(),
            (None, None) => UNTITLED.to_owned(),
        }
    }
}
