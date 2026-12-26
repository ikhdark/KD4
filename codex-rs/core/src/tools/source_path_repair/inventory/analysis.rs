use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;

use super::super::Replacement;
use super::filesystem::guarded_metadata;
use super::references::{Base, Patterns, is_markdown, named_defaults, qualified, references};
use super::{
    CaseKeys, Kind, MATCH_LIMIT, Notes, RelativeTargets, Transition, UNRELATED_PROBE_LIMIT, detail,
    replace_prefix, valid_path,
};

fn dirname(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn normalized(base: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    valid_path(&joined).then_some(joined)
}

fn relative(base: &str, path: &str, case: &CaseKeys<'_>) -> String {
    let base_key = case.path(base);
    let path_key = case.path(path);
    let base_len = base.split('/').filter(|part| !part.is_empty()).count();
    let path: Vec<_> = path.split('/').collect();
    let common = base_key.split('/').filter(|part| !part.is_empty())
        .zip(path_key.split('/'))
        .take_while(|(a, b)| a == b)
        .count();
    let parts: Vec<_> = std::iter::repeat_n("..", base_len - common)
        .chain(path[common..].iter().copied())
        .collect();
    if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    }
}

fn best_path<'a>(
    path: &str,
    transitions: &'a [Transition],
    case: &CaseKeys<'_>,
) -> Result<Option<(&'a Transition, usize)>, ()> {
    let mut best: Option<(&Transition, usize)> = None;
    let mut ambiguous = false;
    for item in transitions.iter().filter(|item| item.kind == Kind::Path) {
        let Some(offset) = case.strip_prefix(path, &item.old) else {
            continue;
        };
        if let Some((_, prior)) = best {
            if prior > offset {
                continue;
            }
            if prior == offset {
                ambiguous = true;
                continue;
            }
        }
        best = Some((item, offset));
        ambiguous = false;
    }
    if ambiguous { Err(()) } else { Ok(best) }
}

fn former_consumer(path: &str, transitions: &[Transition], case: &CaseKeys<'_>) -> Result<Option<String>, ()> {
    let mut best: Option<(usize, String)> = None;
    let mut ambiguous = false;
    for item in transitions.iter().filter(|item| item.kind == Kind::Path) {
        let Some(new) = &item.new else { continue };
        let Some(offset) = case.strip_prefix(path, new) else {
            continue;
        };
        if let Some((prior, _)) = &best {
            if *prior > offset {
                continue;
            }
            if *prior == offset {
                ambiguous = true;
                continue;
            }
        }
        best = Some((offset, replace_prefix(path, offset, &item.old)));
        ambiguous = false;
    }
    if ambiguous {
        Err(())
    } else {
        Ok(best
            .map(|(_, previous)| previous)
            .filter(|previous| case.path(dirname(previous)) != case.path(dirname(path))))
    }
}

fn path_part(value: &str) -> Option<&str> {
    if value.is_empty()
        || value.starts_with(['#', '/', '\\'])
        || value.contains(['\0', '$', '%', '?', '*', '"', '\'', '<', '>', '|'])
    {
        return None;
    }
    let mut path = value.split_once('#').map_or(value, |(path, _)| path);
    if let Some((before, after)) = path.split_once(':') {
        if before.len() == 1
            || !after
                .split(':')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return None;
        }
        path = before;
    }
    (!path.is_empty()).then_some(path)
}

fn spelling(new: &str, old: &str) -> String {
    let mut value = new.to_owned();
    if (old.starts_with("./") || old.starts_with(".\\")) && !value.starts_with('.') {
        value.insert_str(0, "./");
    }
    if old.ends_with(['/', '\\']) && !value.ends_with('/') {
        value.push('/');
    }
    if old.contains('\\') && !old.contains('/') {
        value.replace('/', "\\")
    } else {
        value
    }
}

fn token_boundary(source: &str, range: &Range<usize>, path: bool) -> bool {
    let word = |ch: char| ch.is_alphanumeric() || ch == '_' || (path && ch == '-');
    let before = source[..range.start].chars().next_back();
    let after = source[range.end..].chars().next();
    let extension = path && after == Some('.') && source[range.end + 1..].starts_with(word);
    !before.is_some_and(word) && !after.is_some_and(word) && !extension
}

pub(super) struct Unrelated<'a> {
    root: &'a Path,
    missing: BTreeMap<String, bool>,
    overflow: usize,
    notes: Notes,
}

impl<'a> Unrelated<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            missing: BTreeMap::new(),
            overflow: 0,
            notes: Notes::default(),
        }
    }

    fn check(&mut self, path: &str, source: &str, offset: usize, target: &str) {
        // Check only a definitively disjoint structured locator with an old
        // spelling inside it. Ignore arbitrary links and inconclusive errors.
        let lookup = target.to_owned();
        let missing = if let Some(missing) = self.missing.get(&lookup) {
            *missing
        } else if self.missing.len() == UNRELATED_PROBE_LIMIT {
            self.overflow += 1;
            return;
        } else {
            let missing = guarded_metadata(self.root, target)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            self.missing.insert(lookup, missing);
            missing
        };
        if missing {
            detail(
                path,
                source,
                offset,
                &format!("unrelated pre-existing missing target {target:?}"),
                &mut self.notes,
            );
        }
    }

    pub(super) fn finish(self) -> Vec<String> {
        let mut diagnostics = self.notes.finish();
        if self.overflow != 0 {
            diagnostics.push(format!(
                "{} additional disjoint locator(s) not probed (unrelated probe limit {})",
                self.overflow, UNRELATED_PROBE_LIMIT,
            ));
        }
        diagnostics
    }
}

fn coalesce(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut coalesced: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = coalesced.last_mut()
            && last.end >= range.start
        {
            last.end = last.end.max(range.end);
            continue;
        }
        coalesced.push(range);
    }
    coalesced
}

pub(super) fn analyze(
    (path, source): (&str, &str),
    (transitions, uncertain_dirs): (&[Transition], &BTreeSet<String>),
    patterns: &Patterns,
    projected: bool,
    relative_targets: &mut RelativeTargets<'_>,
    notes: &mut Notes,
    unrelated: &mut Unrelated<'_>,
) -> Vec<(Range<usize>, Replacement)> {
    let case = relative_targets.case;
    let former = match former_consumer(path, transitions, case) {
        Ok(former) => former,
        Err(()) => {
            notes.at(
                path,
                "ambiguous moved-consumer origin; relative references not rewritten",
            );
            return Vec::new();
        }
    };
    let mut refs = Vec::new();
    if !references(path, source, &mut refs) {
        notes.gap(path, "structured reference count exceeds analysis budget");
        return Vec::new();
    }

    let mut seen_paths = Vec::new();
    let mut seen_symbols = Vec::new();
    let mut seen_defaults = Vec::new();
    let mut changes = Vec::new();
    if is_markdown(path)
        && patterns
            .defaults
            .as_ref()
            .is_some_and(|pattern| pattern.is_match(source))
    {
        named_defaults(
            path,
            source,
            transitions,
            projected,
            &mut changes,
            &mut seen_defaults,
            notes,
        );
    }
    for reference in refs {
        let value = &source[reference.range.clone()];
        let locator = matches!(reference.base, Base::Root);
        if locator && qualified(value) {
            let mut matching = transitions
                .iter()
                .filter(|item| item.kind == Kind::Symbol && item.old == value);
            if let Some(item) = matching.next() {
                seen_symbols.push(reference.range.clone());
                if let Some(new) = &item.new
                    && qualified(new)
                    && matching.next().is_none()
                    && !projected
                {
                    if new != value {
                        changes.push((reference.range, new.clone()));
                    }
                } else {
                    detail(
                        path,
                        source,
                        reference.range.start,
                        "qualified symbol locator needs manual review",
                        notes,
                    );
                }
            }
            continue;
        }
        let Some(raw) = path_part(value) else {
            continue;
        };
        if raw.contains([' ', '\t']) && !raw.contains(['/', '\\', '.']) {
            continue;
        }
        let range = reference.range.start..reference.range.start + raw.len();
        let old_dir = former.as_deref().map_or_else(|| dirname(path), dirname);
        let relative_path = normalized(old_dir, raw);
        let root_path = normalized("", raw);
        let mut candidates = Vec::new();
        let mut ambiguous = false;
        let mut partial = false;
        for (is_relative, candidate) in [
            (false, root_path.as_deref()),
            (true, relative_path.as_deref()),
        ] {
            let allowed = match reference.base {
                Base::Root => !is_relative,
                Base::Relative => is_relative,
                Base::Either | Base::Unknown => true,
            };
            if !allowed {
                continue;
            }
            let Some(candidate) = candidate else { continue };
            partial |= uncertain_dirs.contains(&case.path(candidate));
            match best_path(candidate, transitions, case) {
                Ok(Some((item, offset))) => candidates.push((is_relative, candidate, item, offset)),
                Ok(None) => {}
                Err(()) => {
                    ambiguous = true;
                    seen_paths.push(range.clone());
                    detail(
                        path,
                        source,
                        range.start,
                        "multiple path transitions match this reference equally",
                        notes,
                    );
                }
            }
        }
        if ambiguous {
            continue;
        }
        if candidates.is_empty() {
            if partial {
                seen_paths.push(range.clone());
                detail(
                    path,
                    source,
                    range.start,
                    "directory reference may be affected by a partial or unproven move",
                    notes,
                );
            } else if former.is_some() && matches!(reference.base, Base::Relative) {
                // Unlike a spelling advisory, a checked relative locator has
                // a concrete obligation at the consumer's new location.
                seen_paths.push(range.clone());
                match normalized(dirname(path), raw).map(|target| relative_targets.exists(&target)) {
                    Some(Some(true)) => {}
                    Some(None) => notes.gap(path, "moved-consumer relative-target read budget exceeded"),
                    _ => detail(path, source, range.start,
                        "relative reference does not resolve from the moved consumer's new location", notes),
                }
            } else if former.is_none() {
                // Only recognized, single-base locators can override textual
                // fallback. In particular a shell invocation's cwd is unknown.
                let target = match reference.base {
                    Base::Root if !raw.contains([' ', '\t']) && raw.contains(['/', '\\', '.']) => {
                        root_path.as_deref()
                    }
                    Base::Relative => relative_path.as_deref(),
                    Base::Either if dirname(path).is_empty() => root_path.as_deref(),
                    _ => None,
                };
                if let Some(target) = target
                    && patterns.paths.as_ref().is_some_and(|pattern| {
                        pattern
                            .find_iter(raw)
                            .any(|candidate| token_boundary(raw, &candidate.range(), true))
                    })
                {
                    seen_paths.push(range.clone());
                    unrelated.check(path, source, range.start, target);
                }
            }
            continue;
        }
        seen_paths.push(range.clone());
        let (is_relative, candidate, item, offset) = candidates[0];
        if candidates.len() > 1 && candidates[1].1 != candidate {
            detail(
                path,
                source,
                range.start,
                "root and consumer-relative interpretations are both affected",
                notes,
            );
            continue;
        }
        if matches!(reference.base, Base::Unknown)
            || (matches!(reference.base, Base::Either) && !dirname(path).is_empty())
            || (locator && !raw.contains(['/', '\\', '.']))
        {
            detail(
                path,
                source,
                range.start,
                "path-like reference has no proven interpretation",
                notes,
            );
            continue;
        }
        let Some(new) = &item.new else {
            detail(
                path,
                source,
                range.start,
                "structured reference targets a removed path",
                notes,
            );
            continue;
        };
        let target = replace_prefix(candidate, offset, new);
        let replacement = if is_relative {
            relative(dirname(path), &target, case)
        } else {
            target
        };
        let replacement = spelling(&replacement, raw);
        if replacement == raw {
            continue;
        }
        if projected {
            detail(
                path,
                source,
                range.start,
                "submitted postimage still references the affected path",
                notes,
            );
        } else {
            changes.push((range, replacement));
        }
    }

    // Catch unstructured spellings without guessing what they resolve to.
    // Use a sorted interval census so occurrences inside a recognized path
    // (including its directory suffix) do not produce duplicate diagnostics.
    let mut count = 0;
    'literal_diagnostics: for (kind, matcher, recognized, message) in [
        (
            Kind::Path,
            &patterns.paths,
            seen_paths,
            "path spelling outside a recognized, unambiguous locator",
        ),
        (
            Kind::Symbol,
            &patterns.symbols,
            seen_symbols,
            "symbol spelling is not a unique qualified locator",
        ),
        (
            Kind::Default,
            &patterns.defaults,
            seen_defaults,
            "old default literal; confirm intended behavior",
        ),
    ] {
        let coalesced = coalesce(recognized);
        let Some(matcher) = matcher else { continue };
        for matched in matcher.find_iter(source) {
            count += 1;
            if count > MATCH_LIMIT {
                notes.gap(path, "literal match count exceeds analysis budget");
                // This census only supplies diagnostics. Its bound cannot
                // erase repairs proved by the complete structured pass above.
                break 'literal_diagnostics;
            }
            let range = matched.range();
            if kind != Kind::Default && !token_boundary(source, &range, kind == Kind::Path) {
                continue;
            }
            if kind == Kind::Path && !transitions.iter().any(|item| {
                item.kind == Kind::Path && case.matches_literal(matched.as_str(), &item.old)
            }) {
                continue;
            }
            let index = coalesced.partition_point(|seen| seen.end <= range.start);
            if coalesced
                .get(index)
                .is_some_and(|seen| seen.start <= range.start && seen.end >= range.end)
            {
                continue;
            }
            if kind == Kind::Symbol && !transitions.iter().any(|change| {
                change.kind == Kind::Symbol && change.new.is_some()
            }) {
                // A bare spelling is a review candidate, not a known broken reference.
                super::advisory_detail(path, source, range.start, message, notes);
            } else {
                detail(path, source, range.start, message, notes);
            }
        }
    }
    guarded_replacements(path, source, changes, notes)
}

fn guarded_replacements(
    path: &str,
    source: &str,
    mut changes: Vec<(Range<usize>, String)>,
    notes: &mut Notes,
) -> Vec<(Range<usize>, Replacement)> {
    changes.sort_unstable_by_key(|(range, _)| (range.start, range.end));
    changes.dedup();
    if changes
        .windows(2)
        .any(|pair| pair[0].0.end > pair[1].0.start)
    {
        notes.at(
            path,
            "overlapping interpretations; no automatic edit to this file",
        );
        return Vec::new();
    }
    if changes.len() > super::super::REPLACEMENT_LIMIT {
        notes.skip_repair(path, super::RepairBudgetLimit::ReferencesPerFile);
        return Vec::new();
    }
    // Group replacements by physical line. Match exactly one whole preimage
    // in the original bytes so the native patch never replaces another site.
    let mut groups: BTreeMap<(usize, usize), Vec<_>> = BTreeMap::new();
    for (range, replacement) in changes {
        let start = source[..range.start]
            .rfind('\n')
            .map_or(0, |offset| offset + 1);
        let end = source[range.end..]
            .find('\n')
            .map_or(source.len(), |offset| range.end + offset + 1);
        groups
            .entry((start, end))
            .or_default()
            .push((range, replacement));
    }
    let mut plan = Vec::new();
    for ((start, end), replacements) in groups {
        let from = &source[start..end];
        if from.len() > 4_096 || source.match_indices(from).take(2).count() != 1 {
            detail(
                path,
                source,
                start,
                "reference line has no bounded unique literal preimage",
                notes,
            );
            continue;
        }
        let mut to = String::new();
        let mut cursor = start;
        for (range, replacement) in replacements {
            to.push_str(&source[cursor..range.start]);
            to.push_str(&replacement);
            cursor = range.end;
        }
        to.push_str(&source[cursor..end]);
        plan.push((
            start..end,
            Replacement {
                from: from.into(),
                to,
                count: 1,
            },
        ));
    }
    plan
}
