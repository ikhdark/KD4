//! Derive affected identities from this operation's verified before/after bytes.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use regex::Regex;

use super::inventory::Kind;
use super::inventory::Transition;
use super::relative_path;

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_TRANSITIONS: usize = 128;

pub(super) struct Impact {
    pub transitions: Vec<Transition>,
    pub projected: BTreeMap<String, Option<String>>,
    pub diagnostics: Vec<String>,
}

pub(super) fn derive(root: &Path, action: &ApplyPatchAction) -> Result<Impact, &'static str> {
    if action.changes().len() > super::FILE_LIMIT {
        return Err("submitted endpoint count exceeds the reconciliation budget");
    }
    let args = codex_apply_patch::parse_patch(&action.patch)
        .map_err(|_| "cannot recover the verified operation endpoints")?;
    let mut endpoints = BTreeSet::new();
    for hunk in &args.hunks {
        let source = hunk
            .resolve_path(&action.cwd)
            .map_err(|_| "invalid source path")?;
        let Some(source) = relative_path(root, &source) else {
            return Err("an operation endpoint is outside the selected checkout");
        };
        if !endpoints.insert(super::path_key(&source)) {
            return Err("overlapping operation endpoints have no independent projection");
        }
        if let codex_apply_patch::Hunk::UpdateFile {
            move_path: Some(dest),
            ..
        } = hunk
        {
            let dest = action
                .cwd
                .join(dest.to_str().ok_or("non-Unicode move path")?)
                .map_err(|_| "invalid move destination")?;
            let dest =
                relative_path(root, &dest).ok_or("move destination is outside the checkout")?;
            if !endpoints.insert(super::path_key(&dest)) {
                return Err("overlapping move endpoints have no independent projection");
            }
        }
    }
    let mut impact = Impact {
        transitions: Vec::new(),
        projected: BTreeMap::new(),
        diagnostics: Vec::new(),
    };
    let mut added = BTreeMap::<&str, Vec<String>>::new();
    let mut deleted = BTreeMap::<&str, Vec<String>>::new();
    let mut bytes = 0usize;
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
        if bytes > MAX_BYTES {
            return Err("submitted preimages/postimages exceed the reconciliation byte budget");
        }
        if let ApplyPatchFileChange::Update {
            move_path: Some(dest),
            ..
        } = change
        {
            let dest_path =
                relative_path(root, dest).ok_or("move destination is outside the checkout")?;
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
            declaration_changes(&path, old, new, &mut impact);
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
                    declaration_changes(&path, content, "", &mut impact);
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

fn declaration_changes(path: &str, old: &str, new: &str, impact: &mut Impact) {
    // Lexical locators are evidence for a diagnostic, not proof of binding or
    // permission to rename another file's identifiers.
    static DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?m)^[\t ]*(?:(?:pub(?:\([^)\r\n]*\))?|export|default|declare|async|unsafe|static|abstract|public|private|protected|final|extern|open|override)[\t ]+)*(?:fn|function|class|def|struct|enum|trait|interface|type|impl|const|mod|record|protocol|union)[\t ]+([A-Za-z_][A-Za-z_0-9]*)[^\r\n{;]*"
    ).expect("valid declaration pattern")
    });
    static DEFAULT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?mi)^[\t ]*(?:["']?(default(?:[_-]?(?:path|location|dir|directory|root|file|home|config|destination|output|workspace|target))[A-Za-z0-9_-]*)["']?[\t ]*[:=][\t ]*|.*?\b(default_value)[\t ]*\([\t ]*)["']([^"'\r\n]+)["']"#
    ).expect("valid default pattern")
    });

    let declarations = |source: &str| -> BTreeMap<String, Vec<String>> {
        let mut map = BTreeMap::<String, Vec<String>>::new();
        for capture in DECLARATION.captures_iter(source) {
            let line = capture[0].trim();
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
    let before = declarations(old);
    let after = declarations(new);
    for (key, values) in &before {
        if after.get(key) != Some(values) {
            impact.transitions.push(Transition {
                old: key.clone(),
                new: None,
                kind: Kind::Symbol,
                default_key: None,
            });
            impact.diagnostics.push(format!("{path}: declaration/interface {key} changed or disappeared; lexical matches do not prove semantic compatibility"));
        }
    }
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
