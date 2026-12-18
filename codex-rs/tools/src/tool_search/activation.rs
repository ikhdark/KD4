use super::push_search_part;

/// Explicit negative clauses remain searchable and visible in the authoritative
/// contract, but are not positive capability evidence. This is deliberately not
/// a general natural-language classifier: preserve preceding positive clauses
/// and constructions such as "not only", and resume at the next sentence/clause.
pub(super) fn append_activation_description(description: &str, parts: &mut String, tool_name: Option<&str>) {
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
                description.as_bytes()[start..punctuation_end]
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
