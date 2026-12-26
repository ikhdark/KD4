//! Derive affected identities from this operation's verified before/after bytes.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::Instant;

use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use regex::Regex;

use super::inventory::Kind;
use super::inventory::Transition;
use super::relative_path;

const CONSUMERS_NOT_VALIDATED: &str = "affected consumers are not validated";

const MAX_BYTES: usize = 8 * 1024 * 1024;
const OUTSIDE_MOVE: &str = "move destination is outside the checkout";
const MAX_TRANSITIONS: usize = 128;

/// Keep the large-image allowance local to in-place JS. A workspace
/// manifest may accompany its JS sources in the same bounded transaction;
/// it never inherits their per-image allowance.
fn large_js_sources(root: &Path, action: &ApplyPatchAction) -> Option<BTreeSet<String>> {
    let mut manifest = None;
    let mut sources = BTreeSet::new();
    for (endpoint, change) in action.changes() {
        if !matches!(change, ApplyPatchFileChange::Update { move_path: None, .. }) {
            return None;
        }
        let path = relative_path(root, endpoint)?;
        if super::inventory::is_js_source(&path) {
            sources.insert(path);
        } else if Path::new(&path).file_name()?.eq_ignore_ascii_case("patch-workspace.json")
            && manifest.is_none()
        {
            manifest = Some(path);
        } else {
            return None;
        }
    }
    if action.changes().len() > 1 {
        let workspace = manifest?;
        let directory = Path::new(&workspace).parent()?;
        if !sources.iter().all(|path| Path::new(path).starts_with(directory)) {
            return None;
        }
    }
    (!sources.is_empty()).then_some(sources)
}

#[derive(Default)]
pub(super) struct Impact {
    pub transitions: Vec<Transition>,
    pub scope: super::inventory::SourceScope,
    pub gap: Option<super::CoverageGap>,
    pub projected: BTreeMap<String, Option<String>>,
    pub diagnostics: Vec<String>,
    pub rust_consumers: BTreeSet<String>,
    pub omitted_names: bool,
}

pub(super) fn derive(root: &Path, action: &ApplyPatchAction, managed: bool) -> Result<Impact, &'static str> {
    super::check_endpoint_count(action.changes().len())?;
    let args = codex_apply_patch::parse_patch(&action.patch)
        .map_err(|_| "cannot recover the verified operation endpoints")?;
    let mut endpoints = BTreeSet::new();
    let case = super::inventory::CaseKeys::new(root);
    for hunk in &args.hunks {
        let source = hunk
            .resolve_path(&action.cwd)
            .map_err(|_| "invalid source path")?;
        let Some(source) = relative_path(root, &source) else {
            return Err(super::OUTSIDE_CHECKOUT);
        };
        if !endpoints.insert(case.path(&source)) {
            return Err("overlapping operation endpoints have no independent projection");
        }
        if let Some(dest) = super::move_destination(hunk, &action.cwd)? {
            let dest =
                relative_path(root, &dest).ok_or(OUTSIDE_MOVE)?;
            if !endpoints.insert(case.path(&dest)) {
                return Err("overlapping move endpoints have no independent projection");
            }
        }
    }
    let mut impact = Impact::default();
    let mut added = BTreeMap::<&str, Vec<String>>::new();
    let mut deleted = BTreeMap::<&str, Vec<String>>::new();
    if managed {
        impact.scope.large_js = large_js_sources(root, action).unwrap_or_default();
    }
    impact.scope.checkout_census = true;
    let generated = super::inventory::GENERATED_RESULTS;
    let requested = |path: &str| case.strip_prefix(path, generated).is_some();
    impact.scope.prune_results = !endpoints.iter().any(|path| requested(path))
        && !relative_path(root, &action.cwd).is_some_and(|path| requested(&path))
        && !action.revision_guards().iter().any(|guard| {
            guard.path.to_str().and_then(|path| action.cwd.join(path).ok())
                .and_then(|path| relative_path(root, &path)).is_some_and(|path| requested(&path))
        });
    let max_bytes = if !impact.scope.large_js.is_empty() {
        2 * super::inventory::LARGE_JS_IMAGE_LIMIT
    } else {
        MAX_BYTES
    };
    let mut bytes = 0usize;
    let declaration_deadline = Instant::now() + Duration::from_millis(500);
    for (source, change) in action.changes() {
        let path = relative_path(root, source).ok_or("cannot resolve operation source")?;
        let (old, new) = match change {
            ApplyPatchFileChange::Add { content } => {
                let old = action.destination_preimage(source);
                if old.is_none() {
                    added
                        .entry(content.as_str())
                        .or_default()
                        .push(path.clone());
                }
                (old, Some(content.as_str()))
            }
            ApplyPatchFileChange::Delete { content } => {
                deleted
                    .entry(content.as_str())
                    .or_default()
                    .push(path.clone());
                (Some(content.as_str()), None)
            }
            ApplyPatchFileChange::Update { new_content, .. } => (
                Some(
                    action
                        .update_preimage(source)
                        .ok_or("a verified update has no retained preimage")?,
                ),
                Some(new_content.as_ref()),
            ),
        };
        bytes = bytes
            .saturating_add(old.map_or(0, str::len))
            .saturating_add(new.map_or(0, str::len));
        if bytes > max_bytes {
            return Err("submitted preimages/postimages exceed the reconciliation byte budget");
        }
        if let ApplyPatchFileChange::Update {
            move_path: Some(dest),
            ..
        } = change
        {
            let dest_path =
                relative_path(root, dest).ok_or(OUTSIDE_MOVE)?;
            if action.destination_preimage(dest).is_some() {
                impact.diagnostics.push(format!("{dest_path}: move displaced existing content; destination interfaces require review"));
            }
            if !super::inventory::is_historical(&path) {
                let replacement =
                    (!super::inventory::is_historical(&dest_path)).then(|| dest_path.clone());
                impact.transitions.push(Transition {
                    old: path.clone(),
                    new: replacement,
                    kind: Kind::Path,
                    default_key: None,
                });
            }
            impact.projected.insert(path.clone(), None);
            impact.projected.insert(dest_path, new.map(str::to_owned));
        } else {
            if old != new {
                impact
                    .projected
                    .insert(path.clone(), new.map(str::to_owned));
            }
        }
        if !super::inventory::is_historical(&path)
            && let (Some(old), Some(new)) = (old, new)
            && old != new
        {
            // Only an in-place edit can later prove net restoration. Include
            // changed names in the reference inventory regardless of project type.
            let in_place = managed && matches!(change,
                ApplyPatchFileChange::Update { move_path: None, .. });
            declaration_changes(
                &path, old, new, declaration_deadline, in_place, &mut impact,
            );
        }
    }
    for (content, old) in deleted {
        let destinations = added.get(content).map_or(&[][..], Vec::as_slice);
        let unique = match (old.as_slice(), destinations) {
            ([_], [dest])
                if !content.trim().is_empty() && !super::inventory::is_historical(dest) =>
            {
                Some(dest)
            }
            _ => None,
        };
        for path in old {
            if !super::inventory::is_historical(&path) {
                if unique.is_none() {
                    // A dangling reference can be proven, but its new destination cannot.
                    declaration_changes(&path, content, "", declaration_deadline, false, &mut impact);
                }
                impact.transitions.push(Transition {
                    old: path,
                    new: unique.cloned(),
                    kind: Kind::Path,
                    default_key: None,
                });
            }
        }
    }
    // A large declaration change can exhaust the advisory spelling census.
    // Keep the original bounds and withhold generated edits, but still bind
    // the native endpoints, actionable references and diagnostic contracts.
    let declared = impact.transitions.len();
    if declared > super::inventory::TRANSITION_LIMIT {
        impact.transitions.retain(|change| !change.name_only());
        if impact.transitions.len() != declared {
            impact.omitted_names = true;
            let reason = "affected names exceed the reference inventory bound; lexical consumer coverage is incomplete";
            impact.gap.get_or_insert_with(|| super::CoverageGap::new(reason));
            impact.diagnostics.push(reason.into());
        }
    }
    if impact.transitions.len() > MAX_TRANSITIONS {
        return Err("affected identifier count exceeds the reconciliation budget");
    }
    impact
        .transitions
        .sort_by(|a, b| a.old.cmp(&b.old).then_with(|| a.new.cmp(&b.new)));
    impact.diagnostics.sort_unstable();
    impact.diagnostics.dedup();
    if impact.diagnostics.len() > 24 {
        let omitted = impact.diagnostics.len() - 24;
        impact.diagnostics.truncate(24);
        impact.diagnostics.push(format!(
            "{omitted} additional declaration changes require review"
        ));
    }
    Ok(impact)
}

/// A restored operation must also preserve the fallback lexical census and
/// default declarations. Strict binding comparison is required for files
/// that originally incurred a native Rust interface obligation.
pub(super) fn no_net_declaration_change(
    path: &str,
    before: &str,
    current: &str,
    deadline: Instant,
    rust_consumer: bool,
) -> bool {
    if before == current {
        return true;
    }
    if rust_consumer && !super::rust_interfaces::restored(before, current, deadline) {
        return false;
    }
    let mut impact = Impact::default();
    declaration_changes(path, before, current, deadline, false, &mut impact);
    impact.diagnostics.is_empty() && impact.transitions.is_empty()
}

/// Split off the leading and trailing lines both texts share. Returns those
/// two spans, then each text's remaining whole lines.
fn changed_lines<'a>(old: &'a str, new: &'a str) -> ([&'a str; 2], &'a str, &'a str) {
    let same = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
    let head = old.as_bytes()[..same].iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1);
    let (old_rest, new_rest) = (&old[head..], &new[head..]);
    let same = old_rest.bytes().rev().zip(new_rest.bytes().rev()).take_while(|(a, b)| a == b).count();
    // The tail starts after a line break inside the shared suffix. That break
    // stays with the changed lines, which therefore end on a whole line.
    let tail = old_rest.as_bytes()[old_rest.len() - same..].iter()
        .position(|byte| *byte == b'\n').map_or(0, |at| same - at - 1);
    (
        [&old[..head], &old_rest[old_rest.len() - tail..]],
        &old_rest[..old_rest.len() - tail],
        &new_rest[..new_rest.len() - tail],
    )
}

fn declaration_changes(
    path: &str,
    old: &str,
    new: &str,
    declaration_deadline: Instant,
    in_place: bool,
    impact: &mut Impact,
) {
    let mut affected_names = BTreeSet::new();
    if Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
    {
        match super::rust_interfaces::changed(old, new, declaration_deadline) {
            Ok(changes) => {
                if in_place && !changes.is_empty() && !new.is_empty() {
                    impact.rust_consumers.insert(path.to_owned());
                }
                for change in changes {
                    if let Some(name) = change.name {
                        affected_names.insert(name);
                    }
                    let action = if change.removed { "removed" } else { "changed" };
                    impact.diagnostics.push(format!(
                        "{path}: Rust interface {} {action}; {CONSUMERS_NOT_VALIDATED}{}",
                        change.identity, change.macro_hint.as_deref().unwrap_or_default(),
                    ));
                }
            }
            Err(reason) => {
                impact.gap.get_or_insert_with(|| super::CoverageGap::new(reason));
                impact.diagnostics.push(format!(
                    "{path}: Rust interface coverage unavailable: {reason}; {CONSUMERS_NOT_VALIDATED}",
                ));
            }
        }
    }
    // Lexical locators are evidence for a diagnostic, not proof of binding or
    // permission to rename another file's identifiers.
    static DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?m)^[\t ]*(?:(?:pub(?:\([^)\r\n]*\))?|export|default|declare|async|unsafe|static|abstract|public|private|protected|final|extern|open|override)[\t ]+)*(?:fn|function|class|def|struct|enum|trait|interface|type|impl|const|mod|record|protocol|union)[\t ]+([A-Za-z_][A-Za-z_0-9]*)[^\r\n{;]*"
    ).unwrap_or_else(|error| panic!("valid declaration pattern: {error:?}"))
    });
    static DEFAULT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?mi)^[\t ]*(?:["']?(default(?:[_-]?(?:path|location|dir|directory|root|file|home|config|destination|output|workspace|target))[A-Za-z0-9_-]*)["']?[\t ]*[:=][\t ]*|.*?\b(default_value)[\t ]*\([\t ]*)["']([^"'\r\n]+)["']"#
    ).unwrap_or_else(|error| panic!("valid default pattern: {error:?}"))
    });

    let javascript = super::inventory::is_js_source(path)
        || Path::new(path).extension().is_some_and(|extension| {
            ["jsx", "ts", "tsx", "mts", "cts"].iter().any(|kind| extension.eq_ignore_ascii_case(kind))
        });
    let declarations = |source: &str| -> BTreeMap<String, Vec<String>> {
        let mut map = BTreeMap::<String, Vec<String>>::new();
        for capture in DECLARATION.captures_iter(source) {
            let line = capture[0].trim();
            // An indented, unexported JavaScript `const` is scoped to its
            // block. No other file can name it, so it is not an interface.
            if javascript && capture[0].starts_with(['\t', ' '])
                && line.strip_prefix("const").is_some_and(|rest| rest.starts_with(['\t', ' ']))
            {
                continue;
            }
            // An '=' on the same line can be a changed initializer, not a
            // changed interface. Avoid treating its value as a signature.
            let signature = if line.contains("const ") {
                line.split_once('=').map_or(line, |(head, _)| head)
            } else {
                line
            };
            map.entry(capture[1].to_owned())
                .or_default()
                .push(signature.split_whitespace().collect::<Vec<_>>().join(" "));
        }
        for signatures in map.values_mut() {
            signatures.sort_unstable();
        }
        map
    };
    // Both patterns match within one line, so the shared leading and trailing
    // lines contribute equally to each side. Most edits are settled by the
    // changed lines alone; a bundle need not be searched twice for them.
    let (shared, old_changed, new_changed) = changed_lines(old, new);
    let mut before = declarations(old_changed);
    let mut after = declarations(new_changed);
    // An added name can also be declared in the shared text, where the edit
    // changes its set of declarations. Only then compare the whole files.
    if after.keys().any(|key| !before.contains_key(key) && shared.iter().any(|text| text.contains(key.as_str()))) {
        before = declarations(old);
        after = declarations(new);
    }
    for (key, values) in &before {
        if after.get(key) != Some(values) && affected_names.insert(key.clone()) {
            impact.diagnostics.push(format!("{path}: declaration/interface {key} changed or disappeared; lexical matches do not prove semantic compatibility"));
        }
    }
    impact.transitions.extend(affected_names.into_iter().map(|old| Transition {
        old, new: None, kind: Kind::Symbol, default_key: None,
    }));
    let defaults = |source: &str| -> BTreeMap<String, BTreeSet<String>> {
        let mut map = BTreeMap::<String, BTreeSet<String>>::new();
        for capture in DEFAULT.captures_iter(source) {
            if let Some(key) = capture.get(1).or_else(|| capture.get(2)) {
                map.entry(key.as_str().to_ascii_lowercase())
                    .or_default()
                    .insert(capture[3].to_owned());
            }
        }
        map
    };
    // Equal defaults in the changed lines are equal in the files. Otherwise the
    // shared text can hold the same value, so whole files decide what is gone.
    if defaults(old_changed) == defaults(new_changed) {
        return;
    }
    let before = defaults(old);
    let after = defaults(new);
    for (key, values) in before {
        let remaining = after.get(&key);
        let replacement = remaining.and_then(|set| {
            (values.len() == 1 && set.len() == 1)
                .then(|| set.first().cloned())
                .flatten()
        });
        for value in values {
            if remaining.is_none_or(|set| !set.contains(&value)) {
                impact.transitions.push(Transition {
                    old: value,
                    new: replacement.clone(),
                    kind: Kind::Default,
                    default_key: Some(key.clone()),
                });
            }
        }
    }
}
