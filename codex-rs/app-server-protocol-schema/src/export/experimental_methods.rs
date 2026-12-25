//! Owns the set of experimental methods with their payload type names.

use std::collections::HashSet;

use codex_app_server_protocol_types as types;
use types::schema_support::EXPERIMENTAL_CLIENT_METHODS;
use types::schema_support::EXPERIMENTAL_CLIENT_METHOD_PARAM_TYPES;
use types::schema_support::EXPERIMENTAL_CLIENT_METHOD_RESPONSE_TYPES;
use types::schema_support::EXPERIMENTAL_SERVER_METHODS;
use types::schema_support::EXPERIMENTAL_SERVER_METHOD_PARAM_TYPES;
use types::schema_support::EXPERIMENTAL_SERVER_METHOD_RESPONSE_TYPES;
use types::schema_support::EXPERIMENTAL_SERVER_NOTIFICATION_METHODS;
use types::schema_support::EXPERIMENTAL_SERVER_NOTIFICATION_PAYLOAD_TYPES;

pub(super) fn experimental_methods() -> HashSet<&'static str> {
    EXPERIMENTAL_CLIENT_METHODS
        .iter()
        .chain(EXPERIMENTAL_SERVER_METHODS)
        .chain(EXPERIMENTAL_SERVER_NOTIFICATION_METHODS)
        .copied()
        .filter(|method| !method.is_empty())
        .collect()
}

pub(super) fn experimental_method_types() -> HashSet<String> {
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
            // Option aliases have no declaration of their own in either export.
            if matches!(name, "NullableRemoteControlEnableParams" | "NullableRemoteControlDisableParams") {
                out.insert(name.trim_start_matches("Nullable").to_owned());
            }
        }
    }
}
