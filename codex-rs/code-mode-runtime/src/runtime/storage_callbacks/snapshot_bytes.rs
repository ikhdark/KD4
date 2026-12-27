//! Owns the private byte operations on file snapshots.

use super::super::MAX_SESSION_STORED_VALUE_BYTES;
use super::super::RuntimeState;

/// Private to the workflow closure. One argument hashes UTF-8, two retain
/// a revision, three look it up by its framed key and expected digest.
pub(in crate::runtime) fn snapshot_bytes(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    use sha2::Digest;
    let Ok(input) = v8::Local::<v8::String>::try_from(args.get(0)) else { return };
    let Ok(input) = super::super::value::bounded_string(scope, input, MAX_SESSION_STORED_VALUE_BYTES) else { return };
    if args.length() == 1 {
        let hash = hex::encode(sha2::Sha256::digest(input.as_bytes()));
        if let Some(hash) = v8::String::new(scope, &hash) { retval.set(hash.into()); }
        return;
    }
    let Ok(path) = v8::Local::<v8::String>::try_from(args.get(1)) else { return };
    let Ok(path) = super::super::value::bounded_string(scope, path, 128 * 1024) else { return };
    let Some(state) = scope.get_slot::<RuntimeState>() else { return };
    let mut evidence = state.preimages.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let cache = &mut evidence.revisions;
    if args.length() == 2 {
        // The key includes the expected SHA-256; recheck on retrieval.
        let Ok((_, _, hash)) = serde_json::from_str::<(String, String, String)>(&path) else { return };
        if hash != hex::encode(sha2::Sha256::digest(input.as_bytes())) { return }
        cache.retain(|(key, _, _)| *key != path);
        let mut size = cache.iter().map(|(k, _, body)| k.len() + body.len()).sum::<usize>();
        while cache.len() >= 256 || size + input.len() + path.len() > MAX_SESSION_STORED_VALUE_BYTES + 128 * 1024 {
            let Some((key, _, body)) = cache.pop_front() else { return };
            size -= key.len() + body.len();
        }
        cache.push_back((path, hash, input.into()));
        return;
    }
    let Some(index) = cache.iter().position(|(key, hash, _)| *key == input && *hash == path) else { return };
    let Some(entry) = cache.remove(index) else { return };
    let content = std::sync::Arc::clone(&entry.2);
    cache.push_back(entry);
    drop(evidence);
    if let Some(text) = v8::String::new(scope, &content) { retval.set(text.into()); }
}
