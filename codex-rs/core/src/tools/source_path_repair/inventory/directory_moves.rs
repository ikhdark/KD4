//! Owns proving that a whole directory moved.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::Kind;
use super::TRANSITION_LIMIT;
use super::Transition;
use super::case_keys::CaseKeys;
use super::filesystem::Inventory;

pub(super) fn replace_prefix(path: &str, offset: usize, new: &str) -> String {
    if offset == path.len() {
        new.to_owned()
    } else {
        format!("{new}/{}", &path[offset..])
    }
}

#[derive(Default)]
pub(super) struct DirectoryTransitions {
    pub(super) proven: Vec<Transition>,
    pub(super) uncertain: BTreeSet<String>,
}

pub(super) fn directory_transitions(
    census: &Inventory,
    transitions: &[Transition],
    projected: &BTreeMap<String, Option<String>>,
    complete: bool,
    case: &CaseKeys<'_>,
) -> DirectoryTransitions {
    let mut result = DirectoryTransitions::default();
    let mut aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut endpoints = BTreeMap::new();
    if transitions.len() > TRANSITION_LIMIT {
        return result;
    }
    for item in transitions.iter().filter(|item| item.kind == Kind::Path) {
        let Some(new) = &item.new else { continue };
        if projected.get(&item.old) != Some(&None)
            || !projected.get(new).is_some_and(Option::is_some)
        {
            continue;
        }
        let mut a = item.old.as_str();
        let mut b = new.as_str();
        let from = case.path(a);
        if endpoints.insert(from.clone(), b.to_owned()).is_some() {
            endpoints.insert(from, String::new()); // Duplicate source evidence is ambiguous.
        }
        while let (Some((ad, leaf)), Some((bd, other))) = (a.rsplit_once('/'), b.rsplit_once('/')) {
            if case.path(ad) == case.path(bd) {
                break;
            }
            result.uncertain.insert(case.path(ad));
            if leaf != other {
                break;
            }
            if aliases.len() >= TRANSITION_LIMIT && !aliases.contains_key(ad) {
                break;
            }
            aliases
                .entry(ad.to_owned())
                .or_default()
                .insert(bd.to_owned());
            (a, b) = (ad, bd);
        }
    }
    for (origin, destinations) in aliases {
        if !complete || destinations.len() != 1 {
            continue;
        }
        let Some(destination) = destinations.into_iter().next() else {
            unreachable!("one destination");
        };
        let old = case.path(&origin);
        let new = case.path(&destination);
        if !census.directories.contains(&old)
            || census.all_entries.contains(&new)
            || new.starts_with(&format!("{old}/"))
        {
            continue;
        }
        let prefix = format!("{old}/");
        let mut has_file = false;
        let all_moving = census
            .all_entries
            .range(prefix.clone()..)
            .take_while(|entry| entry.starts_with(&prefix))
            .all(|entry| {
                if census.ignored.contains(entry) {
                    return false;
                }
                if census.directories.contains(entry) {
                    let child = format!("{entry}/");
                    return census
                        .all_entries
                        .range(child.clone()..)
                        .next()
                        .is_some_and(|path| path.starts_with(&child));
                }
                has_file = true;
                endpoints.get(entry).is_some_and(|target| {
                    let Some(offset) = case.strip_prefix(target, &destination) else { return false; };
                    offset != target.len()
                        && case.path(&replace_prefix(target, offset, &origin)) == *entry
                })
            });
        if all_moving && has_file {
            result.uncertain.remove(&old);
            if !transitions
                .iter()
                .any(|item| item.kind == Kind::Path && case.path(&item.old) == old)
            {
                result.proven.push(Transition {
                    old: origin,
                    new: Some(destination),
                    kind: Kind::Path,
                    default_key: None,
                });
            }
        }
    }
    result
}
