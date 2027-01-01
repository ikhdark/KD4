//! Validate the read-only search request and construct fixed ripgrep arguments.
use serde::Deserialize;

use crate::FunctionCallError;

const PATHS_RULE: &str = "paths needs at least one nonempty path, each at most 32768 bytes without NUL";
const STDIN_RULE: &str = "paths cannot be \"-\": there is no standard input";
const GLOBS_RULE: &str = "globs must be nonempty, each at most 32768 bytes without NUL";
const PATTERNS_RULE: &str = "patterns needs 1 to 64 nonempty entries unless inventory is true, each at most 32768 bytes without NUL";
const INVENTORY_RULE: &str = "inventory cannot combine with patterns, json or max_count";
const COUNT_STATS_RULE: &str = "count_stats cannot combine with inventory or json";
const PROJECTION_RULE: &str = "project_matches requires json and no max_count";
const PREVIEW_RULE: &str = "preview_matches requires project_matches and exactly one pattern";
const ASCII_CASE_RULE: &str = "ascii_case requires fixed";
const MAX_COUNT_RULE: &str = "max_count must be 1 to 1001 and requires json";
const FIXED_RULE: &str = "fixed patterns cannot contain a line feed";

fn invalid_arguments(broken: &[&str]) -> String {
    format!("invalid bounded file-search arguments, nothing was searched: {}", broken.join("; "))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Arguments {
    pub(super) paths: Vec<String>,
    #[serde(default)]
    pub(super) patterns: Vec<String>,
    #[serde(default)]
    globs: Vec<String>,
    #[serde(default)]
    fixed: bool,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    ascii_case: bool,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    no_ignore: bool,
    #[serde(default)]
    inventory: bool,
    #[serde(default)]
    json: bool,
    #[serde(default)]
    pub(super) project_matches: bool,
    #[serde(default)]
    pub(super) preview_matches: bool,
    #[serde(default)]
    count_stats: bool,
    max_count: Option<usize>,
}

impl Arguments {
    /// The same search, counting lines by file. `None` for a list of files.
    pub(super) fn count_argv(&self) -> Option<Vec<String>> {
        let argv = self.argv().ok().filter(|_| !self.inventory)?;
        Some(argv.into_iter().map(|arg| if arg == "--json" { "--count".to_owned() } else { arg }).collect())
    }

    pub(super) fn argv(&self) -> Result<Vec<String>, FunctionCallError> {
        let valid = |values: &[String]| {
            values
                .iter()
                .all(|value| !value.is_empty() && !value.contains('\0') && value.len() <= 32768)
        };
        let rules = [
            (self.paths.is_empty() || !valid(&self.paths), PATHS_RULE),
            (self.paths.iter().any(|p| p == "-"), STDIN_RULE),
            (!valid(&self.globs), GLOBS_RULE),
            (!valid(&self.patterns) || self.patterns.len() > 64
                || (!self.inventory && self.patterns.is_empty()), PATTERNS_RULE),
            (self.inventory
                && (!self.patterns.is_empty() || self.json || self.max_count.is_some()), INVENTORY_RULE),
            (self.count_stats && (self.inventory || self.json), COUNT_STATS_RULE),
            (self.project_matches && (!self.json || self.max_count.is_some()), PROJECTION_RULE),
            (self.preview_matches && (!self.project_matches || self.patterns.len() != 1), PREVIEW_RULE),
            (self.ascii_case && !self.fixed, ASCII_CASE_RULE),
            (self.max_count.is_some_and(|n| n == 0 || n > 1001 || !self.json), MAX_COUNT_RULE),
            (self.fixed && self.patterns.iter().any(|p| p.contains('\n')), FIXED_RULE),
        ];
        let broken = rules.into_iter().filter_map(|(broken, rule)| broken.then_some(rule)).collect::<Vec<_>>();
        if !broken.is_empty() {
            return Err(FunctionCallError::RespondToModel(invalid_arguments(&broken)));
        }
        let mut args = vec!["--no-config", "--null", "--path-separator", "/"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if self.inventory {
            args.push("--files".into());
        } else {
            args.extend(
                ["--text", "--color", "never", "--with-filename"]
                    .into_iter()
                    .map(str::to_owned),
            );
            args.push(
                if self.ignore_case {
                    "--ignore-case"
                } else {
                    "--case-sensitive"
                }
                .into(),
            );
            if self.ascii_case {
                args.push("--no-unicode".into());
            }
            if self.fixed {
                args.push("--fixed-strings".into());
            }
            args.push(if self.json { "--json" } else { "--count" }.into());
            if self.count_stats {
                args.push("--stats".into());
            }
            if let Some(count) = self.max_count {
                args.extend(["--max-count".into(), count.to_string()]);
            }
            for pattern in &self.patterns {
                args.extend(["--regexp".into(), pattern.clone()]);
            }
        }
        if self.hidden {
            args.push("--hidden".into());
        }
        if self.no_ignore {
            args.push("--no-ignore".into());
        }
        for glob in &self.globs {
            args.extend(["--glob".into(), glob.clone()]);
        }
        args.push("--".into());
        args.extend(self.paths.iter().cloned());
        Ok(args)
    }
}
