use std::collections::BTreeMap;

use super::Aggregate;
use super::AggregateKind;
use super::Capture;
use super::descriptor_field;
use super::identity;
use crate::runtime::RuntimeState;

const AGGREGATE_MEMBERS: u32 = 1024;

fn descriptor_matches<'s>(
    scope: &mut v8::PinScope<'s, '_>, object: v8::Local<'s, v8::Object>,
    key: v8::Local<'s, v8::Name>, field: &str, expected: v8::Local<'s, v8::Value>,
) -> bool {
    descriptor_field(scope, object, key, field).is_some_and(|value| value.strict_equals(expected))
}

/// Bootstrap invoked once from promise_aggregates.js. The proxy traps only
/// calls; properties, descriptors and constructability come from the builtin.
/// Keeping the apply trap native avoids JS wrapper frames and forwards the
/// engine-provided raw receiver (including undefined and primitive receivers).
pub(in crate::runtime) fn aggregate(
    scope: &mut v8::PinScope<'_, '_>, _bootstrap: bool,
    constructor: v8::Local<'_, v8::Value>, prototypes: v8::Local<'_, v8::Value>,
) {
    let _ = install_aggregates(scope, constructor, prototypes);
}

fn install_aggregates<'s>(
    scope: &mut v8::PinScope<'s, '_>, constructor: v8::Local<'_, v8::Value>,
    prototypes: v8::Local<'_, v8::Value>,
) -> Option<()> {
    let constructor = v8::Local::new(scope, v8::Local::<v8::Object>::try_from(constructor).ok()?);
    let prototypes = v8::Local::<v8::Array>::try_from(prototypes).ok()?;
    let array = v8::Local::<v8::Object>::try_from(prototypes.get_index(scope, 0)?).ok()?;
    let array_iterator = v8::Local::<v8::Object>::try_from(prototypes.get_index(scope, 1)?).ok()?;
    let species_key = v8::Local::<v8::Name>::try_from(prototypes.get_index(scope, 2)?).ok()?;
    let prototype_key = v8::String::new(scope, "prototype")?;
    let resolve_key = v8::String::new(scope, "resolve")?;
    let then_key = v8::String::new(scope, "then")?;
    let next_key = v8::String::new(scope, "next")?;
    let iterator_key = v8::Symbol::get_iterator(scope);
    let prototype = v8::Local::<v8::Object>::try_from(
        descriptor_field(scope, constructor, prototype_key.into(), "value")?
    ).ok()?;
    let resolve = descriptor_field(scope, constructor, resolve_key.into(), "value")?;
    let then = descriptor_field(scope, prototype, then_key.into(), "value")?;
    let iterator = descriptor_field(scope, array, iterator_key.into(), "value")?;
    let next = descriptor_field(scope, array_iterator, next_key.into(), "value")?;
    let species = descriptor_field(scope, constructor, species_key, "get")?;
    let intrinsics = v8::Array::new_with_elements(scope, &[
        constructor.into(), prototype.into(), resolve, then, array.into(),
        array_iterator.into(), iterator, next, species_key.into(), species,
    ]);
    let apply = v8::String::new(scope, "apply")?;
    for (kind, name) in ["all", "allSettled", "race", "any"].into_iter().enumerate() {
        let key = v8::String::new(scope, name)?;
        let original = v8::Local::<v8::Object>::try_from(
            descriptor_field(scope, constructor, key.into(), "value")?
        ).ok()?;
        let mode = v8::Integer::new_from_unsigned(scope, kind as u32);
        let data = v8::Array::new_with_elements(scope, &[mode.into(), intrinsics.into()]);
        let trap = v8::Function::builder(apply_aggregate).data(data.into()).build(scope)?;
        let handler = v8::Object::new(scope);
        let null = v8::null(scope);
        if handler.set_prototype(scope, null.into()) != Some(true)
            || handler.create_data_property(scope, apply.into(), trap.into()) != Some(true)
        { return None; }
        let proxy = v8::Proxy::new(scope, original, handler)?;
        if constructor.define_own_property(scope, key.into(), proxy.into(), v8::PropertyAttribute::DONT_ENUM)
            != Some(true) { return None; }
    }
    Some(())
}

fn aggregate_members<'s>(
    scope: &mut v8::PinScope<'s, '_>, intrinsics: v8::Local<'s, v8::Array>,
    input: v8::Local<'s, v8::Value>,
) -> Option<Vec<Option<usize>>> {
    if input.is_proxy() { return None; }
    let input = v8::Local::<v8::Array>::try_from(input).ok()?;
    if input.length() > AGGREGATE_MEMBERS { return None; }
    let constructor = v8::Local::<v8::Object>::try_from(intrinsics.get_index(scope, 0)?).ok()?;
    let prototype = v8::Local::<v8::Object>::try_from(intrinsics.get_index(scope, 1)?).ok()?;
    let expected_resolve = intrinsics.get_index(scope, 2)?;
    let expected_then = intrinsics.get_index(scope, 3)?;
    let array = v8::Local::<v8::Object>::try_from(intrinsics.get_index(scope, 4)?).ok()?;
    let array_iterator = v8::Local::<v8::Object>::try_from(intrinsics.get_index(scope, 5)?).ok()?;
    let expected_iterator = intrinsics.get_index(scope, 6)?;
    let expected_next = intrinsics.get_index(scope, 7)?;
    let species_key = v8::Local::<v8::Name>::try_from(intrinsics.get_index(scope, 8)?).ok()?;
    let expected_species = intrinsics.get_index(scope, 9)?;
    let resolve = v8::String::new(scope, "resolve")?;
    let then = v8::String::new(scope, "then")?;
    let ctor = v8::String::new(scope, "constructor")?;
    let iterator = v8::Symbol::get_iterator(scope);
    let next = v8::String::new(scope, "next")?;
    if !input.get_prototype(scope)?.strict_equals(array.into())
        || input.has_own_property(scope, iterator.into()) != Some(false)
        || !descriptor_matches(scope, array, iterator.into(), "value", expected_iterator)
        || !descriptor_matches(scope, array_iterator, next.into(), "value", expected_next)
        || !descriptor_matches(scope, constructor, resolve.into(), "value", expected_resolve)
        || !descriptor_matches(scope, constructor, species_key, "get", expected_species)
        || !descriptor_matches(scope, prototype, then.into(), "value", expected_then)
        || !descriptor_matches(scope, prototype, ctor.into(), "value", constructor.into())
    { return None; }

    let mut members = Vec::with_capacity(input.length() as usize);
    for index in 0..input.length() {
        let key = v8::Integer::new_from_unsigned(scope, index).to_string(scope)?;
        // No array hole, inherited index, or accessor is read here. The actual
        // builtin still receives the original iterable on the unknown path.
        let member = descriptor_field(scope, input.into(), key.into(), "value")?;
        if !member.is_object() { members.push(None); continue; }
        let promise = v8::Local::<v8::Promise>::try_from(member).ok()?;
        if !promise.get_prototype(scope)?.strict_equals(prototype.into())
            || promise.has_own_property(scope, then.into()) != Some(false)
            || promise.has_own_property(scope, ctor.into()) != Some(false)
        { return None; }
        members.push(Some(identity(scope, promise)?));
    }
    Some(members)
}

fn bound_reactions(
    capture: &Capture, first: usize, members: Vec<Option<usize>>,
) -> Option<BTreeMap<usize, Option<usize>>> {
    if capture.dropped { return None; }
    // Intrinsic then makes exactly one child promise per actual member. Its
    // Init hook reports the reaction parent, including primitive normalization.
    let mut children = capture.promises.get(first..)?.iter().enumerate()
        .filter_map(|(offset, row)| row.parent.map(|parent| (first + offset, parent)));
    let mut reactions = BTreeMap::new();
    for member in members {
        let (child, parent) = children.next()?;
        if member.map_or_else(|| !(first..child).contains(&parent), |id| id != parent) {
            return None;
        }
        reactions.insert(child, member);
    }
    children.next().is_none().then_some(reactions)
}

fn apply_aggregate(
    scope: &mut v8::PinScope<'_, '_>, args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Ok(original) = v8::Local::<v8::Function>::try_from(args.get(0)) else { return; };
    let this = args.get(1);
    // Proxy apply supplies this private dense arguments array, not the iterable.
    let Ok(argv) = v8::Local::<v8::Array>::try_from(args.get(2)) else { return; };
    let argument = if argv.length() == 0 { None } else { argv.get_index(scope, 0) };
    let data = v8::Local::<v8::Array>::try_from(args.data()).ok();
    let mode = data.and_then(|data| data.get_index(scope, 0))
        .and_then(|mode| v8::Local::<v8::Uint32>::try_from(mode).ok());
    let kind = mode.and_then(|mode| match mode.value() {
        0 => Some(AggregateKind::All),
        1 => Some(AggregateKind::AllSettled),
        2 => Some(AggregateKind::Race),
        3 => Some(AggregateKind::Any),
        _ => None,
    });
    let intrinsics = data.and_then(|data| data.get_index(scope, 1))
        .and_then(|value| v8::Local::<v8::Array>::try_from(value).ok());
    let intrinsic_receiver = intrinsics.and_then(|data| data.get_index(scope, 0))
        .is_some_and(|constructor| this.strict_equals(constructor));
    let captured = if intrinsic_receiver {
        intrinsics.zip(argument)
            .and_then(|(intrinsics, input)| aggregate_members(scope, intrinsics, input))
            .zip(scope.get_slot::<RuntimeState>().map(|state| state.causal.promises.len()))
    } else { None };

    // The statics have one input parameter. Any surplus arguments are ignored
    // by the original builtin regardless of receiver.
    let Some(result) = original.call(scope, this, argument.as_slice()) else { return; };
    retval.set(result);

    if !intrinsic_receiver { return; }
    let Ok(promise) = v8::Local::<v8::Promise>::try_from(result) else { return; };
    let Some(id) = identity(scope, promise) else { return; };
    let reactions = captured.and_then(|(members, first)| {
        if id < first { return None; }
        bound_reactions(&scope.get_slot::<RuntimeState>()?.causal, first, members)
    });
    let aggregate = match (kind, reactions, promise.state()) {
        (Some(_), Some(reactions), v8::PromiseState::Fulfilled | v8::PromiseState::Rejected)
            if reactions.is_empty() => Aggregate::Consumed(Vec::new()),
        (Some(kind), Some(reactions), v8::PromiseState::Pending) if !reactions.is_empty() =>
            Aggregate::Pending { kind, reactions, probe: Some(v8::Weak::new(scope, promise)) },
        _ => Aggregate::Unknown,
    };
    if let Some(row) = scope.get_slot_mut::<RuntimeState>()
        .and_then(|state| state.causal.promises.get_mut(id)) {
        row.aggregate = Some(aggregate);
    }
}
