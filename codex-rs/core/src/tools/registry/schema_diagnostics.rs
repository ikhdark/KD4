//! Explains an argument that its tool's schema rejected.

mod example;

use serde_json::Value;
use std::time::Instant;

const REQUIRED_FIELDS: &str = "; required: ";
const ALLOWED_VALUES: &str = "allowed values: ";
const REQUIRED_PROPERTY_VALUE: &str = "a value for this required property";
const SUPPLY_REQUIRED_FIELD: &str = "Supply this required field using the advertised contract.";
const ADVERTISED_PROPERTIES_ONLY: &str = "only properties accepted by the advertised schema";
const REMOVE_UNSUPPORTED_FIELD: &str =
    "Remove this unsupported field; use an advertised property instead.";
const CORRECT_PROPERTY_NAMES: &str =
    "Use property names satisfying the advertised propertyNames constraint.";
const SCHEMA_ALTERNATIVES: &str = "the advertised schema alternatives";
const CHOOSE_ALTERNATIVE: &str =
    "Choose an advertised form and satisfy its fields; branch diagnostics are alternatives, not cumulative requirements.";
const CUSTOM_CONSTRAINT: &str = "the advertised custom constraint";
const CORRECT_CUSTOM_FIELD: &str = "Correct this field using the advertised contract.";
const CHOOSE_ALLOWED_VALUE: &str =
    "Choose one of the allowed values without changing other arguments.";
const SATISFY_CONSTRAINT: &str = "Set this field to a value satisfying the stated constraint.";
const SEE_FIRST_FIELD: &str = "See the first field in this schema diagnostic for accepted inputs.";
const VALIDATOR_LIMITATION: &str = concat!(
    "This is a validator limitation on the advertised pattern, not a proved argument error; changing other arguments cannot resolve it. ",
    "Resubmit only with a shorter or simpler equivalent value for the reported field if one is legitimate. ",
    "Otherwise report the unevaluable pattern to the tool contract's owner. ",
    "Continue authorized work; use another permitted route only if it meets the same requirements and verification, or leave the affected requirement open.",
);

/// Property names an object schema accepts.
///
/// Order follows the serialized schema map, which is sorted rather than
/// declaration-ordered. That is deliberate here: a stable, reproducible list is
/// what makes two rejections of the same call comparable.
fn schema_property_names(schema: &Value) -> Vec<&str> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| {
            let mut keys = properties.keys().take(12)
                .map(|key| &key[..key.floor_char_boundary(80.min(key.len()))])
                .collect::<Vec<_>>();
            if properties.len() > keys.len() {
                keys.push("… [additional properties omitted]");
            }
            keys
        })
        .unwrap_or_default()
}

/// Conservative instance-path fallback. Composition branches are selected by
/// the validator's schema path below, never guessed from an instance pointer.
fn schema_at<'a>(schema: &'a Value, pointer: &str) -> Option<&'a Value> {
    fn dereference<'a>(
        root: &'a Value,
        mut node: &'a Value,
        budget: &mut usize,
    ) -> Option<&'a Value> {
        while let Some(reference) = node.get("$ref") {
            *budget = budget.checked_sub(1)?;
            // Do not invent a merged shape for constrained reference siblings.
            if node.as_object()?.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "$ref"
                        | "$defs"
                        | "definitions"
                        | "$id"
                        | "$schema"
                        | "title"
                        | "description"
                        | "$comment"
                )
            }) {
                return None;
            }
            let reference = reference.as_str()?.strip_prefix('#')?;
            node = root.pointer(reference)?;
        }
        Some(node)
    }
    let mut node = schema;
    let mut budget = 64usize;
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return None;
    }
    for segment in pointer.split('/').skip(1) {
        node = dereference(schema, node, &mut budget)?;
        let segment = segment.replace("~1", "/").replace("~0", "~");
        // Instance pointers address data, so an array index maps to the
        // schema's `items`, not to a sibling of the same ordinal.
        let index = segment.chars().all(|c| c.is_ascii_digit());
        let property = node.get("properties").and_then(|props| props.get(&segment));
        let next = match (property, node.get("items")) {
            (Some(property), _) => Some(property),
            (_, Some(items)) if index && !segment.is_empty() => Some(items),
            // Any other segment, a numeric map key included, is an object key:
            // a declared property, else the schema every undeclared key of a
            // map must match. A boolean `additionalProperties` has no shape.
            _ => node
                .get("properties")
                .and_then(|props| props.get(&segment))
                .or_else(|| {
                    node.get("additionalProperties")
                        .filter(|schema| schema.is_object())
                }),
        };
        node = next?;
    }
    dereference(schema, node, &mut budget)
}

/// The validator identifies the actual failing branch, including nested
/// oneOf/anyOf and referenced definitions. Instance paths alone lose that fact.
fn validation_schema<'a>(
    error: &jsonschema::ValidationError<'_>,
    schema: &'a Value,
) -> Option<&'a Value> {
    error.schema_path().as_str().rsplit_once('/')
        .and_then(|(parent, _)| schema.pointer(parent))
        .or_else(|| schema_at(schema, error.instance_path().as_str()))
}

/// Describe the accepted shape at the validator-selected schema node.
///
/// Only facts already present in the tool's own schema are reported: the
/// accepted property names, or the named `oneOf`/`anyOf` branches with the
/// required keys of each. Nothing is inferred about intent.
fn accepted_shape(error: &jsonschema::ValidationError<'_>, schema: &Value) -> Option<String> {
    use jsonschema::error::ValidationErrorKind;

    let node = validation_schema(error, schema)?;
    let properties = schema_property_names(node);
    // A sibling union can constrain just a mode flag (e.g. audit_only), not
    // describe the object's fields. Report the constraint that actually failed.
    let keywords: &[&str] = match error.kind() {
        ValidationErrorKind::AnyOf { .. } => &["anyOf"],
        ValidationErrorKind::OneOfNotValid { .. }
        | ValidationErrorKind::OneOfMultipleValid { .. } => &["oneOf"],
        ValidationErrorKind::AdditionalProperties { .. }
        | ValidationErrorKind::Required { .. } if !properties.is_empty() => &[],
        _ => &["oneOf", "anyOf"],
    };
    for &keyword in keywords {
        if let Some(branches) = node.get(keyword).and_then(Value::as_array) {
            let mut described = branches
                .iter()
                .take(8)
                .filter_map(|branch| {
                    // A `const`/`enum` discriminator is the branch's name when
                    // the schema supplies one; otherwise fall back to its keys.
                    let tag = branch
                        .get("properties")
                        .and_then(Value::as_object)
                        .and_then(|properties| {
                            properties.iter().find_map(|(key, value)| {
                                value.get("const")
                                    .or_else(|| {
                                        let values = value.get("enum")?.as_array()?;
                                        (values.len() == 1).then(|| &values[0])
                                    })
                                    .map(|constant| bounded_preflight_diagnostic(format_args!("{key}={constant}")))
                            })
                        });
                    let keys = schema_property_names(branch);
                    let mut keys = if keys.is_empty() {
                        branch.get("enum").or_else(|| branch.get("const"))
                            .or_else(|| branch.get("type"))
                            .map(bounded_preflight_diagnostic).unwrap_or_default()
                    } else {
                        format!("{{{}}}", keys.join(", "))
                    };
                    if let Some(required) = branch.get("required")
                        && required.as_array().is_some_and(|items| !items.is_empty())
                    {
                        keys.push_str(&format!("{REQUIRED_FIELDS}{}", bounded_preflight_diagnostic(required)));
                    }
                    if tag.is_none() && keys.is_empty() {
                        return None;
                    }
                    // Join only when both parts exist, so an undiscriminated
                    // branch does not render with a leading space.
                    Some(match tag {
                        Some(tag) if keys.is_empty() => tag,
                        Some(tag) => format!("{tag} {keys}"),
                        None => keys,
                    })
                })
                .collect::<Vec<_>>();
            if branches.len() > 8 {
                described.push("… [additional alternatives omitted]".into());
            }
            if !described.is_empty() {
                return Some(bounded_preflight_diagnostic(format_args!("accepted forms: {}", described.join(" | "))));
            }
        }
    }

    if properties.is_empty() {
        return None;
    }
    let required = node
        .get("required")
        .and_then(Value::as_array)
        .map(|values| {
            bounded_preflight_diagnostic(Value::Array(values.iter().take(12).map(|value| {
                match value.as_str() {
                    Some(name) => Value::String(bounded_preflight_diagnostic(name)),
                    None => Value::Null,
                }
            }).chain((values.len() > 12).then(|| Value::from("… [additional required fields omitted]"))).collect()))
        })
        .filter(|required| !required.is_empty());
    let mut description = format!("accepted properties: {}", properties.join(", "));
    if let Some(required) = required {
        description.push_str(&format!("{REQUIRED_FIELDS}{required}"));
    }
    Some(bounded_preflight_diagnostic(description))
}

/// Bound formatting itself: truncating `error.to_string()` would first copy the
/// entire rejected argument, and can hide the constraint behind a huge value.
pub(crate) fn bounded_preflight_diagnostic(value: impl std::fmt::Display) -> String {
    struct Bounded(String);
    impl std::fmt::Write for Bounded {
        fn write_str(&mut self, value: &str) -> std::fmt::Result {
            let remaining = 1_024_usize.saturating_sub(self.0.len());
            if value.len() <= remaining {
                self.0.push_str(value);
                return Ok(());
            }
            let mut end = remaining;
            while !value.is_char_boundary(end) {
                end -= 1;
            }
            self.0.push_str(&value[..end]);
            Err(std::fmt::Error)
        }
    }
    let mut bounded = Bounded(String::new());
    if std::fmt::write(&mut bounded, format_args!("{value}")).is_err() {
        bounded.0.push_str("… [diagnostic truncated]");
    }
    bounded.0
}

// Only summarize errors on tail selector items themselves. A root, array,
// sibling, or member error still needs its original independent diagnostic.
// `errors` must be the complete collection for `value`: one error elsewhere
// withdraws the summary.
fn snapshot_tail_errors(
    errors: &[jsonschema::ValidationError<'_>],
    value: &Value,
) -> Option<Vec<usize>> {
    let selectors = value.get("selectors")?.as_array()?;
    if !selectors.iter().any(|item| item["kind"] == "tail") {
        return None;
    }
    let mut indices = Vec::new();
    for error in errors {
        let path = error.instance_path().as_str();
        let index = path.strip_prefix("/selectors/")?.parse::<usize>().ok()?;
        if selectors.get(index)?["kind"] != "tail" {
            return None;
        }
        indices.push(index);
    }
    indices.sort_unstable();
    indices.dedup();
    (!indices.is_empty()).then_some(indices)
}

const MAX_REPEATED_PATHS: usize = 8;

/// An error without its position: what must match for two list items to have
/// made the same mistake.
fn mistake(error: &jsonschema::ValidationError<'_>, base: &str) -> String {
    use jsonschema::error::ValidationErrorKind;
    let path = error.instance_path().as_str();
    let mut mistake = format!("{}|{}|{}", path.strip_prefix(base).unwrap_or(path),
        error.schema_path(), bounded_preflight_diagnostic(error.masked()));
    if let ValidationErrorKind::AnyOf { context }
    | ValidationErrorKind::OneOfNotValid { context } = error.kind()
    {
        for error in context.iter().flatten() {
            mistake.push('\n');
            mistake.push_str(&self::mistake(error, base));
        }
    }
    mistake
}

/// Whether two instance paths differ only in list positions.
fn same_place_in_list(left: &str, right: &str) -> bool {
    let number = |segment: &str| !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit());
    left != right
        && left.split('/').count() == right.split('/').count()
        && left.split('/').zip(right.split('/'))
            .all(|(left, right)| left == right || (number(left) && number(right)))
}

/// Which earlier error each error repeats on another item of the same list.
fn repeated_mistakes(errors: &[jsonschema::ValidationError<'_>]) -> Vec<Option<usize>> {
    let mistakes = errors.iter()
        .map(|error| mistake(error, error.instance_path().as_str()))
        .collect::<Vec<_>>();
    (0..errors.len()).map(|index| (0..index).find(|&first| {
        mistakes[first] == mistakes[index]
            && same_place_in_list(errors[first].instance_path().as_str(), errors[index].instance_path().as_str())
    })).collect()
}

fn repeated_paths<'a>(
    index: usize,
    errors: &'a [jsonschema::ValidationError<'_>],
    repeats: &[Option<usize>],
) -> Vec<&'a str> {
    errors.iter().zip(repeats)
        .filter(|(_, first)| **first == Some(index))
        .map(|(error, _)| error.instance_path().as_str())
        .collect()
}

fn also_at(paths: &[&str]) -> String {
    let shown = paths.iter().take(MAX_REPEATED_PATHS).copied().collect::<Vec<_>>().join(", ");
    let more = paths.len().saturating_sub(MAX_REPEATED_PATHS);
    if more > 0 { format!("Same at {shown} and {more} more") } else { format!("Same at {shown}") }
}

/// Reuse validator facts, never rejected values. Shared by registry preflight
/// and MCP's canonical-schema check after hooks; neither path repairs arguments.
pub(crate) fn argument_schema_diagnostic(
    validator: &jsonschema::Validator,
    schema: &Value,
    value: &Value,
) -> Option<codex_protocol::tool_failure::ToolFailure> {
    argument_schema_diagnostic_with_focus(validator, schema, value, false, None)
        .map(|(failure, _)| failure)
}

/// An evaluator failure is rejected like any unadmitted call, but it is not
/// `InvalidInput`: no argument correction is known to satisfy it.
pub(super) fn is_validator_indeterminate(failure: &codex_protocol::tool_failure::ToolFailure) -> bool {
    failure
        .details
        .as_ref()
        .is_some_and(|details| details.get("validator_indeterminate").is_some())
}

#[derive(Default)]
pub(super) struct SelectorFieldSummary {
    pub(super) fields: Vec<codex_protocol::tool_failure::ToolFieldError>,
    pub(super) complete: bool,
}

pub(super) fn argument_schema_diagnostic_with_focus(
    validator: &jsonschema::Validator,
    schema: &Value,
    value: &Value,
    focus_read_file_selectors: bool,
    // Only native selector tools request branch-specific diagnostics.
    // Use the same validation pass for tail selectors and other kinds.
    tail_selector_errors: Option<&mut Option<Vec<usize>>>,
) -> Option<(codex_protocol::tool_failure::ToolFailure, Option<SelectorFieldSummary>)> {
    use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode, ToolFieldError};

    const MAX_FIELD_PATH_BYTES: usize = 1_024;
    const MAX_FIELD_ERRORS: usize = 12;

    // Only narrow a selector-item union with one explicit, unique kind.
    // Do not suppress other errors (including unknown kinds and root errors).
    fn selected_branch_errors<'a, 'i>(
        error: &'a jsonschema::ValidationError<'i>,
        schema: &Value,
        value: &Value,
    ) -> Option<&'a [jsonschema::ValidationError<'i>]> {
        const SELECTOR_UNION: &str = "/properties/selectors/items/oneOf";
        if error.schema_path().as_str() != SELECTOR_UNION {
            return None;
        }
        let jsonschema::error::ValidationErrorKind::OneOfNotValid { context } = error.kind() else {
            return None;
        };
        let kind = value.pointer(error.instance_path().as_str())?.get("kind")?;
        kind.as_str()?;
        let branches = schema.pointer(SELECTOR_UNION)?.as_array()?;
        if context.len() != branches.len() {
            return None;
        }
        let mut selected = branches.iter().enumerate().filter(|(_, branch)| {
            let shape = &branch["properties"]["kind"];
            shape.get("const") == Some(kind)
                || shape["enum"].as_array().is_some_and(|values| values.len() == 1 && values.first() == Some(kind))
        });
        let (index, _) = selected.next()?;
        if selected.next().is_some() {
            return None;
        }
        let errors = context.get(index)?;
        (!errors.is_empty()).then_some(errors.as_slice())
    }

    /// The only alternative that accepts the value's own type, fields and tag.
    /// Every other one rejects the value itself, so its errors describe a form
    /// the caller did not use. None when no form, or more than one, fits.
    fn fitting_form<'a, 'i>(
        error: &jsonschema::ValidationError<'i>,
        forms: &'a [Vec<jsonschema::ValidationError<'i>>],
    ) -> Option<&'a [jsonschema::ValidationError<'i>]> {
        use jsonschema::error::ValidationErrorKind;
        let value_path = error.instance_path().as_str();
        let rejects_value = |error: &jsonschema::ValidationError<'i>| {
            let path = error.instance_path().as_str();
            let on_value = path == value_path;
            let on_member = path.rsplit_once('/').is_some_and(|(parent, _)| parent == value_path);
            match error.kind() {
                ValidationErrorKind::Required { .. }
                | ValidationErrorKind::AdditionalProperties { .. }
                | ValidationErrorKind::UnevaluatedProperties { .. }
                | ValidationErrorKind::Type { .. } => on_value,
                ValidationErrorKind::Constant { .. } => on_value || on_member,
                ValidationErrorKind::Enum { options } => (on_value || on_member)
                    && options.as_array().is_some_and(|options| options.len() == 1),
                _ => false,
            }
        };
        // A list the bound cut may hide the error that rules its form out.
        if forms.iter().any(|form| form.is_empty() || form.len() > MAX_FIELD_ERRORS) {
            return None;
        }
        let mut fitting = forms.iter().filter(|form| !form.iter().any(rejects_value));
        let form = fitting.next()?;
        fitting.next().is_none().then_some(form.as_slice())
    }

    // Do not put a truncated (and potentially different) JSON Pointer on the
    // wire. Compute the escaped length before copying any caller-provided key.
    fn member_path(parent: &str, name: &str) -> Option<String> {
        let remaining = MAX_FIELD_PATH_BYTES.checked_sub(parent.len().checked_add(1)?)?;
        if name.len() > remaining {
            return None;
        }
        let extra = name.bytes().filter(|byte| matches!(byte, b'~' | b'/')).count();
        if name.len() + extra > remaining {
            return None;
        }
        Some(format!("{parent}/{}", name.replace('~', "~0").replace('/', "~1")))
    }

    fn field_errors(
        error: &jsonschema::ValidationError<'_>,
        schema: &Value,
    ) -> (Vec<ToolFieldError>, bool) {
        use jsonschema::error::ValidationErrorKind;
        let pointer = error.instance_path().as_str();
        if pointer.len() > MAX_FIELD_PATH_BYTES {
            return (Vec::new(), true);
        }
        let mut omitted = false;
        let (paths, expected, correction) = match error.kind() {
            ValidationErrorKind::Required { property } => {
                let path = if let Some(name) = property.as_str() {
                    let Some(path) = member_path(pointer, name) else {
                        return (Vec::new(), true);
                    };
                    path
                } else {
                    pointer.to_string()
                };
                let property_schema = validation_schema(error, schema)
                    .and_then(|node| node.get("properties"))
                    .and_then(|properties| properties.get(property.as_str()?))
                    .or_else(|| schema_at(schema, &path));
                let expected = property_schema.and_then(|node| node.get("enum").or_else(|| node.get("const")).or_else(|| node.get("type")))
                    .map(bounded_preflight_diagnostic)
                    .unwrap_or_else(|| REQUIRED_PROPERTY_VALUE.into());
                (vec![path], expected, SUPPLY_REQUIRED_FIELD)
            }
            ValidationErrorKind::AdditionalProperties { unexpected }
            | ValidationErrorKind::UnevaluatedProperties { unexpected } => (
                unexpected.iter().take(13).filter_map(|name| {
                    let path = member_path(pointer, name);
                    omitted |= path.is_none();
                    path
                }).collect(),
                accepted_shape(error, schema).unwrap_or_else(|| ADVERTISED_PROPERTIES_ONLY.into()),
                REMOVE_UNSUPPORTED_FIELD,
            ),
            // Do not display the rejected key or the nested unmasked instance.
            ValidationErrorKind::PropertyNames { error } => (
                vec![pointer.to_string()], bounded_preflight_diagnostic(error.masked()),
                CORRECT_PROPERTY_NAMES,
            ),
            ValidationErrorKind::AnyOf { .. } | ValidationErrorKind::OneOfNotValid { .. }
            | ValidationErrorKind::OneOfMultipleValid { .. } => (
                vec![pointer.to_string()], accepted_shape(error, schema)
                    .unwrap_or_else(|| SCHEMA_ALTERNATIVES.into()),
                CHOOSE_ALTERNATIVE,
            ),
            ValidationErrorKind::Custom { .. } => (
                vec![pointer.to_string()], CUSTOM_CONSTRAINT.into(),
                CORRECT_CUSTOM_FIELD,
            ),
            ValidationErrorKind::Enum { options } => (
                vec![pointer.to_string()], format!("{ALLOWED_VALUES}{}", bounded_preflight_diagnostic(options)),
                CHOOSE_ALLOWED_VALUE,
            ),
            _ => (vec![pointer.to_string()], bounded_preflight_diagnostic(error.masked()),
                SATISFY_CONSTRAINT),
        };
        let mut expected = Some(expected);
        (paths.into_iter().map(|path| ToolFieldError {
            path,
            expected: expected.take().unwrap_or_else(|| SEE_FIRST_FIELD.into()),
            correction: correction.into(),
        }).collect(), omitted)
    }

    fn describe(error: &jsonschema::ValidationError<'_>, schema: &Value) -> String {
        use jsonschema::error::ValidationErrorKind;

        let message = match error.kind() {
            // jsonschema's masked PropertyNames display delegates to the
            // unmasked nested error, whose instance is the rejected key.
            ValidationErrorKind::PropertyNames { error } => return describe(error, schema),
            ValidationErrorKind::Custom { .. } => "custom schema constraint failed".to_string(),
            ValidationErrorKind::Enum { options } => {
                format!("{ALLOWED_VALUES}{}", bounded_preflight_diagnostic(options))
            }
            _ => bounded_preflight_diagnostic(error.masked()),
        };
        let pointer = error.instance_path().as_str();
        let path = bounded_preflight_diagnostic(format_args!("${pointer}"));
        let constraint = bounded_preflight_diagnostic(error.schema_path());
        let mut description = format!("{path}: {message} (schema {constraint})");
        // These kinds already state the shape as the field error's `expected`.
        let shape_in_field = matches!(error.kind(),
            ValidationErrorKind::AdditionalProperties { .. } | ValidationErrorKind::UnevaluatedProperties { .. }
            | ValidationErrorKind::AnyOf { .. } | ValidationErrorKind::OneOfNotValid { .. }
            | ValidationErrorKind::OneOfMultipleValid { .. });
        if !shape_in_field && let Some(shape) = accepted_shape(error, schema) {
            description.push_str(&format!(" ({})", bounded_preflight_diagnostic(shape)));
        }
        description
    }

    fn append(
        error: &jsonschema::ValidationError<'_>,
        schema: &Value,
        messages: &mut Vec<String>,
        fields: &mut Vec<ToolFieldError>,
        remaining: &mut usize,
    ) -> bool {
        use jsonschema::error::ValidationErrorKind;

        if *remaining == 0 {
            return true;
        }
        let forms = match error.kind() {
            ValidationErrorKind::AnyOf { context }
            | ValidationErrorKind::OneOfNotValid { context } => context.as_slice(),
            _ => &[],
        };
        // Name the mistake inside the form in use. The union itself and the
        // forms not in use would otherwise fill the bounded message first.
        if let Some(form) = fitting_form(error, forms) {
            let mut omitted = false;
            let repeats = repeated_mistakes(form);
            for index in (0..form.len()).filter(|&index| repeats[index].is_none()) {
                omitted |= append_with_repeats(index, form, &repeats, schema, messages, fields, remaining);
            }
            return omitted;
        }
        *remaining -= 1;
        messages.push(describe(error, schema));
        let (rejected_fields, incomplete_paths) = field_errors(error, schema);
        let mut omitted = incomplete_paths || fields.len() + rejected_fields.len() > MAX_FIELD_ERRORS;
        fields.extend(rejected_fields.into_iter().take(MAX_FIELD_ERRORS.saturating_sub(fields.len())));
        // The union's own `expected` lists what each form requires. Forms that
        // only miss required fields add nothing to it.
        if forms.iter().flatten().all(|branch| matches!(branch.kind(), ValidationErrorKind::Required { .. })
            && branch.instance_path().as_str() == error.instance_path().as_str())
        {
            return omitted;
        }
        // Branch errors are supplied by this validation, not another pass
        // or a guessed choice of the caller's intended branch.
        for branch in forms {
            for error in branch {
                if *remaining == 0 {
                    return true;
                }
                omitted |= append(error, schema, messages, fields, remaining);
            }
        }
        omitted
    }

    /// Appends one mistake and names the other list items that repeat it.
    fn append_with_repeats(
        index: usize,
        errors: &[jsonschema::ValidationError<'_>],
        repeats: &[Option<usize>],
        schema: &Value,
        messages: &mut Vec<String>,
        fields: &mut Vec<ToolFieldError>,
        remaining: &mut usize,
    ) -> bool {
        let (first_message, first_field) = (messages.len(), fields.len());
        let omitted = append(&errors[index], schema, messages, fields, remaining);
        let paths = repeated_paths(index, errors, repeats);
        if !paths.is_empty() {
            let also_at = bounded_preflight_diagnostic(also_at(&paths));
            if let Some(message) = messages.get_mut(first_message) {
                message.push_str(&format!(" ({also_at})"));
            }
            if let Some(field) = fields.get_mut(first_field) {
                field.correction.push_str(&format!(" {also_at}."));
            }
        }
        omitted
    }

    let collection_started = Instant::now();
    // The display below reads at most MAX_FIELD_ERRORS errors from any one
    // list and only notes whether another exists, so collection stops one
    // past that limit. Keep read_file's full collection, but only narrow
    // bounded read_tool_output diagnostics when no root errors were omitted.
    let limit = if focus_read_file_selectors { usize::MAX } else { MAX_FIELD_ERRORS + 1 };
    let jsonschema::BoundedErrors { errors, truncated, .. } =
        validator.iter_errors_bounded(value, limit);
    let focus_selectors = tail_selector_errors.is_some() && !truncated;
    if focus_selectors && let Some(tail_selector_errors) = tail_selector_errors {
        *tail_selector_errors = snapshot_tail_errors(&errors, value);
    }
    // Keep what was materialized beyond the four shown errors observable;
    // `truncated` marks the count as a lower bound.
    let materialized = errors.len();
    if materialized > 4 {
        tracing::event!(target: "codex_core::tools::registry", tracing::Level::INFO, {
            event.name = "codex.schema_validation.errors_materialized",
            site = "tool_arguments",
            materialized,
            truncated,
            shown_limit = 4,
            elapsed_us = u64::try_from(collection_started.elapsed().as_micros()).unwrap_or(u64::MAX),
        });
    }
    let mut messages = Vec::new();
    let mut fields = Vec::new();
    let mut remaining = MAX_FIELD_ERRORS;
    // A nested list the bound cut holds more than MAX_FIELD_ERRORS errors,
    // and `append` reads at most that many before reporting the next as
    // omitted, so a cut list that is shown marks itself. One that is never
    // shown (a branch the schema went on to accept, or a context this
    // display does not enter) is not an omission of this diagnostic.
    let mut omitted = truncated;
    let mut focused = focus_selectors.then(|| SelectorFieldSummary {
        complete: true,
        ..Default::default()
    });
    // One entry per distinct mistake: a list whose items all repeat it would
    // otherwise spend the whole budget on copies.
    let considered = &errors[..errors.len().min(MAX_FIELD_ERRORS + 1)];
    omitted |= considered.len() < errors.len();
    let repeats = repeated_mistakes(considered);
    let mut shown = 0;
    let mut example = None;
    for (index, error) in considered.iter().enumerate() {
        // Keep the evaluator failure distinct from a proved violation. It
        // names no accepted shape to correct towards, so it carries no field
        // errors and never asks the caller to satisfy the constraint.
        if let Some(reason) = validator_indeterminate_reason(error) {
            let pointer = error.instance_path().as_str();
            let schema_pointer = error.schema_path().as_str();
            tracing::warn!(target: "codex_core::tools::registry", reason, schema_pointer, "argument validator indeterminate; not classified as invalid input");
            let mut failure = ToolFailure::no_effects(ToolFailureCode::Failed, format!(
                "{}; the argument validator could not evaluate this schema pattern for the supplied value, so the call was neither accepted nor proved invalid",
                describe(error, schema),
            ));
            failure.safe_next_actions = vec![
                VALIDATOR_LIMITATION.into(),
            ];
            // As with field paths, never put a truncated pointer on the wire.
            let bounded_pointer = |pointer: &str| (pointer.len() <= MAX_FIELD_PATH_BYTES).then(|| pointer.to_string());
            failure.details = Some(serde_json::json!({"validator_indeterminate": {
                "reason": reason,
                "instance_pointer": bounded_pointer(pointer),
                "schema_pointer": bounded_pointer(schema_pointer),
            }}));
            return Some((failure, None));
        }
        if repeats[index].is_some() {
            // Named with the first occurrence; only the focus below needs it.
        } else if shown < 4 {
            shown += 1;
            omitted |= append_with_repeats(
                index, considered, &repeats, schema, &mut messages, &mut fields, &mut remaining,
            );
            if index == 0 && !focus_selectors && !focus_read_file_selectors {
                let forms = match error.kind() {
                    jsonschema::error::ValidationErrorKind::AnyOf { context }
                    | jsonschema::error::ValidationErrorKind::OneOfNotValid { context } => context.as_slice(),
                    _ => &[],
                };
                let (siblings, sibling_repeats) = match fitting_form(error, forms) {
                    Some(form) => (form, repeated_mistakes(form)),
                    None => (considered, repeats.clone()),
                };
                let mistake = &siblings[0];
                let pointer = mistake.instance_path().as_str();
                let mut places = repeated_paths(0, siblings, &sibling_repeats);
                places.push(pointer);
                example = validation_schema(mistake, schema)
                    .and_then(|node| example::accepted_example(validator, schema, node, value, &places))
                    .map(|example| format!("; an accepted value for ${pointer}: {example}"));
            }
        } else {
            // Keep the existing four-error budget and lookahead. A focus
            // that would need to inspect more top-level errors is incomplete.
            omitted = true;
            focused = None;
            break;
        }
        if let Some(summary) = &mut focused {
            if let Some(selected) = selected_branch_errors(error, schema, value) {
                for child in selected {
                    if summary.fields.len() == MAX_FIELD_ERRORS {
                        summary.complete = false;
                        break;
                    }
                    let (selected_fields, incomplete_paths) = field_errors(child, schema);
                    let slots = MAX_FIELD_ERRORS - summary.fields.len();
                    summary.complete &= !incomplete_paths && selected_fields.len() <= slots;
                    summary.fields.extend(selected_fields.into_iter().take(slots));
                }
            } else {
                focused = None;
            }
        }
    }
    if messages.is_empty() {
        return None;
    }
    fn limit_field_bytes(fields: &mut Vec<ToolFieldError>) -> bool {
        let mut remaining = 8_192_usize;
        let count = fields.iter().take_while(|field| {
            let bytes = field.path.len() + field.expected.len() + field.correction.len();
            if bytes > remaining { return false; }
            remaining -= bytes;
            true
        }).count();
        let omitted = count < fields.len();
        fields.truncate(count);
        omitted
    }
    omitted |= limit_field_bytes(&mut fields);
    if let Some(summary) = &mut focused {
        summary.complete &= !limit_field_bytes(&mut summary.fields);
    }
    if omitted {
        messages.push("additional errors omitted".to_string());
    }
    let mut message = bounded_preflight_diagnostic(messages.join("; "));
    if let Some(example) = example.filter(|example| example.len() <= 1_024) {
        message.push_str(&example);
    }
    let mut failure = ToolFailure::no_effects(ToolFailureCode::InvalidInput, message);
    failure.field_errors = fields;
    failure.details = Some(serde_json::json!({"field_errors_complete": !omitted}));
    Some((failure, focused.filter(|summary| !summary.fields.is_empty())))
}

/// Names a regex match the validator could not finish. The vendor reports it
/// as its whole result when the outcomes it tried disagree or exceed its
/// search bound, so the value is neither accepted nor proved invalid.
pub(crate) fn validator_indeterminate_reason(
    error: &jsonschema::ValidationError<'_>,
) -> Option<&'static str> {
    use jsonschema::error::ValidationErrorKind;
    match error.kind() {
        ValidationErrorKind::BacktrackLimitExceeded { .. } => Some("backtrack_limit"),
        ValidationErrorKind::RegexEngineFailure { .. } => Some("regex_engine_failure"),
        _ => None,
    }
}
