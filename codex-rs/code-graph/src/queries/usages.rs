//! Where symbols are declared, who uses them and how, and who calls those users.

use std::collections::BTreeMap;

use super::cap;
use super::is_zero;
use super::reach::ReachLimits;
use super::reach::users;
use super::reach::walk;
use super::select::in_path;
use super::select::select;
use super::sites::Declared;
use super::sites::FileUses;
pub use super::sites::Role;
use super::sites::Site;
use super::sites::declared;
use super::sites::group;
use super::sites::label;
use super::sites::sites;
use crate::graph::Graph;
use crate::graph::Sym;

/// Declarations whose uses are listed without further limits.
const DETAILED: usize = 6;
/// Of more declarations, as many of the most used ones, each with fewer uses and no callers.
const DETAILED_OF_MANY: usize = 12;
const SITES_OF_MANY: usize = 15;
const LISTED: usize = 40;
const MEMBERS: usize = 60;
const IMPLEMENTATIONS: usize = 20;
const CALLERS: usize = 60;
const DEFAULT_SITES: usize = 60;
const DEFAULT_CALLERS_DEPTH: u32 = 3;

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub symbols: &'a [String],
    /// Only declarations in this file or folder.
    pub declared_in: Option<&'a str>,
    /// Only uses in this file or folder.
    pub used_in: Option<&'a str>,
    pub roles: &'a [Role],
    pub tests: bool,
    /// Levels of callers above the direct uses.
    pub callers_depth: Option<u32>,
    pub max_sites: Option<usize>,
}

#[derive(serde::Serialize)]
pub struct Usages {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_found: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<SymbolUsages>,
    /// Further declarations of the same name, when there are too many to detail.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also_declared: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub also_declared_omitted: usize,
    /// Uses of this name whose receiver type is unknown. They may or may not mean these symbols.
    #[serde(skip_serializing_if = "is_zero")]
    pub same_name_uses_not_linked: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_linked_at: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct SymbolUsages {
    #[serde(flatten)]
    pub declared: Declared,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implements: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub implemented_by: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub implemented_by_omitted: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub members_omitted: usize,
    /// All uses by role, before any limit.
    pub counts: BTreeMap<Role, usize>,
    pub used_by: Vec<FileUses>,
    #[serde(skip_serializing_if = "is_zero")]
    pub uses_omitted: usize,
    /// Symbols that reach the direct users, from distance 2 on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub callers: Vec<CallerLevel>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub callers_cut: bool,
}

#[derive(serde::Serialize)]
pub struct CallerLevel {
    pub distance: u32,
    /// `caller path:line -> what it calls`.
    pub callers: Vec<String>,
}

pub fn usages(graph: &Graph, request: &Request<'_>) -> Vec<Usages> {
    request.symbols.iter().map(|text| one(graph, text, request)).collect()
}

fn one(graph: &Graph, text: &str, request: &Request<'_>) -> Usages {
    let mut answer = Usages {
        query: text.to_owned(),
        not_found: None,
        symbols: Vec::new(),
        also_declared: Vec::new(),
        also_declared_omitted: 0,
        same_name_uses_not_linked: 0,
        not_linked_at: Vec::new(),
    };
    let mut found = match select(graph, text, request.declared_in) {
        Ok(found) => found,
        Err(error) => {
            answer.not_found = Some(error.to_string());
            return answer;
        }
    };
    if !request.tests && found.iter().any(|sym| !graph.is_test(*sym)) {
        found.retain(|sym| !graph.is_test(*sym));
    }
    let many = found.len() > DETAILED;
    if many {
        found.sort_by_cached_key(|sym| (std::cmp::Reverse(sites(graph, *sym).len()), *sym));
    }
    let detailed = found.len().min(if many { DETAILED_OF_MANY } else { DETAILED });
    let request = &if many {
        Request {
            callers_depth: request.callers_depth.or(Some(1)),
            max_sites: request.max_sites.or(Some(SITES_OF_MANY)),
            ..*request
        }
    } else {
        *request
    };
    let listed: Vec<String> = found[detailed..]
        .iter()
        .map(|sym| {
            let uses = sites(graph, *sym).len();
            format!("{} {} ({uses} uses)", graph.qualified_name(*sym), super::sites::span(graph, *sym))
        })
        .collect();
    answer.also_declared = listed;
    answer.also_declared_omitted = cap(&mut answer.also_declared, LISTED);
    for &sym in &found[..detailed] {
        answer.symbols.push(symbol_usages(graph, sym, request));
    }
    if let Some(&first) = found.first() {
        let loose = graph.unlinked.get(graph.name(first));
        answer.same_name_uses_not_linked = loose.map_or(0, Vec::len);
        // A few are worth a look; a common name such as `get` has thousands.
        if let Some(loose) = loose.filter(|loose| loose.len() <= 12) {
            answer.not_linked_at = loose
                .iter()
                .map(|(file, reference)| {
                    let file = &graph.files[*file as usize];
                    format!("{}:{}", file.path, file.facts.references[*reference as usize].line)
                })
                .collect();
        }
    }
    answer
}

fn symbol_usages(graph: &Graph, sym: Sym, request: &Request<'_>) -> SymbolUsages {
    let keep = |site: &Site| {
        let file = &graph.files[site.file as usize];
        let test = file.test || site.within.is_some_and(|within| graph.is_test(within));
        (request.tests || !test)
            && request.used_in.is_none_or(|path| in_path(&file.path, &path.replace('\\', "/")))
            && (request.roles.is_empty() || request.roles.contains(&site.role))
    };
    let mut uses = sites(graph, sym);
    uses.retain(keep);
    let mut counts = BTreeMap::new();
    for site in &uses {
        *counts.entry(site.role).or_insert(0) += 1;
    }
    // What runs, builds or changes the symbol tells more than another mention of its type.
    uses.sort_by_key(|site| {
        let test = graph.files[site.file as usize].test || site.within.is_some_and(|within| graph.is_test(within));
        (test, site.confidence, site.role, site.file, site.line)
    });
    let uses_omitted = cap(&mut uses, request.max_sites.unwrap_or(DEFAULT_SITES));

    let mut implemented_by: Vec<String> =
        graph.implementations(sym).iter().map(|member| label(graph, *member)).collect();
    let implemented_by_omitted = cap(&mut implemented_by, IMPLEMENTATIONS);
    let mut members: Vec<String> = Vec::new();
    if graph.symbol(sym).kind.is_type() {
        members.extend(graph.members(sym).iter().map(|member| {
            let symbol = graph.symbol(*member);
            let home = if graph.file(*member).path == graph.file(sym).path {
                symbol.name_line.to_string()
            } else {
                format!("{}:{}", graph.file(*member).path, symbol.name_line)
            };
            format!("{home} {}", symbol.signature)
        }));
    }
    let members_omitted = cap(&mut members, MEMBERS);
    let (callers, callers_cut) = callers(graph, sym, request);
    SymbolUsages {
        declared: declared(graph, sym),
        implements: graph.implements(sym).map(|base| label(graph, base)),
        implemented_by,
        implemented_by_omitted,
        members,
        members_omitted,
        counts,
        used_by: group(graph, &uses),
        uses_omitted,
        callers,
        callers_cut,
    }
}

fn callers(graph: &Graph, sym: Sym, request: &Request<'_>) -> (Vec<CallerLevel>, bool) {
    let depth = request.callers_depth.unwrap_or(DEFAULT_CALLERS_DEPTH);
    if depth < 2 {
        return (Vec::new(), false);
    }
    let limits = ReachLimits { depth, symbols: CALLERS };
    let reached = walk(graph, &[sym], limits, true, |graph, sym| {
        let mut steps = users(graph, sym, true);
        steps.retain(|step| request.tests || !graph.is_test(step.to));
        steps
    });
    let mut levels: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for caller in &reached.order {
        // The first level is `used_by`, with more detail.
        let Some((distance @ 2.., Some((called, step)))) = reached.steps.get(caller) else { continue };
        let line = step.edge.map_or(graph.symbol(*caller).name_line, |edge| graph.reference(edge).line);
        levels.entry(*distance).or_default().push(format!(
            "{} {}:{line} -> {}",
            graph.short_name(*caller),
            graph.file(*caller).path,
            graph.short_name(*called),
        ));
    }
    let levels = levels.into_iter().map(|(distance, callers)| CallerLevel { distance, callers }).collect();
    (levels, reached.cut)
}
