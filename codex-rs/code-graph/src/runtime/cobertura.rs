//! Reads Cobertura XML, which most ecosystems can write and continuous integration expects.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;

use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::BytesRef;
use quick_xml::events::BytesStart;
use quick_xml::events::Event;

use super::CoverageFormat;
use super::CoverageReport;
use super::FileExecution;
use super::FunctionExecution;
use super::RuntimeEvidenceError;
use super::parse_count;
use super::source_path;
use super::symbol_name;
use super::unrecognized;

const FORMAT: &str = "Cobertura XML";

#[derive(Default)]
struct Document {
    roots: Vec<String>,
    /// Text of the open `<source>`.
    root: Option<String>,
    files: Vec<FileExecution>,
    by_name: HashMap<String, usize>,
    /// The file of the open `<class>`.
    class: Option<usize>,
    method: Option<Method>,
}

struct Method {
    name: String,
    lines: BTreeMap<u32, u64>,
}

impl Document {
    fn open(&mut self, tag: &BytesStart) {
        match tag.name().0 {
            "source" => self.root = Some(String::new()),
            "class" => {
                self.class = attribute(tag, "filename").map(|name| {
                    *self
                        .by_name
                        .entry(name.into_owned())
                        .or_insert_with_key(|name| {
                            self.files.push(FileExecution {
                                path: name.clone(),
                                ..FileExecution::default()
                            });
                            self.files.len() - 1
                        })
                });
            }
            "method" => {
                let name = attribute(tag, "name").unwrap_or_default().into_owned();
                self.method = Some(Method {
                    name,
                    lines: BTreeMap::new(),
                });
            }
            "line" => {
                let line = attribute(tag, "number")
                    .and_then(|line| line.parse().ok())
                    .filter(|line| *line > 0);
                let hits = attribute(tag, "hits").and_then(|hits| parse_count(&hits));
                if let (Some(line), Some(hits)) = (line, hits) {
                    self.line(line, hits);
                }
            }
            _ => {}
        }
    }

    /// A class repeats the lines of its methods, so the highest count holds and nothing adds up.
    fn line(&mut self, line: u32, hits: u64) {
        let file = self
            .class
            .and_then(|index| self.files.get_mut(index))
            .map(|file| &mut file.lines);
        for lines in file
            .into_iter()
            .chain(self.method.as_mut().map(|method| &mut method.lines))
        {
            let known = lines.entry(line).or_default();
            *known = hits.max(*known);
        }
    }

    fn close(&mut self, name: &str) {
        match name {
            "source" => {
                self.roots.extend(
                    self.root
                        .take()
                        .map(|root| root.trim().to_owned())
                        .filter(|root| !root.is_empty()),
                );
            }
            "class" => self.class = None,
            "method" => {
                let file = self.class.and_then(|index| self.files.get_mut(index));
                if let (Some(method), Some(file)) = (self.method.take(), file)
                    && let Some((line, entered)) = method.lines.first_key_value()
                {
                    let ran = method.lines.values().any(|hits| *hits > 0);
                    file.functions.push(FunctionExecution {
                        name: symbol_name::readable(&method.name),
                        line: *line,
                        count: u64::from(ran).max(*entered),
                    });
                }
            }
            _ => {}
        }
    }

    fn resolve(&self, name: &str, read_source: &dyn Fn(&str) -> Option<String>) -> String {
        if let Some(path) = source_path::from_file_url(name) {
            return path;
        }
        if source_path::is_absolute(name) {
            return name.to_owned();
        }
        let mut candidates = self.roots.iter().map(|root| join(root, name));
        match self.roots.as_slice() {
            [] => name.to_owned(),
            [root] => join(root, name),
            [first, ..] => candidates
                .find(|path| read_source(path).is_some())
                .unwrap_or_else(|| join(first, name)),
        }
    }
}

pub(super) fn parse(
    text: &str,
    read_source: &dyn Fn(&str) -> Option<String>,
) -> Result<CoverageReport, RuntimeEvidenceError> {
    let malformed = |detail: String| RuntimeEvidenceError::Malformed {
        format: FORMAT,
        detail,
    };
    let mut reader = Reader::from_str(text);
    reader.config_mut().expand_empty_elements = true;
    let mut document = Document::default();
    let mut depth = 0_usize;
    let mut recognized = false;
    loop {
        let event = match reader.read_event() {
            Ok(event) => event,
            Err(error) => {
                return Err(malformed(format!(
                    "{error} at byte {}",
                    reader.error_position()
                )));
            }
        };
        match event {
            Event::Start(tag) => {
                // Clover has the same root element, and then a `<project>` instead of packages.
                let expected = if depth == 0 {
                    tag.name().0 == "coverage"
                } else {
                    tag.name().0 != "project"
                };
                if !expected {
                    return Err(unrecognized(text));
                }
                recognized = true;
                depth += 1;
                document.open(&tag);
            }
            Event::End(tag) => {
                depth = depth.saturating_sub(1);
                document.close(tag.name().0);
            }
            Event::Text(content) => {
                if let Some(root) = &mut document.root {
                    root.push_str(&content.xml10_content());
                }
            }
            Event::GeneralRef(reference) => {
                if let Some(root) = &mut document.root {
                    push_reference(root, &reference);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !recognized {
        return Err(unrecognized(text));
    }
    if depth > 0 {
        return Err(malformed(
            "the file ends before its elements are closed, so it may have been cut off".to_owned(),
        ));
    }
    let mut report = CoverageReport::new(CoverageFormat::Cobertura);
    let mut files = std::mem::take(&mut document.files);
    files.retain_mut(|file| {
        file.path = document.resolve(&file.path, read_source);
        let local = !file.path.contains("://");
        if !local {
            report.skip(format!("{}: not a local file", file.path));
        }
        local
    });
    report.add_files(files);
    Ok(report)
}

fn attribute<'a>(tag: &'a BytesStart, name: &str) -> Option<Cow<'a, str>> {
    let found = tag
        .attributes()
        .with_checks(false)
        .flatten()
        .find(|attribute| attribute.key.0 == name)?;
    found.normalized_value(XmlVersion::Implicit1_0).ok()
}

fn push_reference(text: &mut String, reference: &BytesRef) {
    if let Ok(Some(character)) = reference.resolve_char_ref() {
        text.push(character);
    } else if let Some(character) = resolve_predefined_entity(reference) {
        text.push_str(character);
    }
}

fn join(root: &str, name: &str) -> String {
    let windows = root.contains('\\') || source_path::has_drive(root);
    let base = root.trim_end_matches(['/', '\\']);
    match root {
        "." => name.to_owned(),
        _ if windows => format!("{base}\\{}", name.replace('/', "\\")),
        _ => format!("{base}/{name}"),
    }
}
