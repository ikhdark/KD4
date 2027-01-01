//! Decides whether a tool call runs, is answered from the recording or is refused.

use std::collections::HashMap;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_core::offline_driver::OfflineToolCall;
use codex_core::offline_driver::OfflineToolDecision;
use codex_core::offline_driver::OfflineTools;
use codex_protocol::models::FunctionCallOutputPayload;
use regex_lite::Regex;
use serde_json::Value;

use super::counterfactual::Refusal;

/// The Code Mode cell itself. Its nested calls are checked one by one.
const CELL_TOOLS: [&str; 2] = ["exec", "wait"];
/// An absolute Windows path, or a relative one that starts by leaving its folder.
// Recognize local URLs before the final letter of their scheme can match a drive.
// Capture the drive path within a file URL: it must pass the same workspace check.
const PATH_PATTERN: &str = concat!(
    r#"(?i:\bhttps?://(?:127\.0\.0\.1|localhost|\[::1\]))(?::[0-9]+)?(?:/|$|:?[\"'\x60])"#,
    r#"|(?i:\bfile:///)([A-Za-z]:/[^\s"'\x60<>|*?%]*)(?:[\s"'\x60<>|*?]|$)"#,
    r#"|((?:\\\\\?\\)?[A-Za-z]:[\\/][^\s"'\x60<>|*?]*|\\\\[A-Za-z0-9._-]+\\[^\s"'\x60<>|*?]*|(?:\.\.[\\/])+[^\s"'\x60<>|*?]*)"#,
);

/// A patch names its files in lines that start like this. Its other lines are file content.
const PATCH_FILE_LINES: [&str; 4] =
    ["*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: "];
const PATCH_START: &str = "*** Begin Patch";

/// Arguments that name a program to run, which may be installed anywhere. Running it by
/// its path does no more than running it by name; its other arguments are still checked.
const PROGRAM_ARGUMENTS: [&str; 3] = ["program", "target", "baseline"];

const NO_RECORDED_RESULT: &str = "the recording has no result for this call";
const OUTSIDE_WORKSPACE: &str = "this offline run is confined to its workspace; the call names";

const COUNTERFACTUAL_REFUSAL: &str = "the offline replay refused this call instead of returning its recorded result";

pub(super) struct RecordedAnswers {
    pub(super) refusal: Option<Refusal>,
    pub(super) outputs: HashMap<String, FunctionCallOutputPayload>,
    pub(super) plan_updates: HashMap<String, Vec<String>>,
}

#[derive(Default)]
pub(super) struct ToolLog {
    refusal_applied: bool,
    pub(super) refused: Vec<(String, String)>,
    pub(super) plan_updates_applied: usize,
    pub(super) plan_update_errors: Vec<String>,
}

pub(super) struct ToolSide {
    workspace: PathBuf,
    home: PathBuf,
    /// Set when calls are answered from the recording.
    recorded: Option<RecordedAnswers>,
    path_pattern: Regex,
    log: Mutex<ToolLog>,
}

impl ToolSide {
    pub(super) fn new(
        workspace: PathBuf,
        home: PathBuf,
        recorded: Option<RecordedAnswers>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            workspace,
            home,
            recorded,
            path_pattern: Regex::new(PATH_PATTERN)?,
            log: Mutex::default(),
        })
    }

    pub(super) fn take_log(&self) -> (ToolLog, Option<Value>) {
        let log = std::mem::take(&mut *self.log());
        let counterfactual = self.recorded.as_ref()
            .and_then(|answers| answers.refusal.as_ref())
            .map(|refusal| refusal.report(log.refusal_applied));
        (log, counterfactual)
    }

    fn log(&self) -> std::sync::MutexGuard<'_, ToolLog> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The first path in a call's input that leaves the workspace. This reads the
    /// arguments; Windows commands run without a sandbox, as in every KD4 session.
    fn outside_path(&self, input: &str) -> Option<String> {
        let mut texts = Vec::new();
        match serde_json::from_str(input) {
            Ok(arguments) => collect_texts(arguments, &mut texts),
            Err(_) => texts.push(input.to_string()),
        }
        texts.iter().flat_map(|text| self.named_paths(text)).find_map(|path| {
            let path = path.trim_end_matches(['\\', '/', ',', ';', ')', ']', '}', '.']);
            let resolved = lexical(&self.workspace, Path::new(path));
            (!starts_with(&resolved, &self.workspace) && !starts_with(&resolved, &self.home))
                .then(|| path.to_string())
        })
    }

    fn named_paths<'a>(&self, text: &'a str) -> Vec<&'a str> {
        if text.contains(PATCH_START) {
            text.lines()
                .filter_map(|line| PATCH_FILE_LINES.iter().find_map(|start| line.strip_prefix(start)))
                .collect()
        } else {
            self.path_pattern.captures_iter(text)
                .filter_map(|found| found.get(1).or_else(|| found.get(2)).map(|path| path.as_str()))
                .collect()
        }
    }
}

fn collect_texts(value: Value, texts: &mut Vec<String>) {
    match value {
        Value::String(text) => texts.push(text),
        Value::Array(values) => values.into_iter().for_each(|value| collect_texts(value, texts)),
        Value::Object(fields) => fields
            .into_iter()
            .filter(|(name, value)| !(value.is_string() && PROGRAM_ARGUMENTS.contains(&name.as_str())))
            .for_each(|(_, value)| collect_texts(value, texts)),
        _ => {}
    }
}

impl OfflineTools for ToolSide {
    fn decide(&self, call: OfflineToolCall<'_>) -> OfflineToolDecision {
        if let Some(recorded) = &self.recorded {
            // No cell runs, so a nested call can only be a re-applied plan update.
            if !call.nested
                && recorded.refusal.as_ref().is_some_and(|target| target.call_id == call.call_id)
            {
                let mut log = self.log();
                log.refusal_applied = true;
                return log.refuse(&call, COUNTERFACTUAL_REFUSAL);
            }
            return match recorded.outputs.get(call.call_id) {
                Some(output) => OfflineToolDecision::Answer {
                    output: output.clone(),
                    plan_updates: recorded.plan_updates.get(call.call_id).cloned().unwrap_or_default(),
                },
                None => self.log().refuse(&call, NO_RECORDED_RESULT),
            };
        }
        if CELL_TOOLS.contains(&call.tool_name) && !call.nested {
            return OfflineToolDecision::Run;
        }
        match self.outside_path(&call.input) {
            Some(path) => self.log().refuse(&call, &format!("{OUTSIDE_WORKSPACE} {path}")),
            None => OfflineToolDecision::Run,
        }
    }

    fn plan_update_applied(&self, _call_id: &str, error: Option<String>) {
        let mut log = self.log();
        match error {
            Some(error) => log.plan_update_errors.push(error),
            None => log.plan_updates_applied += 1,
        }
    }
}

impl ToolLog {
    fn refuse(&mut self, call: &OfflineToolCall<'_>, message: &str) -> OfflineToolDecision {
        self.refused.push((call.tool_name.to_string(), message.to_string()));
        OfflineToolDecision::Refuse { message: message.to_string() }
    }
}

fn lexical(base: &Path, path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in base.join(dunce::simplified(path)).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

fn starts_with(path: &Path, folder: &Path) -> bool {
    let mut path = path.components();
    dunce::simplified(folder).components().all(|expected| {
        path.next().is_some_and(|actual| {
            actual.as_os_str().to_string_lossy().eq_ignore_ascii_case(&expected.as_os_str().to_string_lossy())
        })
    })
}
