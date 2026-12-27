//! Owns the small private facts that helpers keep between cells of one session.

use super::super::RuntimeState;

const MAX_FACTS: usize = 4096;
const MAX_FACT_BYTES: usize = 64 * 1024;

/// Private to the workflow closure. One argument returns the noted value, two
/// also replace it and null forgets it. A missing fact proves nothing: old
/// facts are dropped at the limit and all of them end with the runtime.
pub(in crate::runtime) fn session_fact(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let mut text = |index| {
        let value = v8::Local::<v8::String>::try_from(args.get(index)).ok()?;
        super::super::value::bounded_string(scope, value, MAX_FACT_BYTES).ok()
    };
    let Some(key) = text(0) else { return };
    let next = text(1);
    let Some(state) = scope.get_slot::<RuntimeState>() else { return };
    let mut evidence = state.preimages.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let facts = &mut evidence.facts;
    let index = facts.iter().position(|(name, _)| *name == key);
    let previous = if args.length() == 1 {
        index.map(|index| facts[index].1.clone())
    } else {
        let previous = index.and_then(|index| facts.remove(index)).map(|(_, value)| value);
        if let Some(next) = next {
            if facts.len() >= MAX_FACTS {
                facts.pop_front();
            }
            facts.push_back((key, next));
        }
        previous
    };
    drop(evidence);
    if let Some(previous) = previous.and_then(|value| v8::String::new(scope, &value)) {
        retval.set(previous.into());
    }
}
