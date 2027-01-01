//! Which source files a finished workload covers: those compiled into the program
//! that ran, and the script that was run directly.
use super::identity::Identity;
use super::identity::endpoint;
use super::*;
use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::program_name;
use codex_shell_command::launch::tool_class;
use std::path::Path;
use std::path::PathBuf;

/// Files are keyed by their `endpoint` identity, never by one caller's spelling.
pub(crate) struct VerifiedBinding {
    pub(crate) removed: BTreeSet<PathBuf>,
    pub(crate) sources: BTreeMap<PathBuf, String>,
    /// The part of the above with evidence of its own. The rest is only known to
    /// be in the program, which does not show that a changed line was reached.
    pub(crate) observed: BTreeSet<PathBuf>,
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
pub(super) fn status_field(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "ok" | "success" | "status" | "exit" | "exit_code" | "args" | "inputs"
    )
}

pub(super) fn unescape(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

impl Case {
    pub(super) fn useful(&self, text: &str) -> bool {
        let text = text.trim();
        !["", "ok", "success", "passed", "true", "false", "0", "1"]
            .iter()
            .any(|status| text.eq_ignore_ascii_case(status))
            && !self.args.iter().any(|arg| arg == text)
    }

    /// Whether this case says what the program should print, in full or at named places.
    pub(super) fn states_result(&self) -> bool {
        self.expected.is_some() || self.states_values()
    }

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
    // Require actual output besides a successful status, argument echo or the
    // coverage counters themselves. Plain text needs no special envelope.
    pub(super) fn has_consumer(
        &self,
        case: &Case,
        report: Option<&Value>,
        text: Option<&str>,
    ) -> bool {
        let useful = |text: &str| case.useful(text);
        fn populated(case: &Case, value: &Value) -> bool {
            match value {
                Value::Null | Value::Bool(_) => false,
                Value::Object(fields) => fields.iter().any(|(key, value)| {
                    !status_field(key) && populated(case, value)
                }),
                Value::Array(items) => items.iter().any(|item| populated(case, item)),
                Value::String(text) => case.useful(text),
                Value::Number(_) => true,
            }
        }
        if text.is_none_or(|s| !useful(s)) {
            return false;
        }
        match report {
            None => true,
            Some(Value::String(s)) => useful(s),
            Some(Value::Object(fields)) => fields.iter().any(|(key, value)| {
                !status_field(key)
                    && populated(case, value)
                    && !self.coverage.values().any(|pointer| {
                        unescape(pointer.split('/').nth(1).unwrap_or_default()) == *key
                    })
            }),
            Some(value) => self.coverage.is_empty() && populated(case, value),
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
        || tool_class(target, &case.args) != Some(CommandClass::Run)
    {
        return None;
    }
    let tool = program_name(target);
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
        for source in &binding.inputs {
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
            && self.program.as_ref().is_none_or(|program| program.inputs.contains(input))
        {
            self.observed
                .entry(input.clone())
                .or_default()
                .insert(round);
        }
    }

    pub(super) fn record_hit(&mut self, key: &str, binding: &Binding, case: &Case, round: usize) {
        let included = match &self.program {
            Some(program) => program.inputs.contains(key),
            None => entry_script(&binding.target, case) == Some(key),
        };
        if let Some(rounds) = self.observed.get_mut(key)
            && included
        {
            rounds.insert(round);
        }
    }
}

impl Session {
    pub(super) fn link_program(&mut self, program: Program, pins: Vec<Pin>) {
        // Automatically discovered sources need the same before/after freshness
        // checks as explicitly declared inputs, including during the last case.
        self.pins.extend(pins);
        self.pins.extend(program.changed.iter().cloned());
        self.sources.program = Some(program);
    }

    pub(super) fn build_identity(&self) -> Option<Identity> {
        Some(self.sources.program.as_ref()?.identity)
    }

    pub(crate) fn absences_hold(&self) -> bool {
        let mut removed = self.sources.program.iter().flat_map(|program| &program.removed);
        removed.all(|path| absent(Path::new(path)))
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
        let removed: BTreeSet<_> = program
            .into_iter()
            .flat_map(|program| &program.removed)
            .map(endpoint)
            .collect();
        let observed = coverage
            .observed
            .keys()
            .filter(|path| observed(path))
            .map(endpoint)
            .filter(|path| sources.contains_key(path))
            .collect();
        (!sources.is_empty() || !removed.is_empty()).then_some(VerifiedBinding { removed, sources, observed })
    }
}
