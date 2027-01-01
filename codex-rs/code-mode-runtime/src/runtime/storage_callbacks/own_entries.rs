//! Frees storage that KD4 itself filled before a script has to.

use super::super::MAX_SESSION_STORED_VALUES;
use super::super::MAX_SESSION_STORED_VALUE_BYTES;
use super::super::MAX_STORED_WRITES;
use super::super::RuntimeState;
use super::super::StoredValue;

/// Drafts and cursors that helpers store on their own. Each is a copy of something that can be
/// written or searched again.
const OWN_PREFIXES: [&str; 3] = ["__search_files_v2_", "edit_source:", "patch_plan:"];
/// From here on a value of ordinary size may no longer fit.
const CROWDED_BYTES: usize = MAX_SESSION_STORED_VALUE_BYTES / 4 * 3;

/// Removes drafts that this cell is not known to have read (a listing ends the record of reads), in the order of their kind and name, until there is
/// room for `key`. Values that a script stored stay.
pub(super) fn make_room(state: &mut RuntimeState, key: &str) {
    let crowded = |state: &RuntimeState| {
        (state.stored_values.len() >= MAX_SESSION_STORED_VALUES && !state.stored_values.contains_key(key))
            || state.total_stored_value_bytes > CROWDED_BYTES
    };
    if !crowded(state) {
        return;
    }
    let mut own = state.stored_values.keys()
        .filter(|name| name.as_str() != key
            && state.stored_value_reads.as_ref().is_none_or(|reads| !reads.contains(*name)))
        .filter_map(|name| Some((OWN_PREFIXES.iter().position(|prefix| name.starts_with(prefix))?, name.clone())))
        .collect::<Vec<_>>();
    own.sort_unstable();
    for (_, name) in own {
        if !crowded(state) || state.stored_value_writes.len() + 1 >= MAX_STORED_WRITES {
            return;
        }
        if let Some(removed) = state.stored_values.remove(&name) {
            state.total_stored_value_bytes -= removed.bytes;
            state.stored_value_writes.insert(name.clone(), StoredValue::deletion(&name));
        }
    }
}