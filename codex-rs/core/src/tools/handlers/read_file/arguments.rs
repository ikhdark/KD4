use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::command_output_artifact::ToolOutputSelector;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::read_tool_output_spec::file_selector_schema;
use codex_tool_artifacts::source::ranges;
use codex_tool_artifacts::source::structure;
use structure::FileSelector;

pub(super) use codex_protocol::artifact::ReadIntent;

const READ_FILE_TAKES_ONE_PATH: &str =
    "read_file requires one path, not newline-delimited output. Select the exact file from the existing results or pass distinct paths to read_files.";

#[derive(Deserialize)]
#[serde(try_from = "RawReadFileArgs")]
pub(super) struct ReadFileArgs {
    pub(super) path: String,
    intent: Option<ReadIntent>,
    pub(super) revision: Option<String>,
    pub(super) if_source_hash: Option<String>,
    pub(super) if_file_revision: Option<String>,
    pub(super) encoding: Option<ranges::ByteEncoding>,
    pub(super) selectors: Option<Vec<FileSelector>>,
    pub(super) full_snapshot: bool,
    pub(super) resume_filter: Option<crate::session::resume_inventory::ResumeInventoryFilter>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawReadFileArgs {
    path: String,
    intent: Option<ReadIntent>,
    revision: Option<String>,
    if_source_hash: Option<String>,
    if_file_revision: Option<String>,
    encoding: Option<ranges::ByteEncoding>,
    selectors: Option<Vec<FileSelector>>,
    #[serde(default)]
    full_snapshot: bool,
    resume_filter: Option<crate::session::resume_inventory::ResumeInventoryFilter>,
    #[serde(default)]
    force_fresh: bool,
}

impl TryFrom<RawReadFileArgs> for ReadFileArgs {
    type Error = String;

    fn try_from(raw: RawReadFileArgs) -> Result<Self, Self::Error> {
        // A directory search can return several paths (including lock files).
        // Don't pass the entire transcript to Windows or guess the first match.
        if raw.revision.is_none() && raw.path.contains(['\r', '\n']) {
            return Err(READ_FILE_TAKES_ONE_PATH.into());
        }
        if raw.intent == Some(ReadIntent::Confined)
            && (raw.revision.is_some() || raw.encoding.is_some() || raw.if_file_revision.is_some()
                || raw.path.contains(':') || raw.path.trim().is_empty()
                || std::path::Path::new(&raw.path).components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_))))
        {
            return Err("confined reads require a cwd-relative file snapshot without parent segments".into());
        }
        // Dispatch consumes this flag before replay lookup/storage; the handler
        // always reads the selected filesystem when it is actually invoked.
        // Freshness probes also require the exact requested path.
        if let Some(filter) = &raw.resume_filter {
            if raw.path != crate::session::resume_inventory::LOCATOR {
                return Err("resume_filter is only supported for context:resume-state".into());
            }
            filter.validate()?;
        }
        if let Some(revision) = &raw.revision {
            codex_git_utils::validate_read_revision(revision)?;
            if super::is_host_locator(&raw.path) {
                return Err("revision is only supported for repository files".into());
            }
        }
        // Accept full SHA-256s and the same 12–64 digit hex prefixes as the patch grammar.
        let if_source_hash = raw.if_source_hash.map(|hash| {
            codex_apply_patch::SourceHashRef::parse(&hash)
                .map(|hash| hash.as_str().to_string())
                .map_err(|_| "if_source_hash must be 12 to 64 hexadecimal characters of a SHA-256".to_string())
        }).transpose()?;
        let selectors = raw.selectors;
        if raw.full_snapshot && selectors.is_some() {
            return Err("full_snapshot cannot be combined with selectors".into());
        }
        let filesystem_selection = |bytes_only: bool| {
            raw.revision.is_none()
                && if_source_hash.is_none()
                && !super::is_host_locator(&raw.path)
                && selectors.as_ref().is_some_and(|selectors| {
                    !selectors.is_empty() && selectors.iter().all(|selector| {
                        matches!(selector, FileSelector::Exact(ToolOutputSelector::Bytes { .. }))
                            || (!bytes_only && ranges::supports_live_text(selector))
                    })
                })
        };
        if raw.encoding.is_some() && !filesystem_selection(true) {
            return Err("encoding requires filesystem bytes-only selectors and cannot be combined with revision or if_source_hash".into());
        }
        if let Some(revision) = &raw.if_file_revision {
            if revision.is_empty() || revision.len() > 512 || !revision.is_ascii() {
                return Err("if_file_revision must be an opaque ASCII revision of 1-512 bytes".into());
            }
            if !filesystem_selection(false) {
                return Err("if_file_revision requires filesystem bytes, lines, tail or non-enclosing literal search and cannot be combined with revision or if_source_hash".into());
            }
        }
        Ok(Self {
            path: raw.path,
            intent: if raw.force_fresh && raw.intent != Some(ReadIntent::Confined) {
                Some(ReadIntent::Exact)
            } else {
                raw.intent
            },
            revision: raw.revision,
            if_source_hash,
            if_file_revision: raw.if_file_revision,
            encoding: raw.encoding,
            resume_filter: raw.resume_filter,
            selectors,
            full_snapshot: raw.full_snapshot,
        })
    }
}

pub(crate) fn validate_read_file_arguments(arguments: &str) -> Result<(), String> {
    parse_read_file_arguments(arguments)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The handler's parser, shared with code-mode preflight. A rejected selector
/// also names the accepted forms; a bare serde mismatch was retried blind.
pub(super) fn parse_read_file_arguments(arguments: &str) -> Result<ReadFileArgs, FunctionCallError> {
    parse_arguments(arguments).map_err(|error| match error {
        FunctionCallError::Structured(mut failure) => {
            if let Some(forms) = accepted_selector_forms(arguments) {
                failure.message = format!("{}. {forms}", failure.message);
            }
            FunctionCallError::Structured(failure)
        }
        error => error,
    })
}

/// Selector forms derived from the advertised schema when `selectors` holds a
/// value the handler's decoder rejects: that kind's own form, or every form for
/// an unknown kind or shape. `None` leaves other failures their own message.
fn accepted_selector_forms(arguments: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(arguments).ok()?;
    let selectors = value
        .get("selectors")
        .filter(|selectors| !selectors.is_null())?;
    let rejected_kind = match selectors.as_array() {
        Some(selectors) => selectors
            .iter()
            .find(|selector| FileSelector::deserialize(*selector).is_err())?
            .get("kind")
            .and_then(serde_json::Value::as_str),
        None => None,
    };
    let schema = file_selector_schema();
    let mut forms = Vec::new();
    for variant in schema.one_of.iter().flatten() {
        let Some(properties) = &variant.properties else {
            continue;
        };
        let Some(kind) = properties
            .get("kind")
            .and_then(|kind| kind.enum_values.as_ref())
            .and_then(|values| values.first())
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        // Typed `required` keeps declaration order; encoding sorts it.
        let encoded = serde_json::to_value(variant).unwrap_or_default();
        let required = variant.required.as_deref().unwrap_or_default();
        let mut form = format!("{{\"kind\":\"{kind}\"");
        for field in required.iter().filter(|field| *field != "kind") {
            let field_type = encoded["properties"][field]["type"]
                .as_str()
                .unwrap_or("value");
            form.push_str(&format!(",\"{field}\":<{field_type}>"));
        }
        form.push('}');
        let optional = properties
            .keys()
            .filter(|field| *field != "kind" && !required.contains(*field))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !optional.is_empty() {
            form.push_str(&format!(" (optional {})", optional.join(", ")));
        }
        if rejected_kind == Some(kind) {
            return Some(format!("Accepted form: {form}"));
        }
        forms.push(form);
    }
    Some(format!("selectors is an array of {}", forms.join(" | ")))
}

/// Use the handler's parser for replay identity, not a second interpretation of
/// legacy aliases/defaults. Path spelling and selector order remain exact;
/// filesystem identity and authorization still belong to the replay guard.
pub(crate) fn canonical_read_file_arguments(arguments: &str) -> Option<serde_json::Value> {
    let args = parse_arguments::<ReadFileArgs>(arguments).ok()?;
    // Mutable revisions must resolve again; workspace replay guards cannot
    // establish Git ref/object identity (nor may they credit current source).
    // A replay guard cannot prove a fresh no-follow open.
    if args.confined() || args.path == crate::session::resume_inventory::LOCATOR
        || args.path == crate::turn_diff_tracker::TURN_DIFF_LOCATOR || args.revision.is_some() || args.if_file_revision.is_some() || args.encoding.is_some() {
        return None;
    }
    let mut identity = json!({
        "path": args.path,
        "selectors": args.selectors,
    });
    if let Some(intent) = args.intent {
        identity["intent"] = json!(intent);
    }
    if let Some(hash) = args.if_source_hash {
        identity["if_source_hash"] = json!(hash);
    }
    // These options change the delivered response, even for the same path and
    // selectors. Keep the existing identity for default, unfiltered reads.
    if args.full_snapshot {
        identity["full_snapshot"] = json!(true);
    }
    if let Some(filter) = args.resume_filter {
        identity["resume_filter"] = json!(filter);
    }
    Some(identity)
}

impl ReadFileArgs {
    pub(super) fn confined(&self) -> bool {
        self.intent == Some(ReadIntent::Confined)
    }

    pub(super) fn browses_rust_module(&self) -> bool {
        self.path.ends_with(".rs")
            && ReadIntent::permits_module_lookup(self.intent)
            && self.revision.is_none() && self.if_source_hash.is_none()
            && self.encoding.is_none() && self.if_file_revision.is_none()
            && self.selectors.as_ref().map_or(self.intent == Some(ReadIntent::Browse), |selectors| {
                !selectors.is_empty() && selectors.iter().all(|selector| match selector {
                    FileSelector::Structure(structure::StructureSelector::Symbol { .. })
                    | FileSelector::Exact(ToolOutputSelector::Search { start_byte: 0, .. }) => true,
                    FileSelector::Exact(ToolOutputSelector::Section { id }) => id == "outline",
                    _ => false,
                })
            })
    }
}
