use std::collections::HashMap;
use std::time::Instant;

use super::has_extension;
use super::index_tree;
use super::parse_source;

/// Why a completion-time outline could not establish existing-test changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExistingTestAnalysisGap {
    SharedBudgetExhausted,
    SyntaxRecovery,
    UnsupportedOutline,
    OutlineUnavailable,
    AmbiguousPythonDefinitions,
}

impl ExistingTestAnalysisGap {
    pub fn label(self) -> &'static str {
        match self {
            Self::SharedBudgetExhausted => "shared_analysis_budget_exhausted",
            Self::SyntaxRecovery => "parser_recovery",
            Self::UnsupportedOutline => "unsupported_outline",
            Self::OutlineUnavailable => "outline_unavailable",
            Self::AmbiguousPythonDefinitions => "ambiguous_python_definitions",
        }
    }
}

/// Whether `after` removes or rewrites a test item of `before`: an item under
/// a test attribute or `#[cfg(test)]` (every item when `whole_file_is_test`),
/// compared by qualified name, occurrence count, exact text and enclosing
/// execution-policy headers. Non-declaration test-scope statements retain
/// fixtures/oracles without treating a new sibling test as an existing edit.
/// Duplicate Python bindings relevant to an existing test preclude an
/// unchanged result without resolving which definitions execute.
/// A gap is not evidence about whether a test was changed.
pub fn existing_tests_changed(
    path: &str,
    before: &str,
    after: Option<&str>,
    whole_file_is_test: bool,
    deadline: Instant,
) -> Result<bool, ExistingTestAnalysisGap> {
    use ExistingTestAnalysisGap::*;

    #[derive(Eq, Hash, PartialEq)]
    enum ExecutionHeader<'a> {
        Declaration(&'a str),
        Control {
            text: &'a str,
            preceding_clauses: Vec<&'a str>,
        },
    }

    // Test fingerprint (identity, text, enclosing headers) -> occurrence count.
    type TestOccurrences<'a> = HashMap<(String, Vec<&'a str>, Vec<ExecutionHeader<'a>>), usize>;

    #[derive(Default)]
    struct PythonDefinitions {
        count: usize,
        relevant_to_test: bool,
    }

    #[derive(Default)]
    struct TestEvidence<'a> {
        occurrences: TestOccurrences<'a>,
        python_definitions: HashMap<String, PythonDefinitions>,
    }

    fn tests<'a>(
        path: &str,
        source: &'a str,
        whole_file_is_test: bool,
        deadline: Instant,
    ) -> Result<TestEvidence<'a>, ExistingTestAnalysisGap> {
        struct Scope<'tree, 'source> {
            node: tree_sitter::Node<'tree>,
            end: usize,
            cursor: usize,
            name: String,
            header: &'source str,
            active: bool,
            statements: Vec<&'source str>,
            body: Option<tree_sitter::TreeCursor<'tree>>,
            brace_delimited: bool,
            python: bool,
        }
        impl<'tree, 'source> Scope<'tree, 'source> {
            fn set_body(&mut self, node: tree_sitter::Node<'tree>) {
                self.brace_delimited = node.kind() == "declaration_list";
                self.python = matches!(node.kind(), "module" | "block");
                let mut cursor = node.walk();
                self.body = (self.active && cursor.goto_first_child()).then_some(cursor);
            }

            fn collect(&mut self, source: &'source str, end: usize, deadline: Instant) -> Option<()> {
                let mut finished = false;
                if let Some(cursor) = &mut self.body {
                    loop {
                        if Instant::now() >= deadline {
                            return None;
                        }
                        let node = cursor.node();
                        if node.start_byte() >= end {
                            break;
                        }
                        if node.end_byte() > self.cursor {
                            let header_end = if self.python {
                                python_control_header_end(node, deadline).ok()?
                            } else {
                                None
                            };
                            if let Some(header_end) = header_end {
                                if node.start_byte() >= self.cursor && header_end <= end {
                                    self.statements.push(&source[node.start_byte()..header_end]);
                                }
                                if cursor.goto_first_child_for_byte(header_end.max(self.cursor)).is_some() {
                                    continue;
                                }
                            } else if self.python && node.kind() == "block" && cursor.goto_first_child() {
                                // A declaration insertion inside a suite must not
                                // change how its existing statements are grouped.
                                continue;
                            } else if node.start_byte() >= self.cursor && node.end_byte() <= end {
                                let scope_brace = self.brace_delimited && cursor.depth() == 1
                                    && matches!(node.kind(), "{" | "}");
                                if !scope_brace {
                                    self.statements.push(&source[node.byte_range()]);
                                }
                            } else if cursor.goto_first_child() {
                                // A non-declaration parent can straddle an indexed
                                // declaration. Keep its syntax outside that range only.
                                continue;
                            }
                        }
                        loop {
                            if cursor.goto_next_sibling() {
                                break;
                            }
                            cursor.goto_parent();
                            if cursor.depth() == 0 {
                                finished = true;
                                break;
                            }
                        }
                        if finished {
                            break;
                        }
                    }
                }
                if finished {
                    self.body = None;
                }
                self.cursor = end;
                Some(())
            }

            fn record(
                mut self,
                owners: &[Self],
                source: &'source str,
                deadline: Instant,
                tests: &mut TestOccurrences<'source>,
            ) -> Result<(), ExistingTestAnalysisGap> {
                self.collect(source, self.end, deadline).ok_or(SharedBudgetExhausted)?;
                if self.active && !self.statements.is_empty() {
                    let headers = if self.python {
                        python_execution_headers(Some(self.node), source, deadline)?
                    } else {
                        owners
                            .iter()
                            .chain(std::iter::once(&self))
                            .map(|owner| ExecutionHeader::Declaration(owner.header))
                            .collect()
                    };
                    *tests
                        .entry((format!("scope:{}", self.name), self.statements, headers))
                        .or_insert(0) += 1;
                }
                Ok(())
            }
        }
        // Control-flow statements with suites are structural ancestors, not
        // single fixture slices. Keep each header and its statement slices in
        // the same form even when a new declaration is inserted in a suite.
        fn python_control_header_end(
            node: tree_sitter::Node<'_>,
            deadline: Instant,
        ) -> Result<Option<usize>, ExistingTestAnalysisGap> {
            if !matches!(node.kind(),
                "if_statement" | "elif_clause" | "else_clause" | "for_statement" | "while_statement"
                    | "try_statement" | "except_clause" | "finally_clause" | "with_statement"
                    | "match_statement" | "case_clause"
            ) {
                return Ok(None);
            }
            let mut cursor = node.walk();
            let mut colon = None;
            for child in node.children(&mut cursor) {
                if Instant::now() >= deadline {
                    return Err(SharedBudgetExhausted);
                }
                if child.kind() == "block" {
                    return Ok(colon);
                }
                if child.kind() == ":" {
                    colon = Some(child.end_byte());
                }
            }
            Ok(None)
        }

        fn python_execution_headers<'source>(
            mut ancestor: Option<tree_sitter::Node<'_>>,
            source: &'source str,
            deadline: Instant,
        ) -> Result<Vec<ExecutionHeader<'source>>, ExistingTestAnalysisGap> {
            let control_text = |node: tree_sitter::Node<'_>| {
                let end = python_control_header_end(node, deadline)?.ok_or(OutlineUnavailable)?;
                source.get(node.start_byte()..end).ok_or(OutlineUnavailable)
            };
            let mut headers = Vec::new();
            while let Some(node) = ancestor {
                if Instant::now() >= deadline {
                    return Err(SharedBudgetExhausted);
                }
                ancestor = node.parent();
                match node.kind() {
                    "module" | "block" | "decorated_definition" => {}
                    "class_definition" | "function_definition" => {
                        let body = node.child_by_field_name("body").ok_or(OutlineUnavailable)?;
                        let start = ancestor
                            .filter(|parent| parent.kind() == "decorated_definition")
                            .map_or(node.start_byte(), |parent| parent.start_byte());
                        let text = source.get(start..body.start_byte()).ok_or(OutlineUnavailable)?;
                        headers.push(ExecutionHeader::Declaration(text));
                    }
                    kind => {
                        let text = control_text(node)?;
                        // An arm can also depend on earlier sibling clauses, but not
                        // on later independent additions. Walk forward: tree-sitter's
                        // previous-sibling lookup can rescan from the parent.
                        let mut preceding_clauses = Vec::new();
                        if let Some(parent) = ancestor {
                            let preceding_kind = match (kind, parent.kind()) {
                                ("elif_clause" | "else_clause", "if_statement") => Some("elif_clause"),
                                ("except_clause" | "else_clause" | "finally_clause", "try_statement") => {
                                    Some("except_clause")
                                }
                                ("case_clause", "block") => Some("case_clause"),
                                _ => None,
                            };
                            if let Some(preceding_kind) = preceding_kind {
                                let mut cursor = parent.walk();
                                let mut found = false;
                                for sibling in parent.named_children(&mut cursor) {
                                    if Instant::now() >= deadline {
                                        return Err(SharedBudgetExhausted);
                                    }
                                    if sibling == node {
                                        found = true;
                                        break;
                                    }
                                    if sibling.kind() == preceding_kind {
                                        preceding_clauses.push(control_text(sibling)?);
                                    }
                                }
                                if !found {
                                    return Err(OutlineUnavailable);
                                }
                            }
                        }
                        headers.push(ExecutionHeader::Control { text, preceding_clauses });
                    }
                }
            }
            headers.reverse();
            Ok(headers)
        }

        let python = has_extension(path, "py");
        if !has_extension(path, "rs") && !python {
            return Err(UnsupportedOutline);
        }
        let unavailable = || {
            if Instant::now() >= deadline {
                SharedBudgetExhausted
            } else {
                OutlineUnavailable
            }
        };
        let tree = parse_source(path, source, deadline).ok_or_else(unavailable)?;
        let mut items = Vec::new();
        let complete = index_tree(path, source, "", deadline, &tree, |item, node, body| {
            items.push((item, node, body));
        }).ok_or_else(unavailable)?;
        if !complete {
            return Err(SyntaxRecovery);
        }
        let mut evidence = TestEvidence::default();
        let mut root = Scope {
            node: tree.root_node(),
            end: source.len(),
            cursor: 0,
            name: String::new(),
            header: "",
            active: whole_file_is_test,
            statements: Vec::new(),
            body: None,
            brace_delimited: false,
            python: false,
        };
        root.set_body(tree.root_node());
        let mut owners = vec![root];
        for (item, node, body) in items {
            if Instant::now() >= deadline {
                return Err(SharedBudgetExhausted);
            }
            if item.syntax_error {
                return Err(SyntaxRecovery);
            }
            while owners.len() > 1 && owners.last().ok_or(OutlineUnavailable)?.end <= item.start {
                let owner = owners.pop().ok_or(OutlineUnavailable)?;
                owner.record(&owners, source, deadline, &mut evidence.occurrences)?;
            }
            let owner = owners.last_mut().ok_or(OutlineUnavailable)?;
            // A leaf is fingerprinted in full; do not separately traverse its
            // nested declarations or use their offsets as occurrence identity.
            if item.start < owner.cursor {
                continue;
            }
            owner.collect(source, item.start, deadline).ok_or(SharedBudgetExhausted)?;
            owner.cursor = item.end;
            let active = whole_file_is_test || item.in_test_context;
            if python {
                let definitions = evidence.python_definitions.entry(item.qualified_name.clone()).or_default();
                definitions.count += 1;
                if active {
                    definitions.relevant_to_test = true;
                    // Redefining a class also shadows its tests, even when the
                    // other class declaration defines no tests of its own.
                    for scope in owners.iter().skip(1) {
                        if Instant::now() >= deadline {
                            return Err(SharedBudgetExhausted);
                        }
                        evidence
                            .python_definitions
                            .get_mut(&scope.name)
                            .ok_or(OutlineUnavailable)?
                            .relevant_to_test = true;
                    }
                }
            }
            if let Some(body) = body
                && matches!(item.kind, "mod" | "impl" | "trait" | "class" | "extern")
            {
                let mut scope = Scope {
                    node,
                    end: item.end,
                    cursor: item.header_end,
                    name: item.qualified_name,
                    header: &source[item.start..item.header_end],
                    active,
                    statements: Vec::new(),
                    body: None,
                    brace_delimited: false,
                    python: false,
                };
                scope.set_body(body);
                owners.push(scope);
            } else if active {
                let headers = if python {
                    python_execution_headers(node.parent(), source, deadline)?
                } else {
                    owners.iter().map(|owner| ExecutionHeader::Declaration(owner.header)).collect()
                };
                *evidence
                    .occurrences
                    .entry((format!("item:{}", item.qualified_name), vec![&source[item.start..item.end]], headers))
                    .or_insert(0) += 1;
            }
        }
        while let Some(owner) = owners.pop() {
            owner.record(&owners, source, deadline, &mut evidence.occurrences)?;
        }
        Ok(evidence)
    }
    if after == Some(before) {
        return Ok(false);
    }
    let before = tests(path, before, whole_file_is_test, deadline)?;
    if before.occurrences.is_empty() {
        return Ok(false);
    }
    let after = match after {
        Some(after) => tests(path, after, whole_file_is_test, deadline)?,
        None => return Ok(true),
    };
    for (fingerprint, count) in &before.occurrences {
        if Instant::now() >= deadline {
            return Err(SharedBudgetExhausted);
        }
        if after.occurrences.get(fingerprint).copied().unwrap_or(0) < *count {
            return Ok(true);
        }
    }
    // Equal counts are not evidence of preservation when execution order
    // selects which same-name definition is visible. Names unrelated to
    // existing tests (including new independent tests) do not affect this.
    for (name, definitions) in &before.python_definitions {
        if Instant::now() >= deadline {
            return Err(SharedBudgetExhausted);
        }
        if definitions.relevant_to_test
            && (definitions.count > 1
                || after.python_definitions.get(name).is_some_and(|next| next.count > 1))
        {
            return Err(AmbiguousPythonDefinitions);
        }
    }
    Ok(false)
}
