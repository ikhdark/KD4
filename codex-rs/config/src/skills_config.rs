//! Skill-related configuration types shared across crates.

use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::ArrayValidation;
use schemars::schema::InstanceType;
use schemars::schema::ObjectValidation;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use schemars::schema::SubschemaValidation;
use serde::Deserialize;
use serde::Serialize;

const fn default_enabled() -> bool {
    true
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct SkillConfig {
    /// Path-based selector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<AbsolutePathBuf>,
    /// Name-based selector. Surrounding whitespace is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // Match Rust's Unicode White_Space trimming, not the ECMAScript \s set.
    #[schemars(length(min = 1), regex(pattern = r"[^\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]"))]
    pub name: Option<String>,
    /// Local catalog applicability text; does not modify the provider's skill file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_override: Option<String>,
    pub enabled: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct SkillsConfig {
    #[serde(default, skip_serializing)]
    #[schemars(skip)]
    pub bundled: Option<BundledSkillsConfig>,

    #[serde(default, skip_serializing)]
    #[schemars(skip)]
    pub include_instructions: Option<bool>,

    /// Each rule must select a skill using either `path` or a non-blank `name`, not both.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(schema_with = "skill_rules_schema")]
    pub config: Vec<SkillConfig>,
}

fn skill_rules_schema(generator: &mut SchemaGenerator) -> Schema {
    let require_selector = |name: &str| {
        Schema::Object(SchemaObject {
            object: Some(Box::new(ObjectValidation {
                required: [name.to_owned()].into(),
                ..Default::default()
            })),
            ..Default::default()
        })
    };
    let rule = Schema::Object(SchemaObject {
        subschemas: Some(Box::new(SubschemaValidation {
            all_of: Some(vec![generator.subschema_for::<SkillConfig>()]),
            one_of: Some(vec![require_selector("path"), require_selector("name")]),
            ..Default::default()
        })),
        ..Default::default()
    });
    Schema::Object(SchemaObject {
        instance_type: Some(InstanceType::Array.into()),
        array: Some(Box::new(ArrayValidation {
            items: Some(rule.into()),
            ..Default::default()
        })),
        ..Default::default()
    })
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct BundledSkillsConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl Default for BundledSkillsConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl TryFrom<toml::Value> for SkillsConfig {
    type Error = toml::de::Error;

    fn try_from(value: toml::Value) -> Result<Self, Self::Error> {
        SkillsConfig::deserialize(value)
    }
}
