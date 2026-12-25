//! Owns the identity by which one command attempt is compared with another.

use std::collections::HashMap;

use sha2::Digest;
use sha2::Sha256;

pub(super) fn validation_environment_hash(env: &HashMap<String, String>) -> String {
    let mut entries = env.iter().collect::<Vec<_>>();
    entries.sort_by_key(|(name, _)| *name);
    let mut digest = Sha256::new();
    for (name, value) in entries {
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update(value.as_bytes());
        digest.update([0xff]);
    }
    hex::encode(digest.finalize())
}
