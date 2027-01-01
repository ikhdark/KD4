use std::borrow::Cow;
use std::cell::RefCell;
use std::ops::Range;

use crate::script_commands::Leaves;
use crate::script_commands::ScriptCommands;
use crate::script_commands::Statement;
use tree_sitter::Node;
use tree_sitter::Parser;
use tree_sitter::Tree;
use tree_sitter::TreeCursor;
use tree_sitter_bash::LANGUAGE as BASH;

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

/// The commands that a script names.
pub(crate) fn script_commands(script: &str) -> Option<ScriptCommands> {
    let tree = try_parse_shell(script)?;
    let Some((commands, operators)) = try_parse_word_only_commands_with_operators(&tree, script) else {
        return Some(ScriptCommands::one_statement(possible_command_argvs_from_tree(&tree, script)));
    };
    let ends = operators.iter().enumerate().filter(|(_, operator)| *operator == ";").map(|(at, _)| at + 1);
    let statements = ends
        .chain(std::iter::once(commands.len()))
        .map(|commands| Statement { commands, leaves: Leaves::No, keeps_exit: false })
        .collect();
    Some(ScriptCommands { commands, statements, last_pipeline: Default::default() })
}

fn possible_command_argvs_from_tree(tree: &Tree, script: &str) -> Vec<Vec<String>> {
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
    let basename = shell.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let name = basename.strip_suffix(".exe").unwrap_or(&basename);
    if !matches!(flag.as_str(), "-lc" | "-c") || !matches!(name, "bash" | "zsh" | "sh") {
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

