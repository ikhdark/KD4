//! Reads the JSON report of coverage.py (`coverage json`), which knows whether a line ran.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::Count;
use super::CoverageFormat;
use super::CoverageReport;
use super::FileExecution;
use super::FunctionExecution;
use super::RuntimeEvidenceError;
use super::add_line;
use super::malformed_json;

#[derive(Deserialize)]
struct Report {
    files: BTreeMap<String, Lines>,
}

#[derive(Deserialize)]
struct Lines {
    #[serde(default)]
    executed_lines: Vec<Count>,
    #[serde(default)]
    missing_lines: Vec<Count>,
    /// Since 7.5; the key "" is the code outside functions.
    #[serde(default)]
    functions: BTreeMap<String, Region>,
}

#[derive(Deserialize)]
struct Region {
    #[serde(default)]
    executed_lines: Vec<Count>,
    #[serde(default)]
    missing_lines: Vec<Count>,
    /// Absent in older reports; the first line of the body stands in for it.
    start_line: Option<Count>,
}

pub(super) fn parse(text: &str) -> Result<CoverageReport, RuntimeEvidenceError> {
    let parsed: Report =
        serde_json::from_str(text).map_err(|error| malformed_json("coverage.py JSON", &error))?;
    let mut report = CoverageReport::new(CoverageFormat::CoveragePy);
    let files = parsed.files.into_iter().map(|(path, file)| {
        let mut lines = BTreeMap::new();
        for line in file.executed_lines {
            lines.insert(line.as_line(), 1);
        }
        for line in file.missing_lines {
            add_line(&mut lines, line.as_line(), 0);
        }
        lines.remove(&0);
        let functions = file
            .functions
            .iter()
            .filter_map(|(name, region)| function(name, region))
            .collect();
        FileExecution {
            path,
            lines,
            functions,
        }
    });
    report.add_files(files.collect());
    Ok(report)
}

/// `None` for module code and for functions without a line that can run.
fn function(name: &str, region: &Region) -> Option<FunctionExecution> {
    let body = region
        .executed_lines
        .iter()
        .chain(&region.missing_lines)
        .map(|line| line.as_line())
        .min()?;
    let name = name.rsplit('.').next().filter(|name| !name.is_empty())?;
    Some(FunctionExecution {
        name: name.to_owned(),
        line: region.start_line.map_or(body, Count::as_line),
        count: u64::from(!region.executed_lines.is_empty()),
    })
}
