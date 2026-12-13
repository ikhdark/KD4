use super::command_exec::ExactOutputBase64;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// Read an entire file of up to 32 MiB from the host filesystem.
/// Use `fs/readFileRange` when only part of a file is needed.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsReadFileParams {
    /// Absolute path to read. Accepts a native path or a `file:` URI.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub path: AbsolutePathBuf,
    /// Refuse a file above this many bytes without returning partial data.
    /// Defaults to 32 MiB over remote control and 10 MiB otherwise. Zero permits only empty files.
    /// A size or revision refusal has error data reason `fileReadLimitOrRevisionChanged`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    #[schemars(range(min = 0, max = "FsReadFileParams::MAX_BYTES"))]
    pub max_bytes: Option<usize>,
}

impl FsReadFileParams {
    pub const DEFAULT_BYTES: usize = 10 * 1024 * 1024;
    // Remote clients use whole-file reads for downloads. Even after base64
    // expansion this stays below the 100 MiB remote message ceiling.
    pub const MAX_BYTES: usize = 32 * 1024 * 1024;
}

/// Base64-encoded file contents returned by `fs/readFile`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsReadFileResponse {
    /// File contents encoded as standard padded base64, up to 32 MiB decoded.
    #[schemars(schema_with = "read_file_data_schema")]
    pub data_base64: String,
}

fn read_file_data_schema(generator: &mut SchemaGenerator) -> Schema {
    bounded_base64_schema(generator, FsReadFileParams::MAX_BYTES)
}

/// Read a bounded byte range without transferring the rest of a file.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsReadFileRangeParams {
    /// Absolute path to read. Accepts a native path or a `file:` URI.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub path: AbsolutePathBuf,
    /// Zero-based byte offset. At EOF the result is empty. Offsets beyond EOF
    /// and ranges where `start + len` would overflow u64 are rejected.
    #[ts(type = "number")]
    pub start: u64,
    /// Maximum bytes to return, from 1 through 65,536 inclusive.
    #[schemars(range(min = 1, max = "FsReadFileRangeParams::MAX_BYTES"))]
    pub len: usize,
    /// Refuse a weak metadata revision different from a preceding range response.
    /// Matching revisions do not bind the ranges to one content version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub expected_revision: Option<String>,
}

impl FsReadFileRangeParams {
    // The request handler checks this against the filesystem owner's limit.
    pub const MAX_BYTES: usize = 64 * 1024;
}

/// Bounded contents and the opened file's size and weak metadata revision.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsReadFileRangeResponse {
    /// Standard padded base64 encoding of at most the requested number of bytes.
    #[schemars(schema_with = "read_file_range_data_schema")]
    pub data_base64: String,
    #[ts(type = "number")]
    pub file_bytes: u64,
    pub revision: String,
}

fn read_file_range_data_schema(generator: &mut SchemaGenerator) -> Schema {
    bounded_base64_schema(generator, FsReadFileRangeParams::MAX_BYTES)
}

/// Write a file on the host filesystem.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsWriteFileParams {
    /// Absolute path to write. Accepts a native path or a `file:` URI.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub path: AbsolutePathBuf,
    /// File contents encoded as standard padded base64. Decoded contents must not exceed 10 MiB.
    #[schemars(schema_with = "write_file_data_schema")]
    pub data_base64: String,
}

impl FsWriteFileParams {
    pub const MAX_DECODED_BYTES: usize = 10 * 1024 * 1024;
    pub const MAX_BASE64_BYTES: usize = Self::MAX_DECODED_BYTES.div_ceil(3) * 4;
}

fn write_file_data_schema(generator: &mut SchemaGenerator) -> Schema {
    bounded_base64_schema(generator, FsWriteFileParams::MAX_DECODED_BYTES)
}

pub(super) fn bounded_base64_schema(generator: &mut SchemaGenerator, max_decoded_bytes: usize) -> Schema {
    let max_base64_chars = (max_decoded_bytes.div_ceil(3) * 4) as u32;
    let mut schema = ExactOutputBase64::json_schema(generator).into_object();
    schema.string().max_length = Some(max_base64_chars);

    // Only strings in the last quartet's length bucket need extra padding.
    let required_padding = match max_decoded_bytes % 3 {
        1 => Some("==$"),
        2 => Some("=$"),
        _ => None,
    };
    if let Some(pattern) = required_padding {
        let mut shorter = SchemaObject::default();
        shorter.string().max_length = Some(max_base64_chars - 4);
        let mut at_limit = SchemaObject::default();
        at_limit.string().pattern = Some(pattern.to_owned());
        schema.subschemas().any_of = Some(vec![shorter.into(), at_limit.into()]);
    }

    schema.into()
}

/// Successful response for `fs/writeFile`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsWriteFileResponse {}

/// Create a directory on the host filesystem.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsCreateDirectoryParams {
    /// Absolute directory path to create. Accepts a native path or a `file:` URI.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub path: AbsolutePathBuf,
    /// Whether parent directories should also be created. Defaults to `true`.
    #[ts(optional = nullable)]
    pub recursive: Option<bool>,
}

/// Successful response for `fs/createDirectory`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsCreateDirectoryResponse {}

/// Request metadata for an absolute path.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsGetMetadataParams {
    /// Absolute path to inspect. Accepts a native path or a `file:` URI.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub path: AbsolutePathBuf,
}

/// Metadata returned by `fs/getMetadata`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsGetMetadataResponse {
    /// Whether the path resolves to a directory.
    pub is_directory: bool,
    /// Whether the path resolves to a regular file.
    pub is_file: bool,
    /// Whether the path itself is a symbolic link.
    pub is_symlink: bool,
    /// Size in bytes.
    #[ts(type = "number")]
    pub size: u64,
    /// File creation time in Unix milliseconds when available, otherwise `0`.
    #[ts(type = "number")]
    pub created_at_ms: i64,
    /// File modification time in Unix milliseconds when available, otherwise `0`.
    #[ts(type = "number")]
    pub modified_at_ms: i64,
}

/// List direct child names for a directory.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsReadDirectoryParams {
    /// Absolute directory path to read. Accepts a native path or a `file:` URI.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub path: AbsolutePathBuf,
    /// Options for a lexicographic page. Omit or set to null for a complete
    /// bounded listing; the server returns an error if that listing cannot fit.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub pagination: Option<FsReadDirectoryPageParams>,
}

/// Options for one directory page.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsReadDirectoryPageParams {
    /// Maximum names considered per page, from 1 through 1024; defaults to 256.
    /// A name-byte budget and unavailable entries may reduce the returned count.
    /// Names that cannot be represented as UTF-8 are not listed.
    /// The server may enumerate all direct children to select the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    #[schemars(range(min = 1, max = 1024))]
    pub limit: Option<u32>,
    /// Opaque, unpadded base64url cursor from the previous page of this exact path on this server.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    #[schemars(length(min = 1, max = 6144), regex(pattern = r"^(?:[A-Za-z0-9_-]{4})*(?:[A-Za-z0-9_-][AQgw]|[A-Za-z0-9_-]{2}[AEIMQUYcgkosw048])?$"))]
    pub cursor: Option<String>,
}

/// A directory entry returned by `fs/readDirectory`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsReadDirectoryEntry {
    /// Direct child entry name only, not an absolute or relative path. Names
    /// follow the server filesystem's rules (for example, on POSIX a backslash
    /// is a literal character, not a separator).
    #[schemars(schema_with = "directory_child_name_schema")]
    pub file_name: String,
    /// Whether this entry resolves to a directory.
    pub is_directory: bool,
    /// Whether this entry resolves to a regular file.
    pub is_file: bool,
}

fn directory_child_name_schema(generator: &mut SchemaGenerator) -> Schema {
    let mut schema = String::json_schema(generator).into_object();
    // The shared schema describes names possible on any supported host.
    // In particular, do not exclude Windows separators or drive-prefix
    // spellings from POSIX names.
    schema.string().pattern = Some(r"^[^/\u0000]+$".to_owned());
    let dot_components = SchemaObject {
        enum_values: Some(vec![serde_json::Value::from("."), serde_json::Value::from("..")]),
        ..Default::default()
    };
    schema.subschemas().not = Some(Box::new(dot_components.into()));
    schema.into()
}

/// Directory entries returned by `fs/readDirectory`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsReadDirectoryResponse {
    /// Direct child entries in the requested listing or lexicographic page.
    #[schemars(length(max = "FsReadDirectoryResponse::MAX_ENTRIES"))]
    pub entries: Vec<FsReadDirectoryEntry>,
    /// Present for page requests; an empty object indicates the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub pagination: Option<FsReadDirectoryPageInfo>,
}

impl FsReadDirectoryResponse {
    pub const MAX_ENTRIES: usize = 10_000;
}

/// Pages are live reads, not a snapshot: additions before the cursor can be
/// missed, and other entries can change. Retrying the same cursor and limit on
/// an unchanged directory repeats the same range. Cursors expire on restart.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsReadDirectoryPageInfo {
    /// Continue until this is absent, even if the current page has no entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub next_cursor: Option<String>,
}

/// Remove a file or directory tree from the host filesystem.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsRemoveParams {
    /// Absolute path to remove. Accepts a native path or a `file:` URI.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub path: AbsolutePathBuf,
    /// Whether directory removal should recurse. Defaults to `true`.
    #[ts(optional = nullable)]
    pub recursive: Option<bool>,
    /// Whether missing paths should be ignored. Defaults to `true`.
    #[ts(optional = nullable)]
    pub force: Option<bool>,
}

/// Successful response for `fs/remove`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsRemoveResponse {}

/// Copy a file or directory tree on the host filesystem.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsCopyParams {
    /// Absolute source path. Accepts a native path or a `file:` URI.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub source_path: AbsolutePathBuf,
    /// Absolute destination path. Accepts a native path or a `file:` URI.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub destination_path: AbsolutePathBuf,
    /// Required for directory copies; ignored for file copies.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recursive: bool,
}

/// Successful response for `fs/copy`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsCopyResponse {}

/// Start filesystem watch notifications for an absolute path.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
/// Nonrecursive watch. Limits: 128 watches per connection, 1,024 per server.
pub struct FsWatchParams {
    /// Connection-scoped identifier for `fs/unwatch` and `fs/changed`, at most 1,024 UTF-8 bytes.
    pub watch_id: String,
    /// Absolute file or directory path to watch. Accepts a native path or a `file:` URI.
    /// The decoded native path is limited to 128 KiB.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub path: AbsolutePathBuf,
}

/// Successful response for `fs/watch`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsWatchResponse {
    /// Path matched at registration, not necessarily canonicalized. Non-Unicode paths use `file:` URIs.
    #[serde(with = "absolute_path_wire")]
    #[schemars(with = "AbsolutePathBuf")]
    #[ts(as = "AbsolutePathBuf")]
    pub path: AbsolutePathBuf,
}

/// Stop filesystem watch notifications for a prior `fs/watch`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FsUnwatchParams {
    /// Watch identifier previously provided to `fs/watch`.
    pub watch_id: String,
}

/// Successful response for `fs/unwatch`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsUnwatchResponse {}

/// Filesystem watch notification emitted for `fs/watch` subscribers.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FsChangedNotification {
    /// Watch identifier previously provided to `fs/watch`.
    pub watch_id: String,
    /// Distinct file or directory paths in this event. Non-Unicode paths are
    /// sent as lossless `file:` URIs that can be passed to filesystem requests.
    /// The watch root is reported if detailed changes could not be retained.
    #[serde(with = "absolute_path_wire::list")]
    #[schemars(with = "Vec<AbsolutePathBuf>", length(min = 1))]
    #[ts(as = "Vec<AbsolutePathBuf>")]
    pub changed_paths: Vec<AbsolutePathBuf>,
}

mod absolute_path_wire {
    use codex_utils_absolute_path::AbsolutePathBuf;
    use codex_utils_path_uri::PathUri;
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serializer;
    use serde::de;
    use std::borrow::Cow;

    // Preserve the legacy string for every Unicode native path. A file URI
    // uses the existing PathUri representation only when native JSON cannot
    // represent the path.
    fn to_wire(path: &AbsolutePathBuf) -> Cow<'_, str> {
        match path.as_path().to_str() {
            Some(path) => Cow::Borrowed(path),
            None => Cow::Owned(PathUri::from_abs_path(path).to_string()),
        }
    }

    fn from_wire<E: de::Error>(path: String) -> Result<AbsolutePathBuf, E> {
        // No absolute native spelling starts with a URI scheme. Do not
        // interpret percent escapes in native paths.
        const FILE_SCHEME: &str = "file:";
        if path
            .get(..FILE_SCHEME.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(FILE_SCHEME))
        {
            return PathUri::parse(&path)
                .map_err(|_| E::custom("invalid filesystem path URI"))?
                .to_abs_path()
                .map_err(|_| E::custom("filesystem path URI is not a native absolute path"));
        }
        AbsolutePathBuf::deserialize(de::value::StringDeserializer::<E>::new(path))
    }

    pub(super) fn serialize<S>(path: &AbsolutePathBuf, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&to_wire(path))
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<AbsolutePathBuf, D::Error>
    where
        D: Deserializer<'de>,
    {
        from_wire(String::deserialize(deserializer)?)
    }

    pub(super) mod list {
        use super::from_wire;
        use super::to_wire;
        use codex_utils_absolute_path::AbsolutePathBuf;
        use serde::Deserialize;
        use serde::Deserializer;
        use serde::Serializer;

        pub(in super::super) fn serialize<S>(
            paths: &[AbsolutePathBuf],
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.collect_seq(paths.iter().map(to_wire))
        }

        pub(in super::super) fn deserialize<'de, D>(
            deserializer: D,
        ) -> Result<Vec<AbsolutePathBuf>, D::Error>
        where
            D: Deserializer<'de>,
        {
            Vec::<String>::deserialize(deserializer)?
                .into_iter()
                .map(from_wire)
                .collect()
        }
    }
}
