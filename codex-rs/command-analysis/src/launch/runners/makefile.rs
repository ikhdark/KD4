//! Reads what the targets of a Makefile run. Patterns, conditions and functions are not followed.

use super::recipes::joined_lines;
use codex_shell_command::launch::RecipeCommand;
use std::collections::BTreeMap;
use std::path::Path;

/// Targets that need each other. What lies deeper is not followed.
const MAX_DEPTH: usize = 8;

#[derive(Default)]
struct Makefile<'a> {
    first: Option<&'a str>,
    /// What each target depends on, and its lines.
    targets: BTreeMap<&'a str, (Vec<&'a str>, Vec<&'a str>)>,
    variables: BTreeMap<&'a str, &'a str>,
}

pub(super) fn commands(text: &str, folder: &Path, words: &[String]) -> Option<Vec<RecipeCommand>> {
    let mut file = parse(text);
    let mut wanted = Vec::new();
    for word in words {
        match word.split_once('=') {
            Some((name, value)) => { file.variables.insert(name, value); }
            None => wanted.push(word.as_str()),
        }
    }
    if wanted.is_empty() {
        wanted.push(file.first?);
    }
    let (mut lines, mut seen) = (Vec::new(), Vec::new());
    for target in wanted {
        file.targets.get(target)?;
        file.collect(target, &mut lines, &mut seen, 0);
    }
    let start = |line: String| {
        let argv = ["bash", "-c", line.trim_start_matches(['@', '-', '+']).trim()].map(str::to_owned).to_vec();
        RecipeCommand { folder: folder.to_path_buf(), argv }
    };
    Some(lines.into_iter().map(start).collect())
}

fn parse(text: &str) -> Makefile<'_> {
    let mut file = Makefile::default();
    let mut current: Vec<&str> = Vec::new();
    for line in text.lines() {
        if let Some(command) = line.strip_prefix('\t') {
            for target in &current {
                file.targets.entry(target).or_default().1.push(command);
            }
            continue;
        }
        let line = line.split(" #").next().unwrap_or(line).trim_end();
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let assignment = line.find('=').filter(|at| line.find(':').is_none_or(|colon| colon + 1 >= *at));
        if let Some(at) = assignment {
            let name = line[..at].trim_end_matches([':', '?', '+', '!']).trim();
            file.variables.insert(name.trim_start_matches("export ").trim(), line[at + 1..].trim());
            current.clear();
        } else if let Some((targets, needs)) = line.split_once(':') {
            current = targets.split_whitespace().collect();
            let needs = needs.trim_start_matches(':').split_whitespace().filter(|need| *need != "|").collect::<Vec<_>>();
            for target in &current {
                if file.first.is_none() && !target.starts_with('.') {
                    file.first = Some(target);
                }
                file.targets.entry(target).or_default().0.extend(&needs);
            }
        }
    }
    file
}

impl<'a> Makefile<'a> {
    fn collect(&self, target: &'a str, lines: &mut Vec<String>, seen: &mut Vec<&'a str>, depth: usize) {
        let Some((needs, own)) = self.targets.get(target).filter(|_| depth < MAX_DEPTH && !seen.contains(&target)) else {
            return;
        };
        seen.push(target);
        for need in needs {
            self.collect(need, lines, seen, depth + 1);
        }
        lines.extend(joined_lines(own).iter().map(|line| self.expanded(line, target)));
    }

    /// The line with its variables replaced. One that nobody sets is empty, as for `make` itself.
    fn expanded(&self, line: &str, target: &str) -> String {
        let mut line = line.replace("$(MAKE)", "make").replace("${MAKE}", "make").replace("$@", target);
        for _ in 0..MAX_DEPTH {
            let Some(start) = line.find("$(").or_else(|| line.find("${")) else { break };
            let close = if line[start..].starts_with("$(") { ')' } else { '}' };
            let Some(end) = line[start..].find(close).map(|end| start + end) else { break };
            let value = self.variables.get(&line[start + 2..end]).copied().unwrap_or_default().to_owned();
            line.replace_range(start..=end, &value);
        }
        line.replace("$$", "$")
    }
}
