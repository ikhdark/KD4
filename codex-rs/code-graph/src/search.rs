//! Ranks symbols for a description in plain words, by the words of their names,
//! documentation, signatures, places and the names of what they use.

use std::collections::HashMap;
use std::collections::HashSet;

use crate::facts::SymbolKind;
use crate::graph::Graph;
use crate::graph::Sym;

/// Term saturation and length normalisation of BM25.
const K1: f32 = 1.2;
const B: f32 = 0.6;

/// How much one occurrence counts, by where the word stands.
const NAME: f32 = 5.0;
const OWNER: f32 = 2.5;
const DOC: f32 = 1.5;
const PLACE: f32 = 1.0;
const SIGNATURE: f32 = 0.8;
const USES: f32 = 0.4;

pub(crate) struct SearchIndex {
    postings: HashMap<Box<str>, Vec<(Sym, f32)>>,
    lengths: HashMap<Sym, f32>,
    mean_length: f32,
}

impl SearchIndex {
    pub(crate) fn build(graph: &Graph) -> Self {
        let mut postings: HashMap<Box<str>, Vec<(Sym, f32)>> = HashMap::new();
        let mut lengths = HashMap::new();
        for sym in graph.symbols() {
            let symbol = graph.symbol(sym);
            if matches!(symbol.kind, SymbolKind::Field | SymbolKind::Variant | SymbolKind::Module) {
                continue;
            }
            let file = graph.file(sym);
            let mut weights: HashMap<String, f32> = HashMap::new();
            let mut add = |text: &str, weight: f32| {
                for word in words(text) {
                    *weights.entry(word).or_insert(0.0) += weight;
                }
            };
            add(file.facts.name(symbol.name), NAME);
            if let Some(owner) = symbol.owner {
                add(file.facts.name(owner), OWNER);
            }
            add(&symbol.doc, DOC);
            add(&symbol.signature, SIGNATURE);
            add(&file.path, PLACE);
            let used: HashSet<Sym> = graph.outgoing(sym).iter().map(|edge| edge.to).collect();
            for target in used {
                add(graph.name(target), USES);
            }
            lengths.insert(sym, weights.values().sum());
            for (word, weight) in weights {
                postings.entry(word.into()).or_default().push((sym, weight));
            }
        }
        let mean_length = lengths.values().sum::<f32>() / lengths.len().max(1) as f32;
        Self { postings, lengths, mean_length }
    }

    /// Best matches first, with the share of the query words each one covers.
    pub(crate) fn rank(&self, graph: &Graph, query: &str) -> Vec<(Sym, f32, f32)> {
        let wanted: HashSet<String> = words(query).collect();
        let mut scores: HashMap<Sym, (f32, u32)> = HashMap::new();
        for word in &wanted {
            let Some(postings) = self.postings.get(word.as_str()) else { continue };
            let rarity = ((self.lengths.len() as f32 - postings.len() as f32 + 0.5)
                / (postings.len() as f32 + 0.5)
                + 1.0)
                .ln();
            for (sym, weight) in postings {
                let length = self.lengths.get(sym).copied().unwrap_or(self.mean_length);
                let normal = K1 * (1.0 - B + B * length / self.mean_length);
                let entry = scores.entry(*sym).or_insert((0.0, 0));
                entry.0 += rarity * weight * (K1 + 1.0) / (weight + normal);
                entry.1 += 1;
            }
        }
        let count = wanted.len().max(1) as f32;
        let mut ranked: Vec<(Sym, f32, f32)> = scores
            .into_iter()
            .map(|(sym, (score, matched))| {
                let covered = matched as f32 / count;
                // Among equal descriptions, the symbol that more code relies on is the likelier answer.
                let used = 1.0 + 0.04 * (1.0 + graph.incoming(sym).len() as f32).ln();
                let test = if graph.is_test(sym) { 0.5 } else { 1.0 };
                (sym, score * (0.4 + 0.6 * covered) * used * test, covered)
            })
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked
    }
}

/// Lowercase words of identifiers and prose, reduced to a common ending.
fn words(text: &str) -> impl Iterator<Item = String> {
    let mut found = Vec::new();
    for run in text.split(|ch: char| !ch.is_alphanumeric()) {
        let mut start = 0;
        let mut previous = ' ';
        let mut characters = run.char_indices().peekable();
        while let Some((index, ch)) = characters.next() {
            let next_lower = characters.peek().is_some_and(|(_, next)| next.is_lowercase());
            // `parseHTTPBody` is parse, HTTP, body.
            let boundary = ch.is_uppercase() && (previous.is_lowercase() || (previous.is_uppercase() && next_lower));
            if boundary && index > start {
                found.push(stem(&run[start..index]));
                start = index;
            }
            previous = ch;
        }
        found.push(stem(&run[start..]));
    }
    found.into_iter().filter(|word| word.len() > 1 && !is_filler(word))
}

fn is_filler(word: &str) -> bool {
    matches!(
        word,
        "the" | "and" | "for" | "that" | "with" | "this" | "from" | "into" | "is" | "are" | "of" | "to" | "in"
            | "it" | "its" | "on" | "or" | "an" | "as" | "be" | "by" | "at" | "fn" | "pub" | "crate" | "mut" | "str"
            | "let" | "self" | "impl" | "struct" | "where" | "which" | "how" | "what" | "does" | "do" | "rs" | "src"
            | "codex"
    )
}

/// `retries`, `retried` and `retrying` are one word to a reader.
fn stem(word: &str) -> String {
    let word = word.to_lowercase();
    if word.len() > 5 && word.is_ascii() {
        for (ending, replacement) in
            [("ies", "y"), ("ied", "y"), ("ations", "at"), ("ation", "at"), ("ating", "at"), ("ings", ""), ("ing", ""), ("ers", "er"), ("ed", "")]
        {
            if let Some(base) = word.strip_suffix(ending).filter(|base| base.len() >= 3) {
                return format!("{base}{replacement}").trim_end_matches('e').to_owned();
            }
        }
    }
    let word = if word.len() > 3 && word.ends_with('s') && !word.ends_with("ss") { &word[..word.len() - 1] } else { &word };
    if word.len() > 4 { word.trim_end_matches('e').to_owned() } else { word.to_owned() }
}
