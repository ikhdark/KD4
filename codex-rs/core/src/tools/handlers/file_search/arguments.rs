//! Validate the read-only search request and construct fixed ripgrep arguments.
use serde::Deserialize;

use crate::FunctionCallError;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Arguments {
    pub(super) paths: Vec<String>,
    #[serde(default)]
    patterns: Vec<String>,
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
    pub(super) fn argv(&self) -> Result<Vec<String>, FunctionCallError> {
        let valid = |values: &[String]| {
            values
                .iter()
                .all(|value| !value.is_empty() && !value.contains('\0') && value.len() <= 32768)
        };
        if self.paths.is_empty()
            || !valid(&self.paths)
            || self.paths.iter().any(|p| p == "-")
            || !valid(&self.globs)
            || !valid(&self.patterns)
            || self.patterns.len() > 64
            || (!self.inventory && self.patterns.is_empty())
            || (self.inventory
                && (!self.patterns.is_empty() || self.json || self.max_count.is_some()))
            || (self.count_stats && (self.inventory || self.json))
            || (self.project_matches && (!self.json || self.max_count.is_some()))
            || (self.preview_matches && (!self.project_matches || self.patterns.len() != 1))
            || (self.ascii_case && !self.fixed)
            || self
                .max_count
                .is_some_and(|n| n == 0 || n > 1001 || !self.json)
            || (self.fixed && self.patterns.iter().any(|p| p.contains('\n')))
        {
            return Err(FunctionCallError::RespondToModel(
                "invalid bounded file-search arguments".into(),
            ));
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
