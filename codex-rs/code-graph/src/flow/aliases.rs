//! Which other places change when a value is changed through one of its names.

use super::graph::PlaceId;
use super::graph::Places;

/// A value with more second names than this is followed through the first ones only.
const MAX_ALIASES: usize = 32;

/// Record that changing the content of `name` changes `target`.
pub(super) fn link(places: &mut Places, name: PlaceId, target: PlaceId) {
    let var = places.var(name);
    if var == places.var(target) {
        return;
    }
    let variable = &mut places.vars[var as usize];
    variable.reference = true;
    if variable.aliases.len() < MAX_ALIASES && !variable.aliases.contains(&(name, target)) {
        variable.aliases.push((name, target));
    }
}

/// The places that change along with the content of `place`, without `place` itself.
pub(super) fn changed_with(places: &Places, place: PlaceId) -> Vec<PlaceId> {
    let mut changed = vec![place];
    let mut next = 0;
    while next < changed.len() && changed.len() < MAX_ALIASES {
        let current = changed[next];
        next += 1;
        for &(name, target) in &places.variable(current).aliases {
            // Changing a whole value says nothing about a field that was copied out of it.
            if places.contains(name, current) && !changed.contains(&target) {
                changed.push(target);
            }
        }
    }
    changed.remove(0);
    changed
}

/// Record that two places may be handles to one shared value, such as an `Arc` and its clone.
pub(super) fn link_clones(places: &mut Places, left: PlaceId, right: PlaceId) {
    for (own, other) in [(left, right), (right, left)] {
        let var = places.var(own);
        let clones = &mut places.vars[var as usize].clones;
        if clones.len() < MAX_ALIASES && !clones.contains(&other) {
            clones.push(other);
        }
    }
}
