//! Owns what a pyproject.toml says about its package.

use toml::Table;
use toml::Value;

use super::Manifests;
use crate::package::Dependency;
use crate::package::DependencyKind;
use crate::package::Ecosystem;
use crate::package::Package;
use crate::package::join;
use crate::package::split;
use crate::tree::Tree;

pub(super) const NAME: &str = "pyproject.toml";

pub(super) fn read(tree: &Tree, manifests: &[String], found: &mut Manifests) {
    for path in manifests {
        match tree.text(path).and_then(|text| text.parse::<Table>().ok()) {
            // Without a project the file only configures tools, or holds one in a form of its own.
            Some(document) if document.contains_key("project") || document.get("tool").and_then(|tool| tool.get("poetry")).is_none() => {
                found.packages.extend(package(split(path).0, path, &document));
            }
            _ => found.unread.push(path.clone()),
        }
    }
}

fn strings(value: Option<&Value>) -> impl Iterator<Item = &str> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
}

fn package(directory: &str, manifest: &str, document: &Table) -> Option<Package> {
    let project = document.get("project")?;
    let sources = document.get("tool").and_then(|tool| tool.get("uv")?.get("sources")?.as_table());
    let mut dependencies = Vec::new();
    let mut add = |specifiers: Vec<&str>, kind, is_optional| {
        for specifier in specifiers {
            let Some((name, requirement)) = parse(specifier) else { continue };
            let source = sources.and_then(|sources| {
                let wanted = Ecosystem::Python.key(name);
                sources.iter().find(|(key, _)| Ecosystem::Python.key(key) == wanted)
            });
            dependencies.push(Dependency {
                name: name.to_owned(),
                code_name: Ecosystem::Python.code_name(name),
                kind,
                requirement,
                is_inherited: false,
                is_optional,
                features: Vec::new(),
                directory: source.and_then(|(_, source)| source.get("path")?.as_str()).map(|path| join(directory, path)),
            });
        }
    };
    add(strings(project.get("dependencies")).collect(), DependencyKind::Normal, false);
    for (_, extra) in project.get("optional-dependencies").and_then(Value::as_table).into_iter().flatten() {
        add(strings(Some(extra)).collect(), DependencyKind::Normal, true);
    }
    add(strings(document.get("build-system").and_then(|build| build.get("requires"))).collect(), DependencyKind::Build, false);
    for (_, group) in document.get("dependency-groups").and_then(Value::as_table).into_iter().flatten() {
        add(strings(Some(group)).collect(), DependencyKind::Development, false);
    }
    let name = project.get("name")?.as_str()?.to_owned();
    Some(Package {
        library: Some(Ecosystem::Python.code_name(&name)),
        name,
        directory: directory.to_owned(),
        manifest: manifest.to_owned(),
        ecosystem: Ecosystem::Python,
        version: project.get("version").and_then(Value::as_str).map(str::to_owned),
        programs: project.get("scripts").and_then(Value::as_table).into_iter().flatten().map(|(name, _)| name.clone()).collect(),
        dependencies,
        workspace: None,
    })
}

/// The name of a dependency specifier, and its requirement without extras and markers.
fn parse(specifier: &str) -> Option<(&str, Option<String>)> {
    let specifier = specifier.split(';').next()?.trim();
    let end = specifier.find(|letter: char| !(letter.is_ascii_alphanumeric() || "-_.".contains(letter))).unwrap_or(specifier.len());
    let (name, rest) = specifier.split_at(end);
    let rest = rest.trim_start();
    let rest = if rest.starts_with('[') { rest.split_once(']').map_or("", |(_, rest)| rest) } else { rest };
    let rest = rest.trim().trim_start_matches('(').trim_end_matches(')');
    (!name.is_empty()).then(|| (name, (!rest.is_empty()).then(|| rest.to_owned())))
}
