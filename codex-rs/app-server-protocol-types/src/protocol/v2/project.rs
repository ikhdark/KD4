use std::borrow::Cow;
use std::collections::BTreeMap;

use codex_experimental_api_macros::ExperimentalApi;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::InstanceType;
use schemars::schema::ObjectValidation;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use schemars::schema::SubschemaValidation;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use super::SortDirection;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectRoot {
    pub path: AbsolutePathBuf,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct Project {
    pub id: String,
    pub name: String,
    pub roots: Vec<ProjectRoot>,
    pub metadata: BTreeMap<String, String>,
    #[ts(type = "number")]
    pub position: i64,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number")]
    pub updated_at: i64,
    /// Newest non-archived member thread's recency, in Unix seconds; null when none exist.
    #[ts(type = "number | null")]
    pub recency_at: Option<i64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub enum ProjectSortKey {
    Position,
    RecencyAt,
}

// Keep the wire and derived schema fields in sync; the schema adds the same
// cross-field check that project/list performs after deserializing the request.
macro_rules! project_list_params {
    ($(#[$attr:meta])* $vis:vis struct $name:ident $(, ts = $ts:ident)?) => {
        $(#[$attr])*
        #[serde(rename_all = "camelCase")]
        $vis struct $name {
            $(#[$ts(optional = nullable)])?
            pub cursor: Option<String>,
            /// Defaults to 25 when omitted or null. The server clamps provided values to 1–100.
            $(#[$ts(optional = nullable)])?
            pub limit: Option<u32>,
            /// Defaults to position. Recency sorting always places empty projects last.
            $(#[$ts(optional = nullable)])?
            pub sort_key: Option<ProjectSortKey>,
            /// A non-null direction requires a non-null sortKey.
            /// Defaults to asc for position and desc for recencyAt.
            $(#[$ts(optional = nullable)])?
            pub sort_direction: Option<SortDirection>,
        }
    };
}

project_list_params! {
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS, ExperimentalApi)]
    #[ts(export_to = "v2/")]
    pub struct ProjectListParams, ts = ts
}

project_list_params! {
    #[derive(JsonSchema)]
    #[schemars(rename = "ProjectListParams")]
    #[allow(dead_code)]
    struct ProjectListParamsSchema
}

impl JsonSchema for ProjectListParams {
    fn schema_name() -> String {
        ProjectListParamsSchema::schema_name()
    }

    fn schema_id() -> Cow<'static, str> {
        ProjectListParamsSchema::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = ProjectListParamsSchema::json_schema(generator).into_object();
        let present_and_non_null = |name: &str| -> Schema {
            SchemaObject {
                object: Some(Box::new(ObjectValidation {
                    required: [name.to_owned()].into(),
                    properties: [(name.to_owned(), non_null_schema())].into(),
                    ..Default::default()
                })),
                ..Default::default()
            }
            .into()
        };
        schema.subschemas().if_schema = Some(Box::new(present_and_non_null("sortDirection")));
        schema.subschemas().then_schema = Some(Box::new(present_and_non_null("sortKey")));
        schema.into()
    }
}

fn non_null_schema() -> Schema {
    let null = SchemaObject {
        instance_type: Some(InstanceType::Null.into()),
        ..Default::default()
    };
    SchemaObject {
        subschemas: Some(Box::new(SubschemaValidation {
            not: Some(Box::new(null.into())),
            ..Default::default()
        })),
        ..Default::default()
    }
    .into()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectListResponse {
    pub data: Vec<Project>,
    pub next_cursor: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS, ExperimentalApi)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectReadParams {
    pub project_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectReadResponse {
    pub project: Project,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS, ExperimentalApi)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectCreateParams {
    pub name: String,
    pub roots: Vec<ProjectRoot>,
    #[ts(optional = nullable)]
    pub metadata: Option<BTreeMap<String, String>>,
    pub idempotency_key: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectCreateResponse {
    pub project: Project,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS, ExperimentalApi)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectImportParams {
    pub name: String,
    pub roots: Vec<ProjectRoot>,
    #[ts(optional = nullable)]
    pub metadata: Option<BTreeMap<String, String>>,
    #[ts(optional = nullable)]
    pub threads: Option<Vec<String>>,
    pub idempotency_key: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectImportResponse {
    pub project: Project,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS, ExperimentalApi)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectUpdateParams {
    pub project_id: String,
    /// Replaces the name after trimming whitespace. A blank name is invalid.
    /// Omit or pass null to leave the name unchanged.
    #[ts(optional = nullable)]
    pub name: Option<String>,
    /// Replaces all roots; an empty array clears them. Omit or pass null to leave them unchanged.
    #[ts(optional = nullable)]
    pub roots: Option<Vec<ProjectRoot>>,
    /// Replaces the entire metadata map; an empty object clears it.
    /// Omit or pass null to leave metadata unchanged.
    #[ts(optional = nullable)]
    pub metadata: Option<BTreeMap<String, String>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectUpdateResponse {
    pub project: Project,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS, ExperimentalApi)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectMoveParams {
    pub project_id: String,
    #[ts(optional = nullable)]
    pub before_project_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectMoveResponse {}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS, ExperimentalApi)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectDeleteParams {
    pub project_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectDeleteResponse {}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum ProjectChangeType {
    Created,
    Updated,
    Deleted,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProjectChangedNotification {
    pub project_id: String,
    pub change_type: ProjectChangeType,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadProjectUpdatedNotification {
    pub thread_id: String,
    #[schemars(
        required,
        schema_with = "crate::protocol::serde_helpers::nullable_string_schema"
    )]
    pub project_id: Option<String>,
}
