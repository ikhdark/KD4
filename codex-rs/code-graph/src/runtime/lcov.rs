//! Reads lcov tracefiles, as written by lcov, llvm-cov, Node, Istanbul and many others.

use std::collections::BTreeMap;
use std::collections::HashMap;

use super::CoverageFormat;
use super::CoverageReport;
use super::FileExecution;
use super::FunctionExecution;
use super::add_line;
use super::parse_count;
use super::symbol_name;

#[derive(Default)]
struct Section<'a> {
    path: &'a str,
    lines: BTreeMap<u32, u64>,
    /// `FN` records: line and raw name.
    declared: Vec<(u32, &'a str)>,
    /// `FNDA` records: raw name to its counts in the order written.
    hits: HashMap<&'a str, Vec<u64>>,
    /// lcov 2 `FNL` records: function index to line.
    indexed: HashMap<&'a str, u32>,
    functions: Vec<FunctionExecution>,
}

impl<'a> Section<'a> {
    fn read(&mut self, record: &str, value: &'a str) -> Option<()> {
        match record {
            "DA" => {
                let (line, rest) = value.split_once(',')?;
                let count = rest.split(',').next().and_then(parse_count)?;
                add_line(&mut self.lines, line.trim().parse().ok()?, count);
            }
            "FN" => {
                let (line, rest) = value.split_once(',')?;
                // lcov 2 puts the end line before the name.
                let name = match rest.split_once(',') {
                    Some((end, name)) if end.parse::<u32>().is_ok() => name,
                    _ => rest,
                };
                self.declared.push((line.trim().parse().ok()?, name));
            }
            "FNDA" => {
                let (count, name) = value.split_once(',')?;
                self.hits.entry(name).or_default().push(parse_count(count)?);
            }
            "FNL" => {
                let mut fields = value.split(',');
                let index = fields.next()?;
                self.indexed
                    .insert(index, fields.next()?.trim().parse().ok()?);
            }
            "FNA" => {
                let mut fields = value.splitn(3, ',');
                let line = *self.indexed.get(fields.next()?)?;
                let count = parse_count(fields.next()?)?;
                self.functions.push(FunctionExecution {
                    name: symbol_name::readable(fields.next()?),
                    line,
                    count,
                });
            }
            // Branches, totals and the test name say nothing about lines.
            _ => {}
        }
        Some(())
    }

    fn finish(mut self) -> FileExecution {
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for (line, name) in self.declared {
            // JavaScript tools repeat a name within a file; its counts follow the same order.
            let position = seen.entry(name).or_default();
            let counts = self.hits.get(name);
            let count = counts
                .and_then(|counts| counts.get(*position).or(counts.last()))
                .or(self.lines.get(&line))
                .copied()
                .unwrap_or(0);
            *position += 1;
            self.functions.push(FunctionExecution {
                name: symbol_name::readable(name),
                line,
                count,
            });
        }
        FileExecution {
            path: self.path.to_owned(),
            lines: self.lines,
            functions: self.functions,
        }
    }
}

pub(super) fn parse(text: &str) -> CoverageReport {
    let mut report = CoverageReport::new(CoverageFormat::Lcov);
    let mut files = Vec::new();
    let mut section: Option<Section> = None;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim_end();
        if line == "end_of_record" {
            files.extend(section.take().map(Section::finish));
            continue;
        }
        let Some((record, value)) = line.split_once(':') else {
            if !line.is_empty() && !line.starts_with('#') {
                report.skip(unreadable(index, line));
            }
            continue;
        };
        if record == "SF" {
            files.extend(section.take().map(Section::finish));
            section = Some(Section {
                path: value.trim(),
                ..Section::default()
            });
        } else if let Some(section) = &mut section
            && section.read(record, value).is_none()
        {
            report.skip(unreadable(index, line));
        }
    }
    if let Some(section) = section {
        report.skip(format!(
            "{}: the report ends inside this file, so later lines may be missing",
            section.path
        ));
        files.push(section.finish());
    }
    report.add_files(files);
    report
}

fn unreadable(index: usize, line: &str) -> String {
    let start: String = line.chars().take(80).collect();
    format!("report line {}: unreadable record {start:?}", index + 1)
}
