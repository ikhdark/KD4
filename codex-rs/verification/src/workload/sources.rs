//! Which source files a finished workload covers: those compiled into the program
//! that ran, and the script that was run directly.
use super::identity::Identity;
use super::identity::endpoint;
use super::*;
use crate::assurance::CommandScope;
use crate::assurance::command_scope;
use crate::assurance::tool_name;
use std::path::Path;
use std::path::PathBuf;

/// Recheck the whole recipe, not just the edited paths, before using any source.
/// Files are keyed by their `endpoint` identity, never by one caller's spelling.
#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
pub struct VerifiedBinding {
    pub workdir: PathBuf,
    pub pins: Vec<Pin>,
    pub absent: Vec<String>,
    pub removed: BTreeSet<PathBuf>,
    pub sources: BTreeMap<PathBuf, String>,
    /// The part of the above with evidence of its own. The rest is only known to
    /// be in the program, which does not show that a changed line was reached.
    pub observed: BTreeSet<PathBuf>,
}

impl VerifiedBinding {
    pub fn absences_hold(&self) -> bool {
        absences_hold(&self.absent)
    }
}

pub(super) fn absences_hold<'a>(paths: impl IntoIterator<Item = &'a String>) -> bool {
    paths.into_iter().all(|s| absent(Path::new(s)))
}

fn absent(path: &Path) -> bool {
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

/// A field that reports that something ended, not what it did.
fn status_field(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "ok" | "success" | "status" | "exit" | "exit_code" | "args" | "inputs"
    )
}

fn unescape(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

impl Case {
    /// Exact values the case expects at named places, other than a bare status.
    fn states_values(&self) -> bool {
        self.observe.keys().any(|pointer| {
            pointer
                .rsplit('/')
                .next()
                .is_some_and(|key| !status_field(&unescape(key)))
        })
    }
}

impl Binding {
    /// Whether this case says what the program should print, in full or at named places.
    pub(super) fn states_result(&self, case: &Case) -> bool {
        self.baseline.is_some()
            || case.expected.as_ref().is_some_and(Expected::states_output)
            || case.states_values()
    }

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
                !status_field(key)
                    && populated(value)
                    && !self.coverage.values().any(|pointer| {
                        unescape(pointer.split('/').nth(1).unwrap_or_default()) == *key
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

/// A program and the changed files that it was built from.
pub(super) struct Program {
    /// Its entry source file, if the build named it.
    pub(super) entry: Option<String>,
    pub(super) identity: Identity,
    /// Declared inputs, by the name the caller gave them.
    pub(super) inputs: BTreeSet<String>,
    /// Changed files the caller did not have to list.
    pub(super) changed: Vec<Pin>,
    /// Deleted files whose package the program still contains.
    pub(super) removed: BTreeSet<String>,
}

pub(super) struct SourceCoverage {
    /// Rounds with a source's own positive pointer, or a direct run of the script.
    observed: BTreeMap<String, BTreeSet<usize>>,
    /// Rounds in which a matching case printed a real result.
    consumed: BTreeSet<usize>,
    program: Option<Program>,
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
            observed: unique
                .into_values()
                .flatten()
                .map(|s| (s.clone(), BTreeSet::new()))
                .collect(),
            consumed: BTreeSet::new(),
            program: None,
        }
    }

    /// A matching case printed a real result in this round.
    pub(super) fn record_result(&mut self, binding: &Binding, case: &Case, round: usize) {
        self.consumed.insert(round);
        let entry = match &self.program {
            Some(program) => program.entry.as_deref(),
            None => entry_script(&binding.target, case),
        };
        if let Some(entry) = entry
            && !binding.coverage.contains_key(entry)
            && let Some(input) = binding
                .inputs
                .iter()
                .find(|input| endpoint(input) == endpoint(entry))
        {
            self.observed
                .entry(input.clone())
                .or_default()
                .insert(round);
        }
    }

    pub(super) fn record_hit(&mut self, key: &str, binding: &Binding, case: &Case, round: usize) {
        let entry = entry_script(&binding.target, case);
        let included = entry == Some(key)
            || self
                .program
                .as_ref()
                .is_some_and(|program| program.inputs.contains(key));
        let removed = binding.absent.iter().any(|path| path == key)
            && (self.program.is_some()
                || entry.is_some_and(|p| binding.inputs.iter().any(|i| i == p)));
        if let Some(rounds) = self.observed.get_mut(key)
            && (included || removed)
        {
            rounds.insert(round);
        }
    }
}

impl Session {
    pub(super) fn link_program(&mut self, program: Program, pins: Vec<Pin>) {
        self.sources.program = Some(program);
        self.pins.extend(pins);
    }

    pub(super) fn build_identity(&self) -> Option<Identity> {
        Some(self.sources.program.as_ref()?.identity)
    }

    pub(crate) fn absences_hold(&self) -> bool {
        let program = self.sources.program.as_ref();
        absences_hold(
            self.binding
                .absent
                .iter()
                .chain(program.into_iter().flat_map(|program| &program.removed)),
        )
    }

    pub(crate) fn source_binding(&self) -> Option<VerifiedBinding> {
        let coverage = &self.sources;
        let every_round = |rounds: &BTreeSet<usize>| rounds.len() == self.runs;
        let observed = |path: &String| coverage.observed.get(path).is_some_and(every_round);
        let program = coverage
            .program
            .as_ref()
            .filter(|_| every_round(&coverage.consumed));
        let changed = program.map_or(&[][..], |program| program.changed.as_slice());
        let sources: BTreeMap<_, _> = self
            .pins
            .iter()
            .filter(|pin| {
                observed(&pin.path) || program.is_some_and(|p| p.inputs.contains(&pin.path))
            })
            .chain(changed)
            .map(|pin| (endpoint(&pin.path), pin.sha256.clone()))
            .collect();
        let mut absent = self.binding.absent.clone();
        let mut removed: BTreeSet<_> = absent
            .iter()
            .filter(|path| observed(path))
            .map(endpoint)
            .collect();
        for path in program.into_iter().flat_map(|program| &program.removed) {
            if !absent.contains(path) {
                absent.push(path.clone());
            }
            removed.insert(endpoint(path));
        }
        let observed = coverage
            .observed
            .keys()
            .filter(|path| observed(path))
            .map(endpoint)
            .filter(|path| sources.contains_key(path) || removed.contains(path))
            .collect();
        let workdir = PathBuf::from(self.binding.workdir.as_ref()?);
        (!sources.is_empty() || !removed.is_empty()).then(|| VerifiedBinding {
            workdir,
            pins: self.pins.iter().chain(changed).cloned().collect(),
            absent,
            removed,
            sources,
            observed,
        })
    }
}
