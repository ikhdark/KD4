use std::borrow::Cow;
use std::cell::RefCell;
use std::ops::Range;
use std::path::PathBuf;

use tree_sitter::Node;
use tree_sitter::Parser;
use tree_sitter::Tree;
use tree_sitter::TreeCursor;
use tree_sitter_bash::LANGUAGE as BASH;

use crate::shell_detect::ShellType;
use crate::shell_detect::detect_shell_type;

thread_local! {
    static BASH_PARSER: RefCell<Parser> = RefCell::new(new_bash_parser());
}


fn new_bash_parser() -> Parser {
    let lang = BASH.into();
    let mut parser = Parser::new();
    #[expect(clippy::expect_used)]
    parser.set_language(&lang).expect("load bash grammar");
    parser
}

/// Parse the provided bash source using tree-sitter-bash, returning a Tree on
/// success or None if parsing failed.
pub fn try_parse_shell(shell_lc_arg: &str) -> Option<Tree> {
    BASH_PARSER.with(|parser| parser.borrow_mut().parse(shell_lc_arg, /*old_tree*/ None))
}

/// Parse a script which may contain multiple simple commands joined only by
/// the safe logical/pipe/sequencing operators: `&&`, `||`, `;`, `|`.
///
/// Returns `Some(Vec<command_words>)` if every command is a plain word‑only
/// command and the parse tree does not contain disallowed constructs
/// (parentheses, redirections, substitutions, control flow, etc.). Otherwise
/// returns `None`.
pub fn try_parse_word_only_commands_sequence(tree: &Tree, src: &str) -> Option<Vec<Vec<String>>> {
    parse_word_only_commands(tree, src, /*operators*/ None)
}

pub(crate) fn try_parse_word_only_commands_with_operators(
    tree: &Tree,
    src: &str,
) -> Option<(Vec<Vec<String>>, Vec<String>)> {
    let mut operators = Vec::new();
    let commands = parse_word_only_commands(tree, src, Some(&mut operators))?;
    Some((commands, operators))
}

fn parse_word_only_commands(
    tree: &Tree,
    src: &str,
    operators: Option<&mut Vec<String>>,
) -> Option<Vec<Vec<String>>> {
    if tree.root_node().has_error() {
        return None;
    }

    // List of allowed (named) node kinds for a "word only commands sequence".
    // If we encounter a named node that is not in this list we reject.
    const ALLOWED_KINDS: &[&str] = &[
        // top level containers
        "program",
        "list",
        "pipeline",
        // commands & words
        "command",
        "command_name",
        "word",
        "string",
        "string_content",
        "raw_string",
        "number",
        "concatenation",
    ];
    // Allow only safe punctuation / operator tokens; anything else causes reject.
    const ALLOWED_PUNCT_TOKENS: &[&str] = &["&&", "||", ";", "|", "\"", "'"];

    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut command_nodes = Vec::new();
    loop {
        let node = cursor.node();
        let kind = node.kind();
        if node.is_named() {
            if !ALLOWED_KINDS.contains(&kind) {
                return None;
            }
            if kind == "command" {
                command_nodes.push(node);
            }
        } else {
            // Reject any punctuation / operator tokens that are not explicitly allowed.
            if kind.chars().any(|c| "&;|".contains(c)) && !ALLOWED_PUNCT_TOKENS.contains(&kind) {
                return None;
            }
            if !(ALLOWED_PUNCT_TOKENS.contains(&kind) || kind.trim().is_empty()) {
                // If it's a quote token or operator it's allowed above; we also allow whitespace tokens.
                // Any other punctuation like parentheses, braces, redirects, backticks, etc are rejected.
                return None;
            }
        }
        if !advance_preorder(&mut cursor) {
            break;
        }
    }

    let mut operators = operators;
    if let Some(operators) = operators.as_deref_mut() {
        operators.reserve(command_nodes.len().saturating_sub(1));
    }
    for nodes in command_nodes.windows(2) {
        let gap = src.get(nodes[0].end_byte()..nodes[1].start_byte())?;
        if let Some(operators) = operators.as_deref_mut() {
            let gap = gap.trim();
            operators.push(if gap.is_empty() { ";" } else { gap }.to_owned());
        }
    }
    command_nodes
        .into_iter()
        .map(|node| parse_plain_command_from_node(node, src))
        .collect()
}

// The tree cursor visits children in source order, including unnamed nodes.
fn advance_preorder(cursor: &mut TreeCursor<'_>) -> bool {
    if cursor.goto_first_child() {
        return true;
    }
    loop {
        if cursor.goto_next_sibling() {
            return true;
        }
        if !cursor.goto_parent() {
            return false;
        }
    }
}

/// Parses a shell script consisting only of plain commands joined by safe operators.
pub fn parse_shell_script_into_commands(script: &str) -> Option<Vec<Vec<String>>> {
    let tree = try_parse_shell(script)?;
    try_parse_word_only_commands_sequence(&tree, script)
}

/// Possible literal command prefixes in opaque source, for conservative
/// admission only. AST command ownership excludes comments and quoted examples,
/// but does not prove execution count, argv completeness or exit authority.
pub fn possible_command_argvs(script: &str) -> Vec<Vec<String>> {
    let Some(tree) = try_parse_shell(script) else {
        return Vec::new();
    };
    possible_command_argvs_from_tree(&tree, script)
}

pub(crate) fn possible_command_argvs_from_tree(tree: &Tree, script: &str) -> Vec<Vec<String>> {
    struct CommandSource<'tree> {
        node: Node<'tree>,
        nested: Vec<Range<usize>>,
    }

    // Attribute each nested command to its nearest enclosing command. The
    // stack walks right to left, preserving the order of opaque candidates.
    let mut stack = vec![(tree.root_node(), None::<usize>)];
    let mut sources: Vec<CommandSource<'_>> = Vec::new();
    while let Some((node, mut owner)) = stack.pop() {
        if node.kind() == "command" {
            if let Some(owner) = owner {
                sources[owner].nested.push(node.byte_range());
            }
            owner = Some(sources.len());
            sources.push(CommandSource {
                node,
                nested: Vec::new(),
            });
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor).map(|child| (child, owner)));
    }

    sources
        .into_iter()
        .filter_map(|CommandSource { node, nested }| {
            if nested.is_empty()
                && let Some(argv) = parse_plain_command_from_node(node, script)
            {
                return Some(argv);
            }
            let source = opaque_command_source(script, node.byte_range(), &nested)?;
            let mut argv = shlex::split(&source)?;
            let assignments = argv
                .iter()
                .take_while(|arg| {
                    arg.split_once('=').is_some_and(|(name, _)| {
                        !name.is_empty()
                            && name
                                .chars()
                                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    })
                })
                .count();
            argv.drain(..assignments);
            Some(argv)
        })
        .collect()
}

fn opaque_command_source<'a>(
    script: &'a str,
    command: Range<usize>,
    nested: &[Range<usize>],
) -> Option<Cow<'a, str>> {
    if nested.is_empty() {
        return script.get(command).map(Cow::Borrowed);
    }

    // Do not lex/copy descendant command text again as an ancestor argument.
    // Keep outer text (including trailing flags), and mask each descendant
    // with a nonliteral marker instead of joining the surrounding characters.
    let mut source = String::new();
    let mut start = command.start;
    for range in nested.iter().rev() {
        source.push_str(script.get(start..range.start)?);
        source.push('$');
        start = range.end;
    }
    source.push_str(script.get(start..command.end)?);
    Some(Cow::Owned(source))
}

pub fn extract_bash_command(command: &[String]) -> Option<(&str, &str)> {
    let [shell, flag, script] = command else {
        return None;
    };
    if !matches!(flag.as_str(), "-lc" | "-c")
        || !matches!(
            detect_shell_type(PathBuf::from(shell)),
            Some(ShellType::Zsh) | Some(ShellType::Bash) | Some(ShellType::Sh)
        )
    {
        return None;
    }
    Some((shell, script))
}

/// Returns the sequence of plain commands within a `bash -lc "..."` or
/// `zsh -lc "..."` invocation when the script only contains word-only commands
/// joined by safe operators.
pub fn parse_shell_lc_plain_commands(command: &[String]) -> Option<Vec<Vec<String>>> {
    let (_, script) = extract_bash_command(command)?;
    parse_shell_script_into_commands(script)
}

/// Returns the parsed argv for a single shell command in a here-doc style
/// script (`<<`), as long as the script contains exactly one command node.
pub fn parse_shell_lc_single_command_prefix(command: &[String]) -> Option<Vec<String>> {
    let (_, script) = extract_bash_command(command)?;
    let tree = try_parse_shell(script)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut cursor = root.walk();
    let mut statements = root
        .named_children(&mut cursor)
        .filter(|node| node.kind() != "comment");
    let statement = statements.next()?;
    if statements.next().is_some() {
        return None;
    }
    if !matches!(statement.kind(), "command" | "redirected_statement") {
        return None;
    }
    if statement.kind() == "redirected_statement" {
        let mut cursor = statement.walk();
        if statement
            .named_children(&mut cursor)
            .any(|node| !matches!(node.kind(), "command" | "heredoc_redirect" | "comment"))
        {
            return None;
        }
    }
    let command_node = find_single_quoted_heredoc_command(root, script)?;
    parse_heredoc_command_words(command_node, script)
}

fn parse_plain_command_from_node(cmd: tree_sitter::Node, src: &str) -> Option<Vec<String>> {
    if cmd.kind() != "command" {
        return None;
    }
    let mut words = Vec::new();
    let mut cursor = cmd.walk();
    for child in cmd.named_children(&mut cursor) {
        match child.kind() {
            "command_name" => {
                let word_node = child.named_child(0)?;
                if word_node.kind() != "word" {
                    return None;
                }
                words.push(parse_literal_word(word_node, src)?);
            }
            "word" | "number" => {
                words.push(parse_literal_word(child, src)?);
            }
            "string" => {
                let parsed = parse_double_quoted_string(child, src)?;
                words.push(parsed);
            }
            "raw_string" => {
                let parsed = parse_raw_string(child, src)?;
                words.push(parsed);
            }
            "concatenation" => {
                // Handle concatenated arguments like -g"*.py"
                let mut concatenated = String::new();
                let mut concat_cursor = child.walk();
                for part in child.named_children(&mut concat_cursor) {
                    match part.kind() {
                        "word" | "number" => {
                            concatenated.push_str(&parse_literal_word(part, src)?);
                        }
                        "string" => {
                            let parsed = parse_double_quoted_string(part, src)?;
                            concatenated.push_str(&parsed);
                        }
                        "raw_string" => {
                            let parsed = parse_raw_string(part, src)?;
                            concatenated.push_str(&parsed);
                        }
                        _ => return None,
                    }
                }
                if concatenated.is_empty() {
                    return None;
                }
                words.push(concatenated);
            }
            _ => return None,
        }
    }
    Some(words)
}

fn parse_heredoc_command_words(cmd: Node<'_>, src: &str) -> Option<Vec<String>> {
    if cmd.kind() != "command" {
        return None;
    }

    let mut words = Vec::new();
    let mut cursor = cmd.walk();
    for child in cmd.named_children(&mut cursor) {
        match child.kind() {
            "command_name" => {
                let word_node = child.named_child(0)?;
                if !matches!(word_node.kind(), "word" | "number")
                    || !is_literal_word_or_number(word_node)
                {
                    return None;
                }
                words.push(parse_literal_word(word_node, src)?);
            }
            "word" | "number" => {
                if !is_literal_word_or_number(child) {
                    return None;
                }
                words.push(parse_literal_word(child, src)?);
            }
            // Allow heredoc constructs that attach stdin to a single command
            // without changing argv matching semantics for the executable
            // prefix. Other file redirects may write outside the sandbox and
            // must not be collapsed to the executable prefix for execpolicy.
            "comment" => {}
            kind if is_allowed_heredoc_attachment_kind(kind) => {}
            _ => return None,
        }
    }

    if words.is_empty() { None } else { Some(words) }
}

fn parse_literal_word(node: Node<'_>, src: &str) -> Option<String> {
    if !is_literal_word_or_number(node) {
        return None;
    }
    let text = node.utf8_text(src.as_bytes()).ok()?;
    // These unquoted forms need escape decoding or runtime expansion. Preserve
    // the outer shell invocation rather than claiming their source is exact argv.
    if text.starts_with('=') || text.contains(['\\', '*', '?', '[', ']', '{', '}', '~']) {
        return None;
    }
    Some(text.to_string())
}

fn is_literal_word_or_number(node: Node<'_>) -> bool {
    if !matches!(node.kind(), "word" | "number") {
        return false;
    }
    let mut cursor = node.walk();
    node.named_children(&mut cursor).next().is_none()
}

fn is_allowed_heredoc_attachment_kind(kind: &str) -> bool {
    matches!(
        kind,
        "heredoc_body"
            | "simple_heredoc_body"
            | "heredoc_redirect"
            | "herestring_redirect"
            | "redirected_statement"
    )
}

fn find_single_quoted_heredoc_command<'tree>(root: Node<'tree>, src: &str) -> Option<Node<'tree>> {
    let mut stack = vec![root];
    let mut command = None;
    let mut found_redirect = false;
    let mut found_delimiter = false;
    while let Some(node) = stack.pop() {
        match node.kind() {
            "command" => {
                if command.replace(node).is_some() {
                    return None;
                }
            }
            "file_redirect" | "herestring_redirect" => return None,
            "heredoc_redirect" => found_redirect = true,
            "heredoc_start" => {
                found_delimiter = true;
                let text = node.utf8_text(src.as_bytes()).ok()?;
                let text = text.trim();
                let delimiter = text
                    .strip_prefix("<<-")
                    .or_else(|| text.strip_prefix("<<"))
                    .unwrap_or(text)
                    .trim();
                let quoted = (delimiter.starts_with('\'') && delimiter.ends_with('\''))
                    || (delimiter.starts_with('"') && delimiter.ends_with('"'));
                if delimiter.len() < 2 || !quoted {
                    return None;
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    if found_redirect && found_delimiter {
        command
    } else {
        None
    }
}

fn parse_double_quoted_string(node: Node, src: &str) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }

    let mut cursor = node.walk();
    for part in node.named_children(&mut cursor) {
        if part.kind() != "string_content" {
            return None;
        }
    }
    let raw = node.utf8_text(src.as_bytes()).ok()?;
    let stripped = raw
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))?;
    // Bash gives backslashes semantic meaning inside double quotes. Until this
    // parser decodes every supported escape exactly, reject such strings so
    // authorization falls back to the exact outer shell argv.
    if stripped.contains('\\') {
        return None;
    }
    Some(stripped.to_string())
}

fn parse_raw_string(node: Node, src: &str) -> Option<String> {
    if node.kind() != "raw_string" {
        return None;
    }

    let raw_string = node.utf8_text(src.as_bytes()).ok()?;
    let stripped = raw_string
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''));
    stripped.map(str::to_owned)
}

