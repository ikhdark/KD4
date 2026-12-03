use crate::JsonSchema;
use crate::LoadableToolSpec;
use crate::ResponsesApiNamespaceTool;
use crate::ResponsesApiTool;
use crate::ToolSearchSourceInfo;
use crate::ToolSpec;
use crate::code_mode_name_for_tool_name;
use crate::default_namespace_description;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;

#[derive(Clone, PartialEq)]
pub struct ToolSearchEntry {
    pub search_text: String,
    /// Operation-specific provider title, not connector or namespace prose.
    pub callable_title: Option<String>,
    pub tool_names: Vec<String>,
    pub output: Arc<LoadableToolSpec>,
    /// Shared MCP definitions are normalized only after selection; owned entries already are.
    pub normalize_on_selection: bool,
}

impl ToolSearchEntry {
    /// Positive evidence for one namespace member, without copying its schema.
    pub fn callable_function_search_text(tool: &ResponsesApiTool) -> String {
        let mut parts = String::new();
        append_function_search_text(tool, &mut parts, true);
        parts
    }

    /// Callable evidence excludes connector and namespace boilerplate. Shared
    /// metadata remains in search_text for discovery, not action activation.
    pub fn callable_search_text(&self) -> String {
        let mut parts = String::new();
        if let Some(title) = &self.callable_title {
            let tool_name = match self.output.as_ref() {
                LoadableToolSpec::Function(tool) => Some(tool.name.as_str()),
                LoadableToolSpec::Namespace(namespace) => match namespace.tools.as_slice() {
                    [ResponsesApiNamespaceTool::Function(tool)] => Some(tool.name.as_str()),
                    _ => None,
                },
            };
            append_activation_description(title, &mut parts, tool_name);
        }
        match self.output.as_ref() {
            LoadableToolSpec::Function(tool) => append_function_search_text(tool, &mut parts, true),
            LoadableToolSpec::Namespace(namespace) => {
                for tool in &namespace.tools {
                    let ResponsesApiNamespaceTool::Function(tool) = tool;
                    append_function_search_text(tool, &mut parts, true);
                }
            }
        }
        parts
    }


    /// Normalize a selected callable without cloning unrelated namespace children.
    pub fn normalize_output(&self, mut output: LoadableToolSpec) -> LoadableToolSpec {
        if self.normalize_on_selection {
            match &mut output {
                LoadableToolSpec::Function(tool) => {
                    tool.defer_loading = Some(true);
                    tool.output_schema = None;
                }
                LoadableToolSpec::Namespace(namespace) => {
                    if namespace.description.trim().is_empty() {
                        namespace.description = default_namespace_description(&namespace.name);
                    }
                    for tool in &mut namespace.tools {
                        let ResponsesApiNamespaceTool::Function(tool) = tool;
                        tool.defer_loading = Some(true);
                        tool.output_schema = None;
                    }
                }
            }
        }
        output
    }
}

#[derive(Clone, PartialEq)]
pub struct ToolSearchInfo {
    pub entry: ToolSearchEntry,
    pub source_info: Option<ToolSearchSourceInfo>,
}

impl ToolSearchInfo {
    pub fn from_shared_spec(
        mut search_text: String,
        output: Arc<LoadableToolSpec>,
        source_info: Option<ToolSearchSourceInfo>,
    ) -> Self {
        let tool_names = output
            .callable_tool_names()
            .into_iter()
            .map(|name| name.name)
            .collect();
        match output.as_ref() {
            LoadableToolSpec::Function(tool) => append_output_search_text(tool, &mut search_text),
            LoadableToolSpec::Namespace(namespace) => {
                for ResponsesApiNamespaceTool::Function(tool) in &namespace.tools {
                    append_output_search_text(tool, &mut search_text);
                }
            }
        }
        Self {
            entry: ToolSearchEntry {
                search_text,
                callable_title: None,
                tool_names,
                output,
                normalize_on_selection: true,
            },
            source_info,
        }
    }

    pub fn from_tool_spec(
        spec: &ToolSpec,
        source_info: Option<ToolSearchSourceInfo>,
    ) -> Option<Self> {
        let search_text = default_tool_search_text(spec)?;
        Self::from_spec(search_text, spec, source_info)
    }

    pub fn from_spec(
        mut search_text: String,
        spec: &ToolSpec,
        source_info: Option<ToolSearchSourceInfo>,
    ) -> Option<Self> {
        let output = match spec {
            ToolSpec::Function(tool) => {
                append_output_search_text(tool, &mut search_text);
                LoadableToolSpec::Function(search_function(tool))
            }
            ToolSpec::Namespace(namespace) => {
                for ResponsesApiNamespaceTool::Function(tool) in &namespace.tools {
                    append_output_search_text(tool, &mut search_text);
                }
                LoadableToolSpec::Namespace(crate::ResponsesApiNamespace {
                    name: namespace.name.clone(),
                    description: if namespace.description.trim().is_empty() {
                        default_namespace_description(&namespace.name)
                    } else {
                        namespace.description.clone()
                    },
                    tools: namespace
                        .tools
                        .iter()
                        .map(|tool| {
                            let ResponsesApiNamespaceTool::Function(tool) = tool;
                            ResponsesApiNamespaceTool::Function(search_function(tool))
                        })
                        .collect(),
                })
            }
            ToolSpec::ToolSearch { .. } | ToolSpec::WebSearch { .. } | ToolSpec::Freeform(_) => {
                return None;
            }
        };

        Some(Self {
            entry: ToolSearchEntry {
                search_text,
                callable_title: None,
                tool_names: tool_names(spec),
                output: Arc::new(output),
                normalize_on_selection: false,
            },
            source_info,
        })
    }
}

// Search results own their callable input contract, but never need a copy of
// the runtime-only output schema.
fn search_function(tool: &ResponsesApiTool) -> ResponsesApiTool {
    ResponsesApiTool {
        name: tool.name.clone(),
        description: tool.description.clone(),
        strict: tool.strict,
        defer_loading: Some(true),
        parameters: tool.parameters.clone(),
        output_schema: None,
    }
}

fn tool_names(spec: &ToolSpec) -> Vec<String> {
    spec.callable_tool_names()
        .into_iter()
        .map(|tool_name| tool_name.name)
        .collect()
}

fn default_tool_search_text(spec: &ToolSpec) -> Option<String> {
    let mut parts = String::new();
    match spec {
        ToolSpec::Function(tool) => append_function_search_text(tool, &mut parts, false),
        ToolSpec::Namespace(namespace) => {
            if !namespace.tools.is_empty() {
                push_search_part(&mut parts, &namespace.name);
                push_search_part(&mut parts, &namespace.description);
            }
            for ResponsesApiNamespaceTool::Function(tool) in &namespace.tools {
                append_namespace_member_search_text(&namespace.name, tool, &mut parts);
            }
        }
        ToolSpec::ToolSearch { .. } | ToolSpec::WebSearch { .. } | ToolSpec::Freeform(_) => {
            return None;
        }
    }
    Some(parts)
}

pub fn namespace_member_search_text(
    namespace: &str,
    description: &str,
    tool: &ResponsesApiTool,
) -> String {
    let mut parts = String::new();
    push_search_part(&mut parts, namespace);
    push_search_part(&mut parts, description);
    append_namespace_member_search_text(namespace, tool, &mut parts);
    parts
}

fn append_namespace_member_search_text(
    namespace: &str,
    tool: &ResponsesApiTool,
    parts: &mut String,
) {
    push_search_part(
        parts,
        &code_mode_name_for_tool_name(&crate::ToolName::namespaced(namespace, tool.name.clone())),
    );
    append_function_search_text(tool, parts, false);
}

fn append_function_search_text(tool: &ResponsesApiTool, parts: &mut String, activation: bool) {
    push_search_part(parts, &tool.name);
    let words = identifier_search_words(&tool.name);
    // Only de-duplicate retrieval text; keep the existing callable-length input to BM25.
    if activation || words != tool.name {
        push_search_part(parts, &words);
    }
    if activation {
        append_activation_description(&tool.description, parts, Some(&tool.name));
    } else {
        push_search_part(parts, &tool.description);
    }
    append_schema_search_text(&tool.parameters, parts, activation.then_some(tool.name.as_str()));
}

/// Explicit negative clauses remain searchable and visible in the authoritative
/// contract, but are not positive capability evidence. This is deliberately not
/// a general natural-language classifier: preserve preceding positive clauses
/// and constructions such as "not only", and resume at the next sentence/clause.
fn append_activation_description(description: &str, parts: &mut String, tool_name: Option<&str>) {
    // Soft line wraps retain one clause; paragraphs and list items start fresh.
    for paragraph in description
        .split("\n\n")
        .flat_map(|part| part.split("\r\n\r\n"))
    {
        let mut start = 0;
        for (offset, _) in paragraph.match_indices('\n') {
            let next = offset + 1;
            if strip_list_prefix(&paragraph[next..]).is_some() {
                append_activation_description_paragraph(&paragraph[start..offset], parts, tool_name);
                start = next;
            }
        }
        append_activation_description_paragraph(&paragraph[start..], parts, tool_name);
    }
}

fn strip_list_prefix(text: &str) -> Option<&str> {
    let text = text.trim_start_matches([' ', '\t']);
    let rest = if let Some(rest) = text.strip_prefix(['-', '*', '+', '•']) {
        rest
    } else {
        let digits = text.bytes().take_while(u8::is_ascii_digit).count();
        text.get(digits..)
            .filter(|_| digits != 0)?
            .strip_prefix(['.', ')'])?
    };
    rest.starts_with([' ', '\t']).then(|| rest.trim_start())
}

fn append_activation_description_paragraph(
    description: &str,
    parts: &mut String,
    tool_name: Option<&str>,
) {
    // Avoid clause parsing for ordinary affirmative prose.
    if !description
        .as_bytes()
        .windows(3)
        .any(|word| match word[0].to_ascii_lowercase() {
            b'a' => word.eq_ignore_ascii_case(b"asn"),
            b'c' => word.eq_ignore_ascii_case(b"can"),
            b'd' => word.eq_ignore_ascii_case(b"don") || word.eq_ignore_ascii_case(b"doe"),
            b'i' => word.eq_ignore_ascii_case(b"ins") || word.eq_ignore_ascii_case(b"isn"),
            b'n' => word.eq_ignore_ascii_case(b"nev") || word.eq_ignore_ascii_case(b"not"),
            b'r' => word.eq_ignore_ascii_case(b"ren"),
            b'u' => word.eq_ignore_ascii_case(b"use"),
            _ => false,
        })
    {
        push_search_part(parts, description);
        return;
    }

    let description = strip_list_prefix(description).unwrap_or(description);
    let mut start = 0;
    let mut literals = activation_literals(description).peekable();
    for (offset, punctuation) in description.match_indices(['.', ';', '!', '?']) {
        let punctuation_end = offset + punctuation.len();
        if overlaps_literal(&mut literals, offset, punctuation_end) {
            continue;
        }
        let tail = &description[punctuation_end..];
        let tail_after_quotes = tail.trim_start_matches(['"', '\'', '”', '’']);
        let end = if punctuation == ";" {
            punctuation_end
        } else {
            if !tail_after_quotes.is_empty() && !tail_after_quotes.starts_with(char::is_whitespace)
            {
                // Dotted identifiers, decimal numbers and punctuation inside a word.
                continue;
            }
            punctuation_end + (tail.len() - tail_after_quotes.len())
        };
        if punctuation == "."
            && ["e.g.", "i.e."].iter().any(|abbreviation| {
                description[start..punctuation_end]
                    .as_bytes()
                    .get((punctuation_end - start).saturating_sub(abbreviation.len())..)
                    .is_some_and(|suffix| suffix.eq_ignore_ascii_case(abbreviation.as_bytes()))
            })
        {
            continue;
        }
        append_activation_clause(&description[start..end], parts, tool_name);
        start = end;
    }
    append_activation_clause(&description[start..], parts, tool_name);
}

fn activation_word(piece: &str) -> &str {
    piece.trim().trim_matches(['*', '_', '`', ',', '.', ';', '!', '?', ':', '(', ')'])
}

// Markdown code spans and quoted literals can contain words and punctuation
// that look like proposition boundaries without being descriptive prose.
fn activation_literals(text: &str) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let mut marks = text.match_indices(['`', '"', '\'', '“', '”', '‘', '’']);
    let backtick_end = |start: usize| {
        start
            + text.as_bytes()[start..]
                .iter()
                .take_while(|&&ch| ch == b'`')
                .count()
    };
    let escaped = |start: usize| {
        text.as_bytes()[..start]
            .iter()
            .rev()
            .take_while(|&&ch| ch == b'\\')
            .count()
            % 2
            != 0
    };
    std::iter::from_fn(move || {
        while let Some((start, mark)) = marks.next() {
            if escaped(start) {
                continue;
            }
            if mark == "`" {
                let opening_end = backtick_end(start);
                let mut end = opening_end;
                for (next, mark) in marks.by_ref() {
                    if next < end || mark != "`" {
                        continue;
                    }
                    end = backtick_end(next);
                    if end - next == opening_end - start {
                        return Some(start..end);
                    }
                }
                return Some(start..text.len());
            }
            let close = match mark {
                "“" => "”",
                "‘" => "’",
                "\"" | "'"
                    if text[..start].chars().next_back().is_none_or(|ch| {
                        ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | ':' | '=')
                    }) =>
                {
                    mark
                }
                _ => continue,
            };
            for (next, mark) in marks.by_ref() {
                if mark != close || escaped(next) {
                    continue;
                }
                let end = next + mark.len();
                // An apostrophe in a contraction is not the closing quote.
                if matches!(mark, "'" | "’")
                    && text[..next].ends_with(char::is_alphanumeric)
                    && text[end..].starts_with(char::is_alphanumeric)
                {
                    continue;
                }
                return Some(start..end);
            }
        }
        None
    })
}

fn overlaps_literal(
    literals: &mut std::iter::Peekable<impl Iterator<Item = std::ops::Range<usize>>>,
    start: usize,
    end: usize,
) -> bool {
    while literals.peek().is_some_and(|literal| literal.end <= start) {
        literals.next();
    }
    literals.peek().is_some_and(|literal| literal.start < end)
}

fn is_external_tool_route(clause: &str, current_tool: Option<&str>) -> bool {
    let mut pieces = clause.split_whitespace();
    let Some(first) = pieces.next() else {
        return false;
    };
    let first = if activation_word(first).eq_ignore_ascii_case("also") {
        let Some(first) = pieces.next() else {
            return false;
        };
        let first = activation_word(first);
        if !first.eq_ignore_ascii_case("use") {
            return false;
        }
        first
    } else {
        activation_word(first)
    };
    if !first.eq_ignore_ascii_case("use") {
        if !["for", "to", "instead", "please"]
            .iter()
            .any(|prefix| first.eq_ignore_ascii_case(prefix))
        {
            return false;
        }
        let mut literals = activation_literals(clause).peekable();
        let mut end = 0;
        let Some(after_use) = clause.split_inclusive(char::is_whitespace).find_map(|piece| {
            let start = end;
            end += piece.len();
            (activation_word(piece).eq_ignore_ascii_case("use")
                && !overlaps_literal(&mut literals, start, end))
                .then(|| &clause[end..])
        }) else {
            return false;
        };
        pieces = after_use.split_whitespace();
    }
    let Some(mut raw_target) = pieces.next() else {
        return false;
    };
    let mut pieces = pieces.peekable();
    let mut introduced_as_tool = false;
    if activation_word(raw_target).eq_ignore_ascii_case("the") {
        let mut phrase = pieces.clone();
        if let Some(named) = phrase.next()
            && phrase
                .next()
                .is_some_and(|piece| activation_word(piece).eq_ignore_ascii_case("tool"))
        {
            raw_target = named;
            pieces = phrase;
            introduced_as_tool = true;
        } else if pieces.peek().is_some_and(|piece| {
            let word = activation_word(piece);
            ["tool", "current", "same", "present"]
                .iter()
                .any(|local| word.eq_ignore_ascii_case(local))
        }) {
            return false;
        }
    } else if activation_word(raw_target).eq_ignore_ascii_case("tool")
        && let Some(named) = pieces
            .next_if(|piece| piece.trim_start_matches('*').starts_with('`'))
    {
        raw_target = named;
        introduced_as_tool = true;
    } else if activation_word(raw_target).eq_ignore_ascii_case("a") {
        let mut phrase = pieces.clone().map(activation_word);
        if phrase.next().is_some_and(|word| {
            ["different", "separate", "external"]
                .iter()
                .any(|alternate| word.eq_ignore_ascii_case(alternate))
        }) && phrase.next().is_some_and(|word| word.eq_ignore_ascii_case("tool"))
        {
            return true;
        }
    }
    let target = activation_word(raw_target).trim_matches(['"', '\'', '“', '”', '‘', '’']);
    if ["this", "it", "current", "same", "present"]
        .iter()
        .any(|local| target.eq_ignore_ascii_case(local))
        || current_tool.is_some_and(|name| {
            let name = activation_word(name);
            target.eq_ignore_ascii_case(name)
                || target
                    .rsplit(['.', ':'])
                    .next()
                    .is_some_and(|local| local.eq_ignore_ascii_case(name))
        })
    {
        return false;
    }
    let mut pieces = pieces.map(activation_word).peekable();
    let alternate = ["another", "different", "other"]
        .iter()
        .any(|word| target.eq_ignore_ascii_case(word));
    let explicit_identifier = raw_target.trim_start_matches('*').starts_with('`')
        || target.contains(['_', '.', ':']);
    if (alternate && pieces.peek().is_some_and(|word| word.eq_ignore_ascii_case("tool")))
        || introduced_as_tool
    {
        return true;
    }
    // A named alternate or an explicit contrast with this tool is routing.
    // A bare identifier might be a field, option, or format, not another tool.
    while let Some(word) = pieces.next() {
        if !word.eq_ignore_ascii_case("instead") {
            continue;
        }
        if pieces.peek().is_some_and(|word| word.eq_ignore_ascii_case("of")) {
            let mut contrast = pieces.clone().skip(1);
            if contrast.next().is_some_and(|word| word.eq_ignore_ascii_case("this"))
                && contrast.next().is_some_and(|word| word.eq_ignore_ascii_case("tool"))
            {
                return true;
            }
        } else if explicit_identifier || introduced_as_tool {
            return true;
        }
    }
    first.eq_ignore_ascii_case("instead") && (explicit_identifier || introduced_as_tool)
}

fn append_activation_clause(clause: &str, parts: &mut String, tool_name: Option<&str>) {
    let mut offset = 0;
    let mut previous = ("", 0);
    let mut positive_start = 0;
    let mut cutoff = clause.len();
    let mut literals = activation_literals(clause).peekable();
    let mut append_proposition = |start, end, cutoff| {
        if cutoff > start && !is_external_tool_route(&clause[start..end], tool_name) {
            push_search_part(parts, &clause[start..cutoff]);
        }
    };
    for piece in clause.split_inclusive(char::is_whitespace) {
        let word = activation_word(piece);
        let end = offset + piece.len();
        if overlaps_literal(&mut literals, offset, end) {
            previous = ("", end);
            offset = end;
            continue;
        }
        if !word.is_empty() {
            if word.eq_ignore_ascii_case("but") {
                append_proposition(positive_start, offset, cutoff.min(offset));
                positive_start = end;
                cutoff = clause.len();
                previous = ("", end);
                offset = end;
                continue;
            }

            let continues_with = |words: &[&str]| {
                clause[end..].split_whitespace().next().is_some_and(|next| {
                    let next = activation_word(next);
                    words.iter().any(|word| next.eq_ignore_ascii_case(word))
                })
            };
            let contraction = ["can't", "can’t", "doesn't", "doesn’t", "don't", "don’t"]
                .iter()
                .any(|candidate| word.eq_ignore_ascii_case(candidate));
            let negative = contraction
                || word.eq_ignore_ascii_case("cannot")
                || word.eq_ignore_ascii_case("never");
            let negated_copula = [
                "isn't", "isn’t", "aren't", "aren’t", "wasn't", "wasn’t", "weren't", "weren’t",
            ]
            .iter()
            .any(|verb| word.eq_ignore_ascii_case(verb));
            let passive_denial = (negated_copula
                || (word.eq_ignore_ascii_case("not")
                    && ["is", "are", "was", "were"]
                        .iter()
                        .any(|verb| previous.0.eq_ignore_ascii_case(verb))))
                && continues_with(&[
                    "able", "capable", "allowed", "intended", "supported", "available",
                    "permitted", "designed",
                ]);
            let pair = word.eq_ignore_ascii_case("not")
                && ["do", "does", "must", "should", "shall", "will", "may"]
                    .iter()
                    .any(|verb| previous.0.eq_ignore_ascii_case(verb));
            if cutoff == clause.len() && passive_denial {
                cutoff = positive_start;
            } else if cutoff == clause.len()
                && (negative || pair)
                && !((pair || contraction) && continues_with(&["only"]))
            {
                cutoff = if pair { previous.1 } else { offset };
            }
            previous = (word, offset);
        }
        offset = end;
    }
    append_proposition(positive_start, clause.len(), cutoff);
}

fn append_output_search_text(tool: &ResponsesApiTool, parts: &mut String) {
    let Some(schema) = &tool.output_schema else {
        return;
    };
    let start = parts.len();
    // Filter overlong names before filling the bounded lexical prefix.
    for name in schema.search_field_names(64, 256) {
        let words = identifier_search_words(name);
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let add_words = !words.is_empty() && words != name;
        let bytes = name.len()
            + usize::from(!parts.is_empty())
            + if add_words { words.len() + 1 } else { 0 };
        if parts.len() - start + bytes > 2048 {
            break;
        }
        push_search_part(parts, name);
        if add_words {
            push_search_part(parts, &words);
        }
    }
}

/// Capability words supplement, but never replace, exact callable identities.
pub fn identifier_search_words(identifier: &str) -> String {
    let chars = identifier.chars().collect::<Vec<_>>();
    let mut words = String::new();
    for (index, ch) in chars.iter().copied().enumerate() {
        if !ch.is_alphanumeric() {
            if !words.is_empty() && !words.ends_with(' ') {
                words.push(' ');
            }
            continue;
        }
        let previous = index.checked_sub(1).map(|index| chars[index]);
        let boundary = ch.is_uppercase()
            && previous.is_some_and(|previous| {
                previous.is_lowercase()
                    || previous.is_numeric()
                    || (previous.is_uppercase()
                        && chars.get(index + 1).is_some_and(|next| next.is_lowercase()))
            });
        if boundary && !words.ends_with(' ') {
            words.push(' ');
        }
        words.extend(ch.to_lowercase());
    }
    words.trim_end().to_string()
}

pub fn schema_search_text(schema: &JsonSchema) -> String {
    let mut parts = String::new();
    append_schema_search_text(schema, &mut parts, None);
    parts
}

const SCHEMA_SEARCH_MAX_BYTES: usize = 8192;
const SCHEMA_SEARCH_MAX_NODES: usize = 512;
const SCHEMA_SEARCH_MAX_DEPTH: usize = 16;

fn append_schema_search_text(schema: &JsonSchema, text: &mut String, tool_name: Option<&str>) {
    let start = text.len();
    let mut evidence = SchemaSearchEvidence {
        text,
        start,
        budget: SCHEMA_SEARCH_MAX_NODES,
        tool_name,
        unresolved_resource_reference: false,
        references: VecDeque::new(),
        definitions: VecDeque::new(),
    };
    evidence.append_schema(schema, 0, false);
    evidence.append_referenced_definitions(schema);
}

// Resolve common root pointers without traversing unrelated definitions.
// Leave anchors, URI-encoded pointers, and other resource-sensitive cases
// to the existing bounded conservative scan.
fn direct_definition_reference<'a>(
    root: &'a JsonSchema,
    reference: &str,
) -> Option<(&'a str, &'a JsonSchema)> {
    if reference.len() > SCHEMA_SEARCH_MAX_BYTES {
        return None;
    }
    let (keyword, name) = reference.strip_prefix("#/")?.split_once('/')?;
    if name.contains(['/', '~', '%']) {
        return None;
    }
    let definitions = match keyword {
        "$defs" => root.defs.as_ref()?,
        "definitions" => root.definitions.as_ref()?,
        _ => return None,
    };
    definitions
        .get_key_value(name)
        .map(|(name, schema)| (name.as_str(), schema))
}

struct SchemaSearchEvidence<'a, 'text> {
    text: &'text mut String,
    start: usize,
    budget: usize,
    tool_name: Option<&'a str>,
    references: VecDeque<&'a str>,
    definitions: VecDeque<(&'a BTreeMap<String, JsonSchema>, usize)>,
    unresolved_resource_reference: bool,
}

impl<'a> SchemaSearchEvidence<'a, '_> {
    fn bytes(&self) -> usize {
        self.text.len() - self.start
    }

    fn has_budget(&self) -> bool {
        self.budget != 0 && self.bytes() < SCHEMA_SEARCH_MAX_BYTES
    }

    fn take_node(&mut self, depth: usize) -> bool {
        if depth > SCHEMA_SEARCH_MAX_DEPTH || !self.has_budget() {
            return false;
        }
        self.budget -= 1;
        true
    }

    fn fits(&self, part: &str) -> bool {
        let separator = if self.text.is_empty() { 0 } else { 1 };
        part.len() <= SCHEMA_SEARCH_MAX_BYTES.saturating_sub(self.bytes() + separator)
    }

    fn push(&mut self, part: &str) {
        // Do not scan or tokenize a single large literal or partial instruction.
        if self.fits(part) {
            push_search_part(self.text, part);
        }
    }

    fn append_identifier(&mut self, name: &str) {
        if !self.fits(name) {
            return;
        }
        self.push(name);
        // Ordinary lowercase names already tokenize correctly; avoid duplicates.
        if name.bytes().any(|byte| byte == b'_' || byte.is_ascii_uppercase()) {
            let words = identifier_search_words(name);
            if words != name {
                self.push(&words);
            }
        }
    }

    fn append_referenced_definitions(&mut self, root: &'a JsonSchema) {
        let mut indexed = HashSet::<*const JsonSchema>::new();
        while self.has_budget() {
            let Some(reference) = self.references.pop_front() else {
                break;
            };
            if reference == "#" {
                continue;
            }
            if let Some((name, schema)) = direct_definition_reference(root, reference) {
                if indexed.insert(std::ptr::from_ref(schema)) {
                    if !self.take_node(1) {
                        break;
                    }
                    self.append_identifier(name);
                    self.append_schema(schema, 1, false);
                }
            } else {
                self.unresolved_resource_reference = true;
            }
        }
        if self.unresolved_resource_reference {
            while self.has_budget() {
                let Some((definitions, depth)) = self.definitions.pop_front() else {
                    break;
                };
                for (name, schema) in definitions {
                    if !self.take_node(depth) {
                        break;
                    }
                    if indexed.insert(std::ptr::from_ref(schema)) {
                        self.append_identifier(name);
                        self.append_schema(schema, depth, false);
                    }
                }
            }
        }
    }

    fn append_schema(&mut self, schema: &'a JsonSchema, depth: usize, nested_resource: bool) {
        if !self.take_node(depth) {
            return;
        }
        let nested_resource = nested_resource || (depth != 0 && schema.schema_id.is_some());
        if let Some(schema_ref) = &schema.schema_ref {
            if nested_resource {
                self.unresolved_resource_reference = true;
            } else {
                self.references.push_back(schema_ref);
            }
            self.push(schema_ref);
        }
        if let Some(description) = &schema.description
            && self.fits(description)
        {
            if self.tool_name.is_some() {
                let start = self.text.len();
                append_activation_description(description, self.text, self.tool_name);
                if self.bytes() > SCHEMA_SEARCH_MAX_BYTES {
                    self.text.truncate(start);
                }
            } else {
                self.push(description);
            }
        }
        if let Some(required) = &schema.required {
            for name in required {
                if !self.take_node(depth) {
                    break;
                }
                self.append_identifier(name);
            }
        }
        if let Some(values) = &schema.enum_values {
            for value in values {
                if !self.has_budget() || depth == SCHEMA_SEARCH_MAX_DEPTH {
                    break;
                }
                self.append_json(value, depth + 1);
            }
        }
        for value in [
            schema.minimum.as_ref(),
            schema.maximum.as_ref(),
            schema.exclusive_minimum.as_ref(),
            schema.exclusive_maximum.as_ref(),
            schema.multiple_of.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if !self.take_node(depth) {
                break;
            }
            self.push(&value.to_string());
        }
        if depth == SCHEMA_SEARCH_MAX_DEPTH || !self.has_budget() {
            return;
        }
        let child_depth = depth + 1;
        if let Some(properties) = &schema.properties {
            for (name, schema) in properties {
                if !self.take_node(child_depth) {
                    break;
                }
                self.append_identifier(name);
                self.append_schema(schema, child_depth, nested_resource);
            }
        }
        if let Some(items) = &schema.items {
            self.append_schema(items, child_depth, nested_resource);
        }
        if let Some(crate::AdditionalProperties::Schema(schema)) = &schema.additional_properties {
            self.append_schema(schema, child_depth, nested_resource);
        }
        for variants in [&schema.any_of, &schema.one_of, &schema.all_of]
            .into_iter()
            .flatten()
        {
            for variant in variants {
                if !self.has_budget() {
                    break;
                }
                self.append_schema(variant, child_depth, nested_resource);
            }
        }
        for definitions in [&schema.defs, &schema.definitions].into_iter().flatten() {
            self.definitions.push_back((definitions, child_depth));
        }
    }

    fn append_json(&mut self, value: &serde_json::Value, depth: usize) {
        if !self.take_node(depth) {
            return;
        }
        match value {
            serde_json::Value::Null => self.push("null"),
            serde_json::Value::Bool(value) => self.push(if *value { "true" } else { "false" }),
            serde_json::Value::Number(value) => self.push(&value.to_string()),
            serde_json::Value::String(value) => self.push(value),
            serde_json::Value::Array(values) => {
                for value in values {
                    if !self.has_budget() || depth == SCHEMA_SEARCH_MAX_DEPTH {
                        break;
                    }
                    self.append_json(value, depth + 1);
                }
            }
            serde_json::Value::Object(values) => {
                for (name, value) in values {
                    if !self.take_node(depth + 1) {
                        break;
                    }
                    self.push(name);
                    self.append_json(value, depth + 1);
                }
            }
        }
    }
}

fn push_search_part(parts: &mut String, part: &str) {
    let part = part.trim();
    if !part.is_empty() {
        if !parts.is_empty() {
            parts.push(' ');
        }
        parts.push_str(part);
    }
}
