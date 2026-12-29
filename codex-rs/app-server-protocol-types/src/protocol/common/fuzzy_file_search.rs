use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct FuzzyFileSearchParams {
    pub query: String,
    pub roots: Vec<String>,
    /// Cancels the previous request with this value on the same connection.
    #[ts(optional = nullable)]
    pub cancellation_token: Option<String>,
}

/// Superset of [`codex_file_search::FileMatch`]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
pub struct FuzzyFileSearchResult {
    pub root: String,
    pub path: String,
    pub match_type: FuzzyFileSearchMatchType,
    pub file_name: String,
    pub score: u32,
    pub indices: Option<Vec<u32>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub enum FuzzyFileSearchMatchType {
    File,
    Directory,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS, Default)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct FuzzyFileSearchResponse {
    pub files: Vec<FuzzyFileSearchResult>,
    /// Matches found among scanned entries, before the result limit is applied.
    pub total_match_count: usize,
    /// Number of indexed files and directories, including entries that did not match.
    pub scanned_file_count: usize,
    /// False if scanning was skipped or paths were omitted due to limits, cancellation, or errors.
    pub walk_complete: bool,
    /// Known reasons for an incomplete terminal result. A complete walk cannot
    /// have any reasons. If incomplete and reasons are absent, the cause is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub incompleteness_reasons: Option<Vec<FuzzyFileSearchIncompletenessReason>>,
    /// Counts and one bounded example per reason or specific walk limit.
    /// A complete walk cannot have any incompleteness details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub incompleteness_details: Option<Vec<FuzzyFileSearchIncompletenessDetail>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct FuzzyFileSearchIncompletenessDetail {
    pub reason: FuzzyFileSearchIncompletenessReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub walk_limit: Option<FuzzyFileSearchWalkLimit>,
    pub occurrences: usize,
    /// Display only; may be truncated or lossy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub path: Option<String>,
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum FuzzyFileSearchWalkLimit {
    Depth,
    Directories,
    Entries,
    RawEntries,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum FuzzyFileSearchIncompletenessReason {
    WalkLimit,
    TraversalError,
    IgnoreFileError,
    UnsupportedPath,
    Cancelled,
    SkippedEmptyQuery,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct FuzzyFileSearchSessionStartParams {
    #[schemars(length(min = 1))]
    pub session_id: String,
    pub roots: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS, Default)]
pub struct FuzzyFileSearchSessionStartResponse {}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct FuzzyFileSearchSessionUpdateParams {
    pub session_id: String,
    pub query: String,
    /// Optional client-chosen ID, unique per update within this session. Use
    /// it to correlate progress and completion even when query text repeats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub query_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS, Default)]
pub struct FuzzyFileSearchSessionUpdateResponse {}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct FuzzyFileSearchSessionStopParams {
    pub session_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS, Default)]
pub struct FuzzyFileSearchSessionStopResponse {}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
/// Best-effort progress for the current query. Counts can change without a new
/// progress notification if the files and completeness have not changed.
/// Use `fuzzyFileSearch/sessionCompleted` for termination and final results.
pub struct FuzzyFileSearchSessionUpdatedNotification {
    pub session_id: String,
    pub query: String,
    /// Echoes the queryId of the originating update, when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub query_id: Option<String>,
    pub files: Vec<FuzzyFileSearchResult>,
    /// Matches found among scanned entries, before the result limit is applied.
    /// Zero when the query is empty and results are suppressed.
    pub total_match_count: usize,
    /// Number of indexed files and directories, including entries that did not match.
    pub scanned_file_count: usize,
    /// True only after scanning and current-query matching finish without omissions.
    /// False during matching, or when limits, cancellation or errors interrupt search.
    pub walk_complete: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS, Default)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
/// Final results for the current query. Stopping the session or replacing
/// the query can discard a completion that has not yet been delivered.
pub struct FuzzyFileSearchSessionCompletedNotification {
    pub session_id: String,
    pub query: String,
    /// Echoes the queryId of the originating update, when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub query_id: Option<String>,
    /// Terminal results are delivered even if best-effort progress updates were lost.
    pub results: FuzzyFileSearchResponse,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}
