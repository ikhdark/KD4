//! Owns the expiry of stored search cursors.

use super::super::RuntimeState;

/// Enumerate only the bounded, versioned search-helper namespace. Do not
/// convert retained result bodies back to V8 just to reclaim their quota.
pub(in crate::runtime) fn expired_search_keys_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Some(now) = args.get(0).integer_value(scope).and_then(|now| u64::try_from(now).ok()) else {
        return;
    };
    let Some(state) = scope.get_slot::<RuntimeState>() else { return; };
    #[derive(serde::Deserialize)]
    struct LegacyTraversalExpiry {
        version: u64,
        expires_at: u64,
    }
    let keys: Vec<_> = state.stored_values.iter().filter(|(key, value)| {
        if let Some(id) = key.strip_prefix("__search_files_v1_") {
            // Legacy keys have no time prefix. Read only expiry metadata, not
            // the result into V8 or an owned JSON value.
            return !id.is_empty()
                && id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                && value.serialized.as_ref().is_some_and(|raw| {
                    serde_json::from_str::<LegacyTraversalExpiry>(raw.get())
                        .is_ok_and(|meta| meta.version == 1 && meta.expires_at <= now)
                });
        }
        key.strip_prefix("__search_files_v2_")
            .and_then(|rest| rest.split_once('_'))
            .is_some_and(|(expiry, nonce)| {
                expiry.len() == 13 && !nonce.is_empty()
                    && nonce.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                    && expiry.parse::<u64>().is_ok_and(|expiry| expiry <= now)
            })
    }).map(|(key, _)| key.clone()).collect();
    let result = v8::Array::new(scope, 0);
    for (index, key) in keys.into_iter().enumerate() {
        let Some(key) = v8::String::new(scope, &key) else { return; };
        if result.set_index(scope, index as u32, key.into()) != Some(true) { return; }
    }
    retval.set(result.into());
}
