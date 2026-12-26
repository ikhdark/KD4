//! Bind per-round consumer signals to sources linked to that exact target launch.
use super::identity::Identity;
use super::*;
use crate::assurance::CommandScope;
use crate::assurance::command_scope;
use crate::assurance::tool_name;
use std::path::Path;
use std::path::PathBuf;

/// Recheck the whole recipe, not just the edited paths, before using any source.
#[derive(Clone, Eq, PartialEq)]
pub struct VerifiedBinding {
    pub workdir: PathBuf,
    pub pins: Vec<Pin>,
    pub absent: Vec<String>,
    pub removed: Vec<String>,
    pub sources: BTreeMap<PathBuf, String>,
}

impl VerifiedBinding {
    pub fn absences_hold(&self) -> bool {
        absences_hold(&self.absent)
    }
}

pub(super) fn absences_hold(paths: &[String]) -> bool {
    paths.iter().all(|s| absent(Path::new(s)))
}

pub(super) fn absent(path: &Path) -> bool {
    path.is_absolute()
        && std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

impl Observation {
    pub(super) fn complete_stdout(&self) -> Option<&[u8]> {
        let bytes = self.stdout.as_deref()?;
        (!bytes.is_empty()
            && bytes.len() as u64 == self.stdout_bytes
            && hex::encode(sha2::Sha256::digest(bytes)) == self.stdout_sha256)
            .then_some(bytes)
    }
}

impl Binding {
    // Require actual output besides a successful status, argument echo or the
    // coverage counters themselves. Plain text needs no special envelope.
    pub(super) fn has_consumer(
        &self,
        case: &Case,
        report: Option<&Value>,
        text: Option<&str>,
    ) -> bool {
        let useful = |text: &str| {
            let text = text.trim();
            !["", "ok", "success", "passed", "true", "false", "0", "1"]
                .iter()
                .any(|status| text.eq_ignore_ascii_case(status))
                && !case.args.iter().any(|arg| arg == text)
        };
        let populated = |value: &Value| match value {
            Value::Null => false,
            Value::Object(fields) => !fields.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::String(text) => useful(text),
            Value::Bool(_) | Value::Number(_) => true,
        };
        if text.is_none_or(|s| !useful(s)) {
            return false;
        }
        match report {
            None => true,
            Some(Value::String(s)) => useful(s),
            Some(Value::Object(fields)) => fields.iter().any(|(key, value)| {
                !matches!(
                    key.to_ascii_lowercase().as_str(),
                    "ok" | "success" | "status" | "exit" | "exit_code" | "args" | "inputs"
                ) && populated(value)
                    && !self.coverage.values().any(|pointer| {
                        let root = pointer.split('/').nth(1).unwrap_or_default();
                        root.replace("~1", "/").replace("~0", "~") == *key
                    })
            }),
            Some(value) => self.coverage.is_empty() && populated(value),
        }
    }
}

// Accept only an interpreter's entry file, not an import mentioned in code,
// an option operand, or a filename passed to another script.
fn entry_script<'a>(target: &str, case: &'a Case) -> Option<&'a str> {
    if !Path::new(target)
        .extension()?
        .to_str()?
        .eq_ignore_ascii_case("exe")
        || command_scope(target, &case.args) != CommandScope::Interpreter
    {
        return None;
    }
    let tool = tool_name(target);
    let args = match (tool.as_str(), case.args.as_slice()) {
        ("deno" | "bun", [verb, rest @ ..]) if verb == "run" => rest,
        ("deno", _) => return None,
        (_, args) => args,
    };
    let entry = args.first()?;
    let path = Path::new(entry);
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let supported = match tool.as_str() {
        "node" | "deno" | "bun" => matches!(
            extension.as_str(),
            "js" | "cjs" | "mjs" | "ts" | "cts" | "mts"
        ),
        "php" => extension == "php",
        "lua" => extension == "lua",
        "ruby" => extension == "rb",
        python if python == "py" || python.starts_with("python") => extension == "py",
        _ => false,
    };
    (supported && path.is_absolute()).then_some(entry)
}

pub(super) struct SourceCoverage {
    rounds: BTreeMap<String, BTreeSet<usize>>,
    compiled: BTreeSet<String>,
    entry: Option<String>,
    build: Option<Identity>,
}

impl SourceCoverage {
    pub(super) fn new(binding: &Binding) -> Self {
        let mut unique = BTreeMap::new();
        for source in binding.inputs.iter().chain(&binding.absent) {
            if let Some(pointer) = binding.coverage.get(source)
                && !pointer.is_empty()
            {
                unique
                    .entry(pointer)
                    .and_modify(|path| *path = None)
                    .or_insert(Some(source));
            }
        }
        Self {
            rounds: unique
                .into_values()
                .flatten()
                .map(|s| (s.clone(), BTreeSet::new()))
                .collect(),
            compiled: BTreeSet::new(),
            entry: None,
            build: None,
        }
    }

    pub(super) fn record_entry(&mut self, binding: &Binding, case: &Case, round: usize) {
        if let Some(entry) = self
            .entry
            .as_deref()
            .or_else(|| entry_script(&binding.target, case))
            && !binding.coverage.contains_key(entry)
            && binding.inputs.iter().any(|path| path == entry)
        {
            self.rounds.entry(entry.into()).or_default().insert(round);
        }
    }

    pub(super) fn record_hit(&mut self, key: &str, binding: &Binding, case: &Case, round: usize) {
        let entry = entry_script(&binding.target, case);
        let linked = self.compiled.contains(key) || entry == Some(key);
        let removed = binding.absent.iter().any(|path| path == key)
            && (self.entry.is_some()
                || entry.is_some_and(|p| binding.inputs.iter().any(|i| i == p)));
        if let Some(rounds) = self.rounds.get_mut(key)
            && (linked || removed)
        {
            rounds.insert(round);
        }
    }
}

impl Session {
    pub(super) fn link_build(
        &mut self,
        entry: String,
        inputs: BTreeSet<String>,
        pins: Vec<Pin>,
        build: Identity,
    ) {
        self.sources.entry = inputs
            .iter()
            .find(|input| Path::new(input) == Path::new(&entry))
            .cloned();
        self.sources.compiled = inputs;
        self.sources.build = Some(build);
        self.pins.extend(pins);
    }

    pub(super) fn build_identity(&self) -> Option<Identity> {
        self.sources.build
    }

    pub(crate) fn source_binding(&self) -> Option<VerifiedBinding> {
        let sources: BTreeMap<_, _> = self
            .pins
            .iter()
            .filter(|pin| {
                self.sources
                    .rounds
                    .get(&pin.path)
                    .is_some_and(|runs| runs.len() == self.runs)
            })
            .map(|pin| (PathBuf::from(&pin.path), pin.sha256.clone()))
            .collect();
        let removed: Vec<_> = self
            .binding
            .absent
            .iter()
            .filter(|path| {
                self.sources
                    .rounds
                    .get(*path)
                    .is_some_and(|runs| runs.len() == self.runs)
            })
            .cloned()
            .collect();
        let workdir = PathBuf::from(self.binding.workdir.as_ref()?);
        (!sources.is_empty() || !removed.is_empty()).then(|| VerifiedBinding {
            workdir,
            pins: self.pins.clone(),
            absent: self.binding.absent.clone(),
            removed,
            sources,
        })
    }
}
