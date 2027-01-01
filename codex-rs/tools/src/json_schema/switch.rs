//! Owns when a tool argument may be an on/off switch.

use serde_json::json;

use super::JsonSchema;
use super::JsonSchemaPrimitiveType;

/// Why only the caller can decide a switch.
///
/// There is deliberately no reason for "gives better output", "saves tokens" or "off for
/// compatibility". The model rarely sets such a switch and often sets it wrongly, so the
/// behavior behind it is lost. If the harness can tell when the behavior applies, apply it
/// there and add no argument. A switch that fits none of these reasons is an opt-in: make it
/// automatic instead of adding a reason for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchNeed {
    /// It performs an action, such as stopping a process or closing its input.
    Action,
    /// It chooses what is searched, listed or compared.
    Scope,
    /// It says how the given text is to be matched.
    Matching,
    /// It asks for other facts, whose cost the answer to the usual question should not carry.
    Question,
    /// It says how a process starts: its terminal, its input pipe or its shell profile.
    Launch,
    /// A Code Mode helper or a recipe issued by the host fills it in. The model never chooses it,
    /// but nested calls are checked against the schema, so it has to be declared.
    HostSet,
}

impl JsonSchema {
    /// The only way to declare an on/off argument. The reason is for the author and the
    /// reviewer; the model does not see it.
    pub fn switch(_need: SwitchNeed, description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::Boolean, description)
    }

    /// The one value that a switch declared elsewhere may have in this form of the arguments.
    pub fn switch_value(value: bool) -> Self {
        Self {
            enum_values: Some(vec![json!(value)]),
            ..Self::typed(JsonSchemaPrimitiveType::Boolean, None)
        }
    }
}
