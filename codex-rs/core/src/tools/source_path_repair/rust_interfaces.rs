//! Bounded lexical comparison of explicitly written Rust item surfaces.
//!
//! This does not resolve imports, types, visibility, cfg selection or macro
//! expansion. Alternate declarations at one lexical identity are compared as
//! multisets, not paired or interpreted as a particular build's active items.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::time::Duration;
use std::time::Instant;

use tree_sitter::Node;
use tree_sitter::ParseOptions;
use tree_sitter::ParseState;
use tree_sitter::Parser;

const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const MAX_NODES: usize = 100_000;
const MAX_DEPTH: usize = 64;
const MAX_SIGNATURE_BYTES: usize = 32 * 1024;
const MAX_SURFACE_BYTES: usize = 4 * 1024 * 1024;
const MAX_IDENTITY_BYTES: usize = 4 * 1024;
const MAX_CHANGES: usize = 256;
const TIME_BUDGET: Duration = Duration::from_millis(250);

type Scan<T> = Result<T, &'static str>;
type Key = Vec<(&'static str, String)>;

pub(super) struct Change {
    pub identity: String,
    pub name: Option<String>,
    /// No declaration with this qualified lexical identity remains. This is
    /// not a claim about the same spelling elsewhere or about name binding.
    pub removed: bool,
    pub macro_hint: Option<String>,
}

pub(super) fn changed(old: &str, new: &str, operation_deadline: Instant) -> Scan<Vec<Change>> {
    compare(old, new, operation_deadline, false)
}

/// Composition also compares imports: restoring the same signature spelling
/// with a different binding context is not positive restoration evidence.
pub(super) fn restored(old: &str, new: &str, operation_deadline: Instant) -> bool {
    compare(old, new, operation_deadline, true).is_ok_and(|changes| changes.is_empty())
}

fn compare(
    old: &str,
    new: &str,
    operation_deadline: Instant,
    restore: bool,
) -> Scan<Vec<Change>> {
    if old == new {
        return Ok(Vec::new());
    }
    if old.len() > MAX_SOURCE_BYTES || new.len() > MAX_SOURCE_BYTES {
        return Err("Rust declaration source byte budget exceeded");
    }
    let mut budget = Budget {
        deadline: operation_deadline.min(Instant::now() + TIME_BUDGET),
        nodes: 0,
        bytes: 0,
        track_imports: restore,
    };
    let before = collect(old, &mut budget, false)?;
    let after = collect(new, &mut budget, !before.members.fields.is_empty())?;
    if restore && before.items.keys().ne(after.items.keys()) {
        return Err("the Rust declaration set changed");
    }
    if before.opaque != after.opaque {
        return Err("opaque Rust declaration syntax changed; generated items were not compared");
    }
    let mut affected = BTreeSet::new();
    for (index, (key, variants)) in before.items.iter().enumerate() {
        budget.poll(index)?;
        if after.items.get(key) != Some(variants) {
            insert_change(&mut affected, key)?;
        }
    }
    // A new member can change an existing trait's requirements even though
    // none of its previous members changed. Other wholly new items do not
    // invalidate old declarations.
    for (index, key) in after.items.keys().enumerate() {
        budget.poll(index)?;
        if !before.items.contains_key(key)
            && let Some((_, owner)) = key.split_last()
            && owner.last().is_some_and(|(kind, _)| *kind == "trait")
            && let Some((trait_key, _)) = before.items.get_key_value(owner)
        {
            insert_change(&mut affected, trait_key)?;
        }
    }
    let mut changes = Vec::with_capacity(affected.len());
    for key in affected {
        // Each hint can scan all indexed macro inputs for this scope.
        budget.check_time()?;
        changes.push(Change {
            identity: key
                .iter()
                .map(|(kind, text)| format!("{kind} {text}"))
                .collect::<Vec<_>>()
                .join("::"),
            name: key.last().and_then(|(kind, name)| {
                (!matches!(*kind, "impl" | "extern")).then(|| name.clone())
            }),
            removed: !after.items.contains_key(key),
            macro_hint: removed_field_hint(key, &before, &after),
        });
    }
    budget.check_time()?;
    Ok(changes)
}

fn insert_change<'a>(affected: &mut BTreeSet<&'a Key>, key: &'a Key) -> Scan<()> {
    affected.insert(key);
    if affected.len() > MAX_CHANGES {
        return Err("Rust declaration change output budget exceeded");
    }
    Ok(())
}

struct Budget {
    deadline: Instant,
    nodes: usize,
    bytes: usize,
    track_imports: bool,
}

impl Budget {
    fn check_time(&self) -> Scan<()> {
        if Instant::now() >= self.deadline {
            return Err("Rust declaration time budget exceeded");
        }
        Ok(())
    }

    fn visit(&mut self, depth: usize) -> Scan<()> {
        self.nodes += 1;
        if depth > MAX_DEPTH {
            return Err("Rust declaration depth budget exceeded");
        }
        if self.nodes > MAX_NODES {
            return Err("Rust declaration node budget exceeded");
        }
        self.poll(self.nodes)
    }

    fn poll(&self, index: usize) -> Scan<()> {
        if index.is_multiple_of(256) {
            self.check_time()?;
        }
        Ok(())
    }

    fn record(&mut self, key: &Key, signature: &str) -> Scan<()> {
        let identity_bytes = key
            .iter()
            .map(|(kind, name)| kind.len() + name.len() + 3)
            .sum::<usize>();
        if identity_bytes > MAX_IDENTITY_BYTES {
            return Err("Rust declaration identity byte budget exceeded");
        }
        self.bytes += identity_bytes + signature.len();
        if self.bytes > MAX_SURFACE_BYTES {
            return Err("Rust declaration surface byte budget exceeded");
        }
        Ok(())
    }
}

// A removed field may still be read by generated code. Limit the member-impact
// hint to same-scope item macros with a record-like list and a surviving peer
// from the same struct. Identifiers in comments, strings and nested token trees
// are not keys. This never proves expansion or creates a repair obligation.
#[derive(Default)]
struct MemberIndex<'a> {
    fields: BTreeMap<Key, BTreeSet<&'a str>>,
    inputs: BTreeMap<Key, Vec<MacroInput<'a>>>,
}

struct MacroInput<'a> {
    name: &'a str,
    keys: BTreeMap<&'a str, usize>,
}

fn identifier<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    let name = source.get(node.byte_range())?;
    Some(name.strip_prefix("r#").unwrap_or(name))
}

impl<'a> MemberIndex<'a> {
    fn record_fields(&mut self, key: &Key, body: Node<'_>, source: &'a str) {
        if body.kind() != "field_declaration_list" || body.named_child_count() > 512 {
            return;
        }
        let mut cursor = body.walk();
        let names = body
            .named_children(&mut cursor)
            .filter(|child| child.kind() == "field_declaration")
            .filter_map(|field| identifier(field.child_by_field_name("name")?, source))
            .collect();
        self.fields.insert(key.clone(), names);
    }

    fn record_input(&mut self, key: &Key, node: Node<'_>, source: &'a str) {
        if self.inputs.get(key).is_some_and(|items| items.len() >= 32) {
            return;
        }
        let Some(path) = node.child_by_field_name("macro") else {
            return;
        };
        let Some(name) = source
            .get(path.byte_range())
            .filter(|s| s.len() <= 120 && !s.contains(char::is_whitespace))
        else {
            return;
        };
        let mut cursor = node.walk();
        let Some(input) = node
            .named_children(&mut cursor)
            .find(|n| n.kind() == "token_tree")
        else {
            return;
        };
        if input.child_count() > 1024 {
            return;
        }
        let mut cursor = input.walk();
        let mut tokens = input
            .children(&mut cursor)
            .filter(|n| !n.is_extra())
            .peekable();
        let mut start = false;
        let mut keys = BTreeMap::new();
        while let Some(token) = tokens.next() {
            if start
                && token.kind() == "identifier"
                && tokens.peek().is_some_and(|next| next.kind() == ":")
                && let Some(field) = identifier(token, source)
            {
                keys.entry(field).or_insert(token.start_position().row + 1);
            }
            start = matches!(token.kind(), "{" | "(" | "[" | ",");
        }
        if keys.len() >= 2 {
            self.inputs
                .entry(key.clone())
                .or_default()
                .push(MacroInput { name, keys });
        }
    }
}

fn removed_field_hint(key: &Key, before: &Surface<'_>, after: &Surface<'_>) -> Option<String> {
    let (_, scope) = key.split_last()?;
    let inputs = after.members.inputs.get(scope)?;
    let old = before.members.fields.get(key)?;
    let current = after.members.fields.get(key)?;
    if before.items.get(key)?.len() != 1 || after.items.get(key)?.len() != 1 {
        return None;
    }
    if old.is_subset(current) {
        return None;
    }
    for input in inputs {
        if !input
            .keys
            .keys()
            .any(|k| old.contains(k) && current.contains(k))
        {
            continue;
        }
        for (field, line) in &input.keys {
            if field.len() <= 120 && old.contains(field) && !current.contains(field) {
                return Some(format!(
                    "; removed field `{field}` still occurs in {}! input at post-edit line {line}; check generated uses (lexical match only)",
                    input.name
                ));
            }
        }
    }
    None
}

#[derive(Default)]
struct Surface<'a> {
    members: MemberIndex<'a>,
    index_inputs: bool,
    items: BTreeMap<Key, Vec<String>>,
    opaque: BTreeMap<Key, Vec<String>>,
}

fn collect<'a>(source: &'a str, budget: &mut Budget, index_inputs: bool) -> Scan<Surface<'a>> {
    budget.check_time()?;
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|_| "Rust declaration parser language unavailable")?;
    let mut cancel = |_: &ParseState| {
        if Instant::now() >= budget.deadline {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let tree = parser
        .parse_with_options(
            &mut |offset, _| &source.as_bytes()[offset..],
            None,
            Some(ParseOptions::new().progress_callback(&mut cancel)),
        )
        .ok_or("Rust declaration parse did not complete within budget")?;
    budget.check_time()?;
    let root = tree.root_node();
    if root.has_error() {
        return Err("Rust declaration syntax contains parse errors or unsupported syntax");
    }
    let mut surface = Surface {
        index_inputs,
        ..Surface::default()
    };
    scope(root, source, &mut Vec::new(), &mut surface, budget, 0)?;
    for (index, signatures) in surface.items.values_mut().enumerate() {
        budget.poll(index)?;
        signatures.sort_unstable();
    }
    budget.check_time()?;
    Ok(surface)
}

fn scope<'a>(
    node: Node<'_>,
    source: &'a str,
    key: &mut Key,
    surface: &mut Surface<'a>,
    budget: &mut Budget,
    depth: usize,
) -> Scan<()> {
    budget.visit(depth)?;
    let mut attributes = String::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        budget.visit(depth + 1)?;
        match child.kind() {
            "line_comment" | "block_comment" | "shebang" | "empty_statement" => continue,
            "attribute_item" => {
                tokens(child, source, &mut attributes, budget, depth + 1)?;
                continue;
            }
            // Plain imports are not definitions and import resolution is out of
            // scope. An attributed import can be procedural-macro input.
            "use_declaration" | "extern_crate_declaration"
                if attributes.is_empty() && !budget.track_imports =>
            {
                continue;
            }
            _ => {}
        }
        let mut signature = std::mem::take(&mut attributes);
        if let Some(kind) = item_kind(child.kind()) {
            let label = item_label(kind, child, source, budget, depth + 1)?;
            key.push((kind, label));
            let body = child.child_by_field_name("body");
            let owner = matches!(kind, "mod" | "trait" | "impl" | "extern");
            item_tokens(child, owner, source, &mut signature, budget, depth + 1)?;
            budget.record(key, &signature)?;
            surface.items.entry(key.clone()).or_default().push(signature);
            if !budget.track_imports && kind == "struct" && let Some(body) = body {
                surface.members.record_fields(key, body, source);
            }
            if owner && let Some(body) = body {
                scope(body, source, key, surface, budget, depth + 1)?;
            }
            key.pop();
        } else {
            // Macro rules, item macro invocations, inner attributes and any
            // other unsupported item form can affect the declaration surface.
            tokens(child, source, &mut signature, budget, depth + 1)?;
            if !signature.is_empty() {
                budget.record(key, &signature)?;
                surface.opaque.entry(key.clone()).or_default().push(signature);
                if surface.index_inputs && child.kind() == "macro_invocation" {
                    surface.members.record_input(key, child, source);
                }
            }
        }
    }
    if !attributes.is_empty() {
        return Err("Rust declaration has an unattached item attribute");
    }
    Ok(())
}

fn item_kind(grammar_kind: &str) -> Option<&'static str> {
    Some(match grammar_kind {
        "function_item" | "function_signature_item" => "fn",
        "const_item" => "const",
        "static_item" => "static",
        "associated_type" | "type_item" => "type",
        "struct_item" => "struct",
        "union_item" => "union",
        "enum_item" => "enum",
        "trait_item" => "trait",
        "impl_item" => "impl",
        "mod_item" => "mod",
        "foreign_mod_item" => "extern",
        _ => return None,
    })
}

fn item_label(
    kind: &str,
    node: Node<'_>,
    source: &str,
    budget: &mut Budget,
    depth: usize,
) -> Scan<String> {
    let mut label = String::new();
    let mut cursor = node.walk();
    match kind {
        "impl" => {
            if let Some(trait_type) = node.child_by_field_name("trait") {
                if node.children(&mut cursor).any(|child| child.kind() == "!") {
                    token("!", &mut label)?;
                }
                tokens(trait_type, source, &mut label, budget, depth + 1)?;
                token("for", &mut label)?;
            }
            let target = node
                .child_by_field_name("type")
                .ok_or("Rust impl target syntax unavailable")?;
            tokens(target, source, &mut label, budget, depth + 1)?;
        }
        "extern" => {
            let modifier = node
                .named_children(&mut cursor)
                .find(|child| child.kind() == "extern_modifier")
                .ok_or("Rust extern ABI syntax unavailable")?;
            // The modifier's leading extern keyword is already in the kind.
            let mut abi_cursor = modifier.walk();
            if let Some(abi) = modifier
                .named_children(&mut abi_cursor)
                .find(|child| child.kind() == "string_literal")
            {
                tokens(abi, source, &mut label, budget, depth + 1)?;
            } else {
                label.push_str("(default ABI)");
            }
        }
        _ => {
            let name = node
                .child_by_field_name("name")
                .ok_or("Rust declaration identifier syntax unavailable")?;
            let raw = spelling(name, source)?;
            if raw.len() > MAX_IDENTITY_BYTES {
                return Err("Rust declaration identifier byte budget exceeded");
            }
            label.push_str(raw);
        }
    }
    Ok(label)
}

fn item_tokens(
    node: Node<'_>,
    owner: bool,
    source: &str,
    out: &mut String,
    budget: &mut Budget,
    depth: usize,
) -> Scan<()> {
    let body = node.child_by_field_name("body");
    let initializer = if matches!(node.kind(), "const_item" | "static_item") {
        node.child_by_field_name("value")
    } else {
        None
    };
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if Some(child) == initializer {
            // Keep the '=' token: a trait const's required/default status can
            // change, but changes to the default expression are not type edits.
            continue;
        }
        if Some(child) == body && (owner || node.kind() == "function_item") {
            // Preserve explicit inline/default body presence but not its text.
            token("{body}", out)?;
            continue;
        }
        tokens(child, source, out, budget, depth + 1)?;
    }
    Ok(())
}

fn tokens(
    node: Node<'_>,
    source: &str,
    out: &mut String,
    budget: &mut Budget,
    depth: usize,
) -> Scan<()> {
    budget.visit(depth)?;
    match node.kind() {
        "line_comment" | "block_comment" => return Ok(()),
        "attribute_item" | "inner_attribute_item" if doc_attribute(node, source)? => {
            return Ok(());
        }
        // Preserve whitespace inside the literal instead of normalizing its
        // scanner-generated children as if they were separate Rust tokens.
        "string_literal" | "raw_string_literal" | "char_literal" => {
            return token(spelling(node, source)?, out);
        }
        _ if node.child_count() == 0 => return token(spelling(node, source)?, out),
        _ => {}
    }
    let mut cursor = node.walk();
    let mut earlier_comma = false;
    for child in node.children(&mut cursor) {
        if child.kind() == "," {
            if optional_trailing_comma(node.kind(), earlier_comma)
                && last_separator(child, budget, depth + 1)?
            {
                continue;
            }
            earlier_comma = true;
        }
        tokens(child, source, out, budget, depth + 1)?;
    }
    Ok(())
}

fn optional_trailing_comma(parent: &str, earlier_comma: bool) -> bool {
    matches!(
        parent,
        "parameters"
            | "type_parameters"
            | "type_arguments"
            | "where_clause"
            | "enum_variant_list"
            | "field_declaration_list"
            | "ordered_field_declaration_list"
    ) || (parent == "tuple_type" && earlier_comma)
}

fn last_separator(node: Node<'_>, budget: &mut Budget, depth: usize) -> Scan<bool> {
    let mut next = node.next_sibling();
    while let Some(sibling) = next {
        budget.visit(depth)?;
        match sibling.kind() {
            "line_comment" | "block_comment" => next = sibling.next_sibling(),
            ")" | "}" | ">" => return Ok(true),
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn doc_attribute(node: Node<'_>, source: &str) -> Scan<bool> {
    let mut outer = node.walk();
    let Some(attribute) = node
        .named_children(&mut outer)
        .find(|child| child.kind() == "attribute")
    else {
        return Ok(false);
    };
    let mut inner = attribute.walk();
    let path = attribute
        .named_children(&mut inner)
        .find(|child| !child.is_extra());
    Ok(path.is_some_and(|path| source.get(path.byte_range()) == Some("doc")))
}

fn spelling<'a>(node: Node<'_>, source: &'a str) -> Scan<&'a str> {
    source
        .get(node.byte_range())
        .ok_or("Rust declaration source span unavailable")
}

fn token(text: &str, out: &mut String) -> Scan<()> {
    if text.is_empty() {
        return Ok(());
    }
    if out.len() + text.len() + 1 > MAX_SIGNATURE_BYTES {
        return Err("Rust declaration signature byte budget exceeded");
    }
    if !out.is_empty() {
        out.push(' ');
    }
    // One separator per token; escape all possible separators within tokens.
    // Retain original UTF-8 and raw-identifier spelling.
    for ch in text.chars() {
        if ch == '\\' || ch.is_whitespace() || ch.is_control() {
            out.extend(ch.escape_unicode());
        } else {
            out.push(ch);
        }
        if out.len() > MAX_SIGNATURE_BYTES {
            return Err("Rust declaration signature byte budget exceeded");
        }
    }
    Ok(())
}
