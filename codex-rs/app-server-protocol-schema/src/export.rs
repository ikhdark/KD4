mod direct_output;
mod formatter;
mod json_schema;
mod schema_bundle;
mod typescript;

use direct_output::OutputAttempt;
use direct_output::with_output_attempt;
use formatter::run_prettier_batches;
use json_schema::constrain_fixed_width_integers;
use json_schema::filter_experimental_schema_with_metadata;
use json_schema::json_schema_relative_path;
use json_schema::normalize_json_schema;
use json_schema::normalize_raw_schemas;
use json_schema::pretty_json_value_bytes;
use json_schema::prune_unreachable_local_definitions;
use json_schema::write_json_schema;
use schema_bundle::build_flat_v2_schema;
use schema_bundle::build_schema_bundle;
use schema_bundle::ensure_referenced_definitions_present;
use typescript::filter_experimental_ts;
use typescript::generate_index_ts;
use typescript::prepare_ts_with_header;
use typescript::prettier_file_arguments;
use typescript::prettier_file_batches;
use typescript::normalize_ts_files;
use typescript::ts_files_in_recursive;

use codex_app_server_protocol_types as types;
use types::ClientNotification;
use types::ClientRequest;
use types::ServerNotification;
use types::ServerRequest;
use types::experimental_fields;
use types::schema_support::export_client_notification_schemas;
use types::schema_support::export_selected_client_param_schemas;
use types::schema_support::export_selected_client_response_schemas;
use types::export_client_responses;
use types::schema_support::export_server_notification_schemas;
use types::schema_support::export_server_param_schemas;
use types::schema_support::export_server_response_schemas;
use types::export_server_responses;
use types::schema_support::EXPERIMENTAL_CLIENT_METHOD_PARAM_TYPES;
use types::schema_support::EXPERIMENTAL_CLIENT_METHOD_RESPONSE_TYPES;
use types::schema_support::EXPERIMENTAL_CLIENT_METHODS;
use types::schema_support::EXPERIMENTAL_SERVER_METHOD_PARAM_TYPES;
use types::schema_support::EXPERIMENTAL_SERVER_METHOD_RESPONSE_TYPES;
use types::schema_support::EXPERIMENTAL_SERVER_METHODS;
use types::schema_support::EXPERIMENTAL_SERVER_NOTIFICATION_METHODS;
use types::schema_support::EXPERIMENTAL_SERVER_NOTIFICATION_PAYLOAD_TYPES;
use types::schema_support::RawSchemaEntry;
use types::schema_support::generate_raw_json_schema;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use codex_protocol::protocol::RolloutLine;
use schemars::JsonSchema;
use schemars::schema_for;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::thread;
use ts_rs::TS;

pub(crate) const GENERATED_TS_HEADER: &str = "// GENERATED CODE! DO NOT MODIFY BY HAND!\n\n";
const JSON_V1_ALLOWLIST: &[&str] = &["InitializeParams", "InitializeResponse"];

// This request-only union has a runtime capability gate on one of its
// variants. Shared enums used by responses must not be filtered this way.
const LOGIN_ACCOUNT_PARAMS: &str = "LoginAccountParams";
const LOGIN_ACCOUNT_TAG: &str = "type";
const EXPERIMENTAL_LOGIN_ACCOUNT_TAGS: &[&str] = &["chatgptAuthTokens"];

#[derive(Clone)]
pub(crate) struct GeneratedSchema {
    namespace: Option<String>,
    logical_name: String,
    value: Value,
    in_v1_dir: bool,
}

impl GeneratedSchema {
    fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    fn logical_name(&self) -> &str {
        &self.logical_name
    }

    fn value(&self) -> &Value {
        &self.value
    }
}

type JsonSchemaEmitter = fn() -> Result<RawSchemaEntry>;

#[derive(Clone, Copy, Debug)]
pub struct GenerateTsOptions {
    pub generate_indices: bool,
    pub ensure_headers: bool,
    /// Use the supplied executable with a 120-second total timeout, overridable
    /// by setting the positive integer CODEX_SCHEMA_PRETTIER_TIMEOUT_SECS.
    pub run_prettier: bool,
    pub experimental_api: bool,
}

impl Default for GenerateTsOptions {
    fn default() -> Self {
        Self {
            generate_indices: true,
            ensure_headers: true,
            run_prettier: true,
            experimental_api: false,
        }
    }
}

pub fn generate_ts_with_options(
    out_dir: &Path,
    prettier: Option<&Path>,
    options: GenerateTsOptions,
) -> Result<()> {
    generate_ts_export(out_dir, prettier, options, false)
}

/// Export both formats as one attempt so a JSON failure cannot strand a
/// successful TypeScript pass in a caller's dedicated output directory.
pub fn generate_ts_and_json(
    out_dir: &Path,
    prettier: Option<&Path>,
    options: GenerateTsOptions,
) -> Result<()> {
    ensure_fresh_output_dir(out_dir, "json")?;
    generate_ts_export(out_dir, prettier, options, true)
}

fn generate_ts_export(
    out_dir: &Path,
    prettier: Option<&Path>,
    options: GenerateTsOptions,
    also_json: bool,
) -> Result<()> {
    ensure_fresh_output_dir(out_dir, "ts")?;
    let staging = tempfile::Builder::new()
        .prefix("codex-schema-ts-")
        .tempdir()?;
    generate_ts_files(staging.path(), options)?;

    ensure_dir(out_dir)?;
    with_output_attempt(out_dir, |attempt| {
        let mut ts_files = Vec::new();
        for source in ts_files_in_recursive(staging.path())? {
            let relative_path = source.strip_prefix(staging.path())?;
            let destination = out_dir.join(relative_path);
            let mut input = fs::File::open(&source)
                .with_context(|| format!("Failed to open {}", source.display()))?;
            let mut output = attempt.create_file(relative_path)?;
            std::io::copy(&mut input, &mut output)
                .with_context(|| format!("Failed to write {}", destination.display()))?;
            ts_files.push(destination);
        }
        // Keep the exported v2 directory even when no types or index are emitted.
        attempt.ensure_subdir(Path::new("v2"))?;
        // Prettier must see the original destination paths for config/ignore
        // discovery and for custom executable arguments.
        finish_ts_export(&ts_files, prettier, options)?;
        if also_json {
            let tree = generate_json_schema_tree(options.experimental_api)?;
            write_json_tree(out_dir, attempt, tree)?;
        }
        Ok(())
    })
}

/// The fixture publisher owns this whole staging tree and can discard it if
/// generation fails; it does not need a second staging tree or per-file rollback.
pub(crate) fn generate_ts_in_fixture_stage(
    out_dir: &Path,
    prettier: Option<&Path>,
    options: GenerateTsOptions,
) -> Result<()> {
    generate_ts_files(out_dir, options)?;
    finish_ts_export(&ts_files_in_recursive(out_dir)?, prettier, options)
}

fn generate_ts_files(out_dir: &Path, options: GenerateTsOptions) -> Result<()> {
    let v2_out_dir = out_dir.join("v2");
    ensure_dir(out_dir)?;
    ensure_dir(&v2_out_dir)?;

    let config = ts_rs::Config::from_env().with_out_dir(out_dir).with_large_int("number");
    ClientRequest::export_all(&config)?;
    export_client_responses(out_dir)?;
    ClientNotification::export_all(&config)?;

    ServerRequest::export_all(&config)?;
    export_server_responses(out_dir)?;
    ServerNotification::export_all(&config)?;
    types::StdioConnectionRetiredNotification::export_all(&config)?;

    types::OverloadErrorData::export_all(&config)?;
    types::PluginRemoteErrorData::export_all(&config)?;
    types::ThreadErrorData::export_all(&config)?;

    if !options.experimental_api {
        filter_experimental_ts(out_dir)?;
    }

    if options.generate_indices {
        generate_index_ts(out_dir, Some(&v2_out_dir))?;
        generate_index_ts(&v2_out_dir, None)?;
    }

    Ok(())
}

fn finish_ts_export(
    ts_files: &[PathBuf],
    prettier: Option<&Path>,
    options: GenerateTsOptions,
) -> Result<()> {
    let prettier = prettier.filter(|_| options.run_prettier && !ts_files.is_empty());
    if options.ensure_headers {
        let worker_count = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(ts_files.len().max(1));
        let chunk_size = ts_files.len().div_ceil(worker_count);
        thread::scope(|scope| -> Result<()> {
            let mut workers = Vec::new();
            for chunk in ts_files.chunks(chunk_size.max(1)) {
                workers.push(scope.spawn(move || -> Result<()> {
                    for file in chunk {
                        prepare_ts_with_header(file, prettier.is_none())?;
                    }
                    Ok(())
                }));
            }

            for worker in workers {
                worker.join().map_err(|payload| {
                    let message = payload
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| payload.downcast_ref::<&str>().copied())
                        .unwrap_or("non-string panic payload");
                    anyhow!("TypeScript header worker panicked: {message}")
                })??;
            }

            Ok(())
        })?;
    }

    // Prettier sees the header before formatting, as on the separate-pass path.
    if let Some(prettier_bin) = prettier {
        let prettier_files = match std::env::current_dir() {
            Ok(current_dir) => {
                std::borrow::Cow::Owned(prettier_file_arguments(ts_files, &current_dir))
            }
            Err(_) => std::borrow::Cow::Borrowed(ts_files),
        };
        run_prettier_batches(
            prettier_bin,
            prettier_file_batches(prettier_bin, &prettier_files)?,
        )?;
    }

    if !options.ensure_headers || prettier.is_some() {
        normalize_ts_files(ts_files)?;
    }

    Ok(())
}

pub fn generate_internal_json_schema(out_dir: &Path) -> Result<()> {
    ensure_dir(out_dir)?;
    write_json_schema::<RolloutLine>(out_dir, "RolloutLine")?;
    Ok(())
}

pub fn generate_json_with_experimental(out_dir: &Path, experimental_api: bool) -> Result<()> {
    ensure_fresh_output_dir(out_dir, "json")?;
    let tree = generate_json_schema_tree(experimental_api)?;
    ensure_dir(out_dir)?;
    with_output_attempt(out_dir, |attempt| write_json_tree(out_dir, attempt, tree))
}

fn write_json_tree(
    out_dir: &Path,
    attempt: &mut OutputAttempt<'_>,
    tree: BTreeMap<PathBuf, Vec<u8>>,
) -> Result<()> {
    for (relative_path, bytes) in tree {
        let mut output = attempt.create_file(&relative_path)?;
        output.write_all(&bytes).with_context(|| {
            format!("Failed to write {}", out_dir.join(relative_path).display())
        })?;
    }
    Ok(())
}

/// Public exports own a fresh tree; refusing reused output avoids retired schemas
/// and prevents postprocessing unrelated files supplied by the caller.
fn ensure_fresh_output_dir(out_dir: &Path, extension: &str) -> Result<()> {
    if out_dir.exists() {
        let mut directories = vec![out_dir.to_path_buf()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                let path = entry.path();
                anyhow::ensure!(!kind.is_symlink(), "linked schema output is not supported: {}", path.display());
                if kind.is_dir() {
                    directories.push(path);
                } else {
                    anyhow::ensure!(
                        path.extension().and_then(|value| value.to_str()) != Some(extension),
                        "schema output tree already contains {extension} files: {}", path.display()
                    );
                }
            }
        }
    }
    Ok(())
}

/// Generate exactly the JSON fixture bytes without materializing a scratch tree.
#[doc(hidden)]
pub fn generate_json_schema_tree(experimental_api: bool) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    generate_json_schema_values(experimental_api)?
        .into_iter()
        .map(|(path, value)| Ok((path, pretty_json_value_bytes(value)?)))
        .collect()
}

pub(crate) fn generate_json_schema_values(experimental_api: bool) -> Result<BTreeMap<PathBuf, Value>> {
    let envelope_emitters: Vec<JsonSchemaEmitter> = vec![
        || generate_raw_json_schema::<types::RequestId>("RequestId"),
        || generate_raw_json_schema::<types::JSONRPCMessage>("JSONRPCMessage"),
        || generate_raw_json_schema::<types::JSONRPCRequest>("JSONRPCRequest"),
        || generate_raw_json_schema::<types::JSONRPCNotification>("JSONRPCNotification"),
        || generate_raw_json_schema::<types::JSONRPCResponse>("JSONRPCResponse"),
        || generate_raw_json_schema::<types::JSONRPCError>("JSONRPCError"),
        || generate_raw_json_schema::<types::JSONRPCErrorError>("JSONRPCErrorError"),
        || generate_raw_json_schema::<types::OverloadErrorData>("OverloadErrorData"),
        || generate_raw_json_schema::<types::PluginRemoteErrorData>("v2::PluginRemoteErrorData"),
        || generate_raw_json_schema::<types::ThreadErrorData>("v2::ThreadErrorData"),
        || generate_raw_json_schema::<types::ClientRequest>("ClientRequest"),
        || generate_raw_json_schema::<types::ServerRequest>("ServerRequest"),
        || generate_raw_json_schema::<types::ClientNotification>("ClientNotification"),
        || generate_raw_json_schema::<types::ServerNotification>("ServerNotification"),
        || generate_raw_json_schema::<types::StdioConnectionRetiredNotification>("StdioConnectionRetiredNotification"),
    ];

    let mut schemas: Vec<GeneratedSchema> = Vec::new();
    for emit in &envelope_emitters {
        let entry = emit()?;
        schemas.push(normalize_json_schema(entry.name, entry.schema)?);
    }

    // Legacy v1 standalone roots were discarded before bundle assembly. Skip
    // them before building their graphs, but keep v1 dependencies of the
    // allowlisted envelopes. Each selection pass emits a standalone root
    // once per exact Rust type name, in first-registration order.
    let selected = || {
        let mut emitted = HashSet::new();
        move |name: &'static str| {
            name.strip_prefix("v1::")
                .is_none_or(|root| JSON_V1_ALLOWLIST.contains(&root))
                && emitted.insert(name)
        }
    };
    schemas.extend(normalize_raw_schemas(export_selected_client_param_schemas(selected())?)?);
    schemas.extend(normalize_raw_schemas(export_selected_client_response_schemas(selected())?)?);
    schemas.extend(normalize_raw_schemas(export_server_param_schemas()?)?);
    schemas.extend(normalize_raw_schemas(export_server_response_schemas()?)?);
    schemas.extend(normalize_raw_schemas(export_client_notification_schemas()?)?);
    schemas.extend(normalize_raw_schemas(export_server_notification_schemas()?)?);
    schemas
        .retain(|schema| !schema.in_v1_dir || JSON_V1_ALLOWLIST.contains(&schema.logical_name()));
    for schema in &mut schemas {
        constrain_fixed_width_integers(&mut schema.value);
    }

    let mut tree = schemas
        .iter()
        .filter_map(|schema| {
            json_schema_relative_path(schema).map(|path| (path, schema.value.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    let mut bundle = build_schema_bundle(schemas)?;
    let registered_fields = experimental_fields();
    let method_types = experimental_method_types();
    let methods = experimental_methods();
    if !experimental_api {
        filter_experimental_schema_with_metadata(
            &mut bundle,
            &registered_fields,
            &methods,
            &method_types,
        );
        for value in tree.values_mut() {
            filter_experimental_schema_with_metadata(
                value,
                &registered_fields,
                &methods,
                &method_types,
            );
        }
        // Filtering and the normalization overrides can disconnect private
        // definitions from these standalone roots. Keep bundle entry points.
        for path in [
            "ClientRequest.json",
            "ServerNotification.json",
            "CommandExecutionRequestApprovalParams.json",
            "ServerRequest.json",
            "v2/ConfigRequirementsReadResponse.json",
            "v2/ConfigReadResponse.json",
            "v2/ThreadStartParams.json",
            "v2/ThreadStartResponse.json",
            "v2/ThreadForkResponse.json",
            "v2/ThreadResumeResponse.json",
            "v2/ThreadMetadataUpdateResponse.json",
            "v2/ThreadStartedNotification.json",
            "v2/ThreadUnarchiveResponse.json",
            "v2/ThreadListResponse.json",
            "v2/ThreadSearchResponse.json",
            "v2/ThreadReadResponse.json",
            "v2/ThreadRollbackResponse.json",
        ] {
            if let Some(schema) = tree.get_mut(Path::new(path)) {
                prune_unreachable_local_definitions(schema);
            }
        }
        for type_name in &method_types {
            for directory in ["", "v1", "v2"] {
                tree.remove(&Path::new(directory).join(format!("{type_name}.json")));
            }
        }
    }
    ensure_referenced_definitions_present(&bundle, "mixed", false)?;
    let flat_v2_bundle = build_flat_v2_schema(&bundle)?;
    tree.insert(
        PathBuf::from("codex_app_server_protocol.schemas.json"),
        bundle,
    );
    tree.insert(
        PathBuf::from("codex_app_server_protocol.v2.schemas.json"),
        flat_v2_bundle,
    );
    Ok(tree)
}

fn experimental_methods() -> HashSet<&'static str> {
    EXPERIMENTAL_CLIENT_METHODS
        .iter()
        .chain(EXPERIMENTAL_SERVER_METHODS)
        .chain(EXPERIMENTAL_SERVER_NOTIFICATION_METHODS)
        .copied()
        .filter(|method| !method.is_empty())
        .collect()
}

fn experimental_method_types() -> HashSet<String> {
    let mut type_names = HashSet::new();
    collect_experimental_type_names(EXPERIMENTAL_CLIENT_METHOD_PARAM_TYPES, &mut type_names);
    collect_experimental_type_names(EXPERIMENTAL_CLIENT_METHOD_RESPONSE_TYPES, &mut type_names);
    collect_experimental_type_names(EXPERIMENTAL_SERVER_METHOD_PARAM_TYPES, &mut type_names);
    collect_experimental_type_names(EXPERIMENTAL_SERVER_METHOD_RESPONSE_TYPES, &mut type_names);
    collect_experimental_type_names(
        EXPERIMENTAL_SERVER_NOTIFICATION_PAYLOAD_TYPES,
        &mut type_names,
    );
    type_names
}

fn collect_experimental_type_names(entries: &[&str], out: &mut HashSet<String>) {
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let name = trimmed.rsplit("::").next().unwrap_or(trimmed);
        if !name.is_empty() {
            out.insert(name.to_string());
        }
    }
}

fn remove_generated_type_files(
    out_dir: &Path,
    type_names: &HashSet<String>,
    extension: &str,
) -> Result<()> {
    for type_name in type_names {
        for subdir in ["", "v1", "v2"] {
            let path = if subdir.is_empty() {
                out_dir.join(format!("{type_name}.{extension}"))
            } else {
                out_dir
                    .join(subdir)
                    .join(format!("{type_name}.{extension}"))
            };
            if path.exists() {
                fs::remove_file(&path)
                    .with_context(|| format!("Failed to remove {}", path.display()))?;
            }
        }
    }
    Ok(())
}


pub(crate) fn generate_json_schema<T>(name: &str) -> Result<GeneratedSchema>
where
    T: JsonSchema,
{
    let schema = schema_for!(T);
    normalize_json_schema(name, serde_json::to_value(schema)?)
}

fn ensure_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create output directory {}", dir.display()))
}

pub(crate) fn trim_trailing_line_whitespace(content: &str) -> String {
    let mut trimmed = String::with_capacity(content.len());
    for line in content.split_inclusive('\n') {
        let (body, ending) = if let Some(body) = line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = line.strip_suffix('\n') {
            (body, "\n")
        } else {
            (line, "")
        };
        trimmed.push_str(body.trim_end_matches([' ', '\t']));
        trimmed.push_str(ending);
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use types::ExperimentalApi;

    #[test]
    fn stable_export_hides_experimental_login_request_variant() -> Result<()> {
        use serde_json::json;

        let request = serde_json::from_value(json!({
            "id": 1,
            "method": "account/login/start",
            "params": {
                "type": "chatgptAuthTokens",
                "accessToken": "placeholder",
                "chatgptAccountId": "test-workspace"
            }
        }))?;
        let request = ClientRequest::decode_jsonrpc(request)?;
        assert_eq!(
            request.experimental_reason(),
            Some("account/login/start.chatgptAuthTokens")
        );

        let public = ["apiKey", "chatgpt", "chatgptDeviceCode"];
        for experimental_api in [false, true] {
            let dir = tempfile::tempdir()?;
            generate_ts_files(
                dir.path(),
                GenerateTsOptions {
                    experimental_api,
                    ..GenerateTsOptions::default()
                },
            )?;
            let ts = fs::read_to_string(dir.path().join("v2/LoginAccountParams.ts"))?;
            for tag in public {
                assert!(
                    ts.contains(&format!("\"type\": \"{tag}\"")),
                    "missing TS tag {tag}"
                );
            }
            assert_eq!(
                ts.contains("\"type\": \"chatgptAuthTokens\""),
                experimental_api
            );

            let mut expected = public.to_vec();
            if experimental_api {
                expected.push("chatgptAuthTokens");
            }
            let tree = generate_json_schema_values(experimental_api)?;
            for (file, pointer) in [
                ("v2/LoginAccountParams.json", ""),
                ("ClientRequest.json", "/definitions/LoginAccountParams"),
                (
                    "codex_app_server_protocol.schemas.json",
                    "/definitions/v2/LoginAccountParams",
                ),
                (
                    "codex_app_server_protocol.v2.schemas.json",
                    "/definitions/LoginAccountParams",
                ),
            ] {
                let variants = tree[Path::new(file)]
                    .pointer(pointer)
                    .and_then(|schema| schema.get("oneOf"))
                    .and_then(Value::as_array)
                    .with_context(|| format!("missing login request union at {file}{pointer}"))?;
                let tags = variants
                    .iter()
                    .map(|arm| {
                        arm.pointer("/properties/type/enum/0")
                            .and_then(Value::as_str)
                    })
                    .collect::<Option<Vec<_>>>()
                    .with_context(|| format!("missing login request tag at {file}{pointer}"))?;
                assert_eq!(
                    tags, expected,
                    "wrong login request variants at {file}{pointer}"
                );
            }

            // The shared config/response enum must still describe granular
            // policies the server can return to a stable connection.
            let approval = fs::read_to_string(dir.path().join("v2/AskForApproval.ts"))?;
            assert!(approval.contains("\"granular\""));
            let bundle = &tree[Path::new("codex_app_server_protocol.v2.schemas.json")];
            assert!(
                bundle["definitions"]["AskForApproval"]
                    .to_string()
                    .contains("\"granular\"")
            );
        }
        Ok(())
    }
}

