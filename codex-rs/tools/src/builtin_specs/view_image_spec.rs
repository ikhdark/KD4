use codex_protocol::models::VIEW_IMAGE_TOOL_NAME;
use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewImageToolOptions {
    pub can_request_original_image_detail: bool,
}

pub fn create_view_image_tool(options: ViewImageToolOptions) -> ToolSpec {
    let mut properties = BTreeMap::from([(
        "path".to_string(),
        JsonSchema::string(Some("Local filesystem path to an image file.".to_string())),
    )]);
    let mut detail_levels = vec![json!("low"), json!("high")];
    if options.can_request_original_image_detail {
        detail_levels.push(json!("original"));
    }
    properties.insert(
            "detail".to_string(),
            JsonSchema::string_enum(
                detail_levels,
                Some(
                    "Image detail level. Defaults to `high`; use `low` for lower-cost overview inspection. When available, `original` retains source resolution within safety limits (6000 pixels per side and 10000 32-pixel patches); any resizing is disclosed with the image.".to_string(),
                ),
            ),
        );
    let region_edge = |min: u32| JsonSchema {
        minimum: Some(min.into()),
        maximum: Some(u32::MAX.into()),
        ..JsonSchema::integer(/*description*/ None)
    };
    properties.insert(
        "region".to_string(),
        JsonSchema {
            description: Some(
                "Optional source-pixel rectangle (origin top-left) to view instead of the whole image; it must lie inside the source. `detail` then applies to the region, and the result states the region and source dimensions.".to_string(),
            ),
            ..JsonSchema::object(
                BTreeMap::from([
                    ("x".to_string(), region_edge(0)),
                    ("y".to_string(), region_edge(0)),
                    ("width".to_string(), region_edge(1)),
                    ("height".to_string(), region_edge(1)),
                ]),
                Some(vec![
                    "x".to_string(),
                    "y".to_string(),
                    "width".to_string(),
                    "height".to_string(),
                ]),
                Some(false.into()),
            )
        },
    );

    ToolSpec::Function(ResponsesApiTool {
        name: VIEW_IMAGE_TOOL_NAME.to_string(),
        description: "View a local image file from the filesystem when visual inspection is needed. Use this for images already available on disk."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(vec!["path".to_string()]), Some(false.into())),
        output_schema: Some(view_image_output_schema().into()),
    })
}

fn view_image_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "image_url": {
                "type": "string",
                "description": "Data URL for the loaded image."
            },
            "detail": {
                "type": "string",
                "enum": ["low", "high", "original"],
                "description": "Requested image detail: `low` for overview inspection, `high` for default resized behavior, or `original` for the larger bounded resolution budget. Preparation discloses any original-detail resizing."
            },
            "region": {
                "type": "object",
                "description": "Only with a requested region: the source-pixel rectangle that `image_url` contains.",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" }
                },
                "required": ["x", "y", "width", "height"],
                "additionalProperties": false
            },
            "source_width": { "type": "integer" },
            "source_height": { "type": "integer" },
            "notice": {
                "type": "string",
                "description": "Only with a requested region: what it shows and omits. Emit it with the image."
            }
        },
        "required": ["image_url", "detail"],
        "additionalProperties": false
    })
}

