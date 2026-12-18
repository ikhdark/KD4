use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use super::Edge;
use super::Inputs;
use super::join_local;
use super::Kind;
use super::Manifest;
use super::MAX_INPUTS;
use super::MAX_TARGETS;
use super::relative;
use super::super::bounded_entries;
use super::super::is_absent;
use super::super::MAX_SOURCE;
use super::super::ordinary;
use super::super::plain_name;
use super::Target;
use super::Unit;
use super::valid_edition;
use super::within;

// Cargo declares an implicit feature for an optional dependency unless a
// dep: reference deliberately hides it. An explicit local feature of the
// same name takes precedence. Native all-features artifacts must contain
// exactly the resulting feature names, not only the manifest table keys.
pub(super) fn features(
    deps: &BTreeMap<String, Edge>,
    declared: &BTreeMap<String, Vec<String>>,
) -> Option<BTreeMap<String, Vec<String>>> {
    let mut complete = declared.clone();
    let hidden: BTreeSet<_> = declared
        .values()
        .flatten()
        .filter_map(|feature| feature.strip_prefix("dep:"))
        .collect();
    for (alias, edge) in deps {
        if edge.optional && !hidden.contains(alias.as_str()) {
            complete
                .entry(alias.clone())
                .or_insert_with(|| vec![format!("dep:{alias}")]);
        }
    }
    for feature in complete.values().flatten() {
        if let Some(alias) = feature.strip_prefix("dep:") {
            if !deps.get(alias)?.optional {
                return None;
            }
        } else if let Some((alias, forwarded)) = feature.split_once('/') {
            let alias = alias.strip_suffix('?').unwrap_or(alias);
            if !deps.contains_key(alias) || forwarded.is_empty() || forwarded.contains('/') {
                return None;
            }
        } else if !complete.contains_key(feature) {
            return None;
        }
    }
    let active = activated_optional(&complete, complete.keys().map(String::as_str))?;
    deps.iter()
        .all(|(alias, edge)| !edge.optional || active.contains(alias.as_str()))
        .then_some(())?;
    Some(complete)
}

// A target built whenever ALL its required features are active may refer
// to optional crates that those features activate. Weak dep?/feature
// forwarding can't activate a missing package.
pub(super) fn activated_optional<'a>(
    features: &'a BTreeMap<String, Vec<String>>,
    roots: impl IntoIterator<Item = &'a str>,
) -> Option<BTreeSet<&'a str>> {
    let mut visited = BTreeSet::new();
    let mut active = BTreeSet::new();
    let mut pending: Vec<_> = roots.into_iter().collect();
    while let Some(name) = pending.pop() {
        if !visited.insert(name) {
            continue;
        }
        for feature in features.get(name)? {
            if let Some(alias) = feature.strip_prefix("dep:") {
                active.insert(alias);
            } else if let Some((alias, _)) = feature.split_once('/') {
                if !alias.ends_with('?') {
                    active.insert(alias);
                }
            } else {
                pending.push(feature.as_str());
            }
        }
    }
    Some(active)
}

pub(super) fn targets(
    dir: &Path,
    member: &Manifest,
    edition: &str,
    features: &BTreeMap<String, Vec<String>>,
) -> Option<Vec<Unit>> {
    let package = member.package.as_ref()?;
    let mut units = BTreeMap::new();
    let lib_src = dir.join(super::super::LIB);
    if let Some(spec) = &member.lib {
        let name = package.name.replace('-', "_");
        let lib = explicit_target(
            dir,
            Kind::Lib,
            spec,
            Some((&name, &lib_src)),
            edition,
            features,
        )?;
        units.insert((lib.kind, lib.name.clone()), lib);
    } else if package.autolib != Some(false) && !is_absent(&lib_src)? {
        let lib = Unit {
            kind: Kind::Lib,
            name: package.name.replace('-', "_"),
            src: lib_src,
            edition: edition.into(),
            required_features: Vec::new(),
        };
        units.insert((lib.kind, lib.name.clone()), lib);
    }
    for (kind, specs, auto, auto_dir) in [
        (
            Kind::Bin,
            &member.bin,
            package.autobins != Some(false),
            "src/bin",
        ),
        (
            Kind::Example,
            &member.example,
            package.autoexamples != Some(false),
            "examples",
        ),
    ] {
        let mut inferred = BTreeMap::new();
        // Explicit targets may use Cargo's ordinary inferred path/name.
        if auto
            || specs
                .iter()
                .any(|spec| spec.path.is_none() || spec.name.is_none())
        {
            if kind == Kind::Bin && !is_absent(&dir.join(super::super::BIN))? {
                inferred.insert(package.name.clone(), dir.join(super::super::BIN));
            }
            read_auto_targets(&dir.join(auto_dir), &mut inferred)?;
        }
        let mut explicit_paths = BTreeSet::new();
        for spec in specs {
            let fallback = spec
                .name
                .as_ref()
                .and_then(|name| inferred.get_key_value(name))
                .map(|(name, path)| (name.as_str(), path.as_path()));
            let unit = explicit_target(dir, kind, spec, fallback, edition, features)?;
            if !explicit_paths.insert(unit.src.clone())
                || units.insert((kind, unit.name.clone()), unit).is_some()
            {
                return None;
            }
        }
        if auto {
            for (name, src) in inferred {
                if !explicit_paths.contains(&src) && !units.contains_key(&(kind, name.clone())) {
                    units.insert(
                        (kind, name.clone()),
                        Unit {
                            kind,
                            name,
                            src,
                            edition: edition.into(),
                            required_features: Vec::new(),
                        },
                    );
                }
            }
        }
    }
    (units.len() <= MAX_TARGETS).then(|| units.into_values().collect())
}

fn explicit_target(
    dir: &Path,
    kind: Kind,
    spec: &Target,
    fallback: Option<(&str, &Path)>,
    edition: &str,
    features: &BTreeMap<String, Vec<String>>,
) -> Option<Unit> {
    if (kind == Kind::Lib && !spec.required_features.is_empty())
        || spec.proc_macro
        || spec
            .crate_type
            .as_ref()
            .is_some_and(|types| types != &[kind.crate_type()])
        || !spec
            .required_features
            .iter()
            .all(|feature| features.contains_key(feature))
    {
        return None;
    }
    let name = spec.name.as_deref().or(fallback.map(|(name, _)| name))?;
    let edition = spec.edition.as_deref().unwrap_or(edition);
    if !plain_name(name) || !valid_edition(edition) {
        return None;
    }
    let src = match &spec.path {
        Some(path) => join_local(dir, path)?,
        None => fallback?.1.to_path_buf(),
    };
    if !within(dir, &src) || src.extension().is_none_or(|extension| extension != "rs") {
        return None;
    }
    Some(Unit {
        kind,
        name: name.into(),
        src,
        edition: edition.into(),
        required_features: spec.required_features.clone(),
    })
}

fn read_auto_targets(dir: &Path, targets: &mut BTreeMap<String, PathBuf>) -> Option<()> {
    if is_absent(dir)? {
        return Some(());
    }
    ordinary(dir, true)?;
    for path in bounded_entries(dir)? {
        let file = path.file_name()?.to_str()?;
        let (name, src) = if let Some(name) = file.strip_suffix(".rs") {
            (name, path.clone())
        } else if std::fs::symlink_metadata(&path).ok()?.is_dir()
            && !is_absent(&path.join("main.rs"))?
        {
            (file, path.join("main.rs"))
        } else {
            continue;
        };
        if !plain_name(name) || targets.insert(name.into(), src).is_some() {
            return None;
        }
    }
    Some(())
}

pub(super) fn visit_modules(
    root: &Path,
    (src, module_dir): (&Path, &Path),
    files: &mut Inputs,
    rust_inputs: &mut BTreeSet<String>,
    deadline: Instant,
    visited: &mut BTreeSet<(PathBuf, PathBuf)>,
    unavailable_externs: &BTreeSet<String>,
) -> Option<()> {
    if visited.len() >= MAX_INPUTS || !visited.insert((src.to_path_buf(), module_dir.to_path_buf()))
    {
        return None;
    }
    let code = std::str::from_utf8(files.read(root, src, MAX_SOURCE)?).ok()?;
    let modules = super::super::workspace_modules(code, deadline, unavailable_externs)?;
    rust_inputs.insert(relative(root, src)?);
    for chain in modules {
        let next_dir = chain
            .iter()
            .fold(module_dir.to_path_buf(), |base, name| base.join(name));
        let flat = next_dir.with_extension("rs");
        let nested = next_dir.join("mod.rs");
        let src = match (is_absent(&flat)?, is_absent(&nested)?) {
            (false, true) => flat,
            (true, false) => nested,
            _ => return None,
        };
        visit_modules(
            root,
            (&src, &next_dir),
            files,
            rust_inputs,
            deadline,
            visited,
            unavailable_externs,
        )?;
    }
    Some(())
}
