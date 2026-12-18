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
    count_stats: bool,
    max_count: Option<usize>,
}

impl Arguments {
    // Explicit rg operands bypass traversal filters. Apply ordered filters to
    // the leased manifest first; never fall back to walking "." on an empty set.
    fn fixture_files(
        &self,
        fixture: &codex_sandboxing::RetrievalFixture,
    ) -> Result<Vec<String>, FunctionCallError> {
        let invalid = || FunctionCallError::RespondToModel(
            "fixture search requires approved paths and simple literal, * or **/ globs".into(),
        );
        if self.globs.len() > 64 || self.paths.len() > 64 {
            return Err(invalid());
        }
        let scopes = self.paths.iter()
            .map(|path| fixture.scope(path).ok_or_else(invalid))
            .collect::<Result<Vec<_>, _>>()?;
        let mut filters = Vec::new();
        for raw in &self.globs {
            let glob = raw.strip_prefix('!').unwrap_or(raw);
            let include = !raw.starts_with('!');
            let basename = !glob.contains('/');
            let glob = glob.strip_prefix('/').unwrap_or(glob);
            if glob.len() > 512 || glob.contains(['\\', '[', ']', '{', '}', '?', '!']) {
                return Err(invalid());
            }
            let mut expression = String::from(r"\A");
            if basename {
                expression.push_str("(?:[^/]+/)*");
            }
            let mut parts = glob.split('/').peekable();
            while let Some(part) = parts.next() {
                if part == "**" {
                    expression.push_str(if parts.peek().is_some() { "(?:[^/]+/)*" } else { ".+" });
                    continue;
                }
                if matches!(part, "" | "." | "..") || part.contains("**") {
                    return Err(invalid());
                }
                expression.push_str(&regex::escape(part).replace(r"\*", "[^/]*"));
                if parts.peek().is_some() {
                    expression.push('/');
                }
            }
            expression.push_str(r"\z");
            filters.push((include, regex::Regex::new(&expression).map_err(|_| invalid())?));
        }
        let default_include = !filters.iter().any(|(include, _)| *include);
        let mut files = Vec::new();
        for path in fixture.files().keys() {
            if !scopes.iter().any(|scope| {
                scope.is_empty() || path == scope
                    || path.strip_prefix(scope.as_str()).is_some_and(|rest| rest.starts_with('/'))
            }) || (!self.hidden && path.split('/').any(|part| part.starts_with('.'))) {
                continue;
            }
            let decision = |candidate: &str| {
                filters.iter().rev()
                    .find_map(|(include, pattern)| pattern.is_match(candidate).then_some(*include))
            };
            // An explicitly excluded directory prunes its children; an unmatched
            // directory can still contain files selected by a positive glob.
            if path.match_indices('/').any(|(end, _)| decision(&path[..end]) == Some(false)) {
                continue;
            }
            if decision(path).unwrap_or(default_include) {
                if path == "-" {
                    return Err(invalid());
                }
                files.push(path.clone());
            }
        }
        Ok(files)
    }

    pub(super) fn argv(
        &self,
        fixture: Option<&codex_sandboxing::RetrievalFixture>,
    ) -> Result<Vec<String>, FunctionCallError> {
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
                if fixture.is_some() {
                    args.push(format!("--regexp={pattern}"));
                } else {
                    args.extend(["--regexp".into(), pattern.clone()]);
                }
            }
        }
        if let Some(fixture) = fixture {
            let files = self.fixture_files(fixture)?;
            if files.is_empty() {
                // An empty manifest selection is not permission to run rg without paths.
                return Ok(Vec::new());
            }
            args.extend(["--no-ignore", "--no-ignore-parent", "--no-ignore-global", "--"]
                .into_iter().map(str::to_owned));
            args.extend(files);
            return Ok(args);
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
