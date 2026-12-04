#![cfg(all(feature = "registry", feature = "std"))]

use super::*;
use crate::{
    filter::FilterFn,
    registry::{LookupSpan, Registry},
};
use alloc::{boxed::Box, vec, vec::Vec};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tracing_core::{callsite::Callsite, dispatcher, metadata, span::Current, Level};

#[derive(Clone)]
struct Recorder(Arc<AtomicUsize>);

impl<S: Subscriber> Layer<S> for Recorder {
    fn on_event(&self, _: &Event<'_>, _: Context<'_, S>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn and_then_preserves_filtered_branch_hints() {
    for swap in [false, true] {
        let trace_count = Arc::new(AtomicUsize::new(0));
        let info_count = Arc::new(AtomicUsize::new(0));
        let trace = Recorder(trace_count.clone()).with_filter(LevelFilter::TRACE);
        let info = Recorder(info_count.clone()).with_filter(LevelFilter::INFO);
        let tree = if swap {
            trace.and_then(info)
        } else {
            info.and_then(trace)
        };
        let subscriber = Registry::default().with(tree);
        assert_eq!(
            Subscriber::max_level_hint(&subscriber),
            Some(LevelFilter::TRACE)
        );
        let dispatch = Dispatch::new(subscriber);
        dispatcher::with_default(&dispatch, || {
            tracing::trace!(target: "tree_keeps_trace_branch", "trace");
            tracing::info!(target: "tree_keeps_trace_branch", "info");
        });
        assert_eq!(trace_count.load(Ordering::Relaxed), 2);
        assert_eq!(info_count.load(Ordering::Relaxed), 1);
    }

    let tree = Recorder(Arc::new(AtomicUsize::new(0)))
        .with_filter(LevelFilter::TRACE)
        .and_then(None::<Identity>);
    let subscriber = Registry::default().with(Identity::new()).with(tree);
    assert_eq!(
        Subscriber::max_level_hint(&subscriber),
        Some(LevelFilter::TRACE)
    );
}

#[test]
fn empty_vectors_do_not_suppress_another_layer() {
    fn firing<S: Subscriber + Send + Sync>(subscriber: S, count: Arc<AtomicUsize>) {
        assert_eq!(Subscriber::max_level_hint(&subscriber), None);
        let dispatch = Dispatch::new(subscriber);
        dispatcher::with_default(&dispatch, || {
            tracing::debug!(target: "empty_sibling_does_not_mute", "event");
        });
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    let count = Arc::new(AtomicUsize::new(0));
    firing(
        Registry::default()
            .with(Recorder(count.clone()))
            .with(Vec::<Identity>::new()),
        count,
    );
    let count = Arc::new(AtomicUsize::new(0));
    firing(
        Registry::default()
            .with(Vec::<Identity>::new())
            .with(Recorder(count.clone())),
        count,
    );
    let count = Arc::new(AtomicUsize::new(0));
    firing(
        Registry::default().with(Recorder(count.clone()).and_then(Vec::<Identity>::new())),
        count,
    );
    let count = Arc::new(AtomicUsize::new(0));
    firing(
        Registry::default().with(Vec::<Identity>::new().and_then(Recorder(count.clone()))),
        count,
    );
}

#[test]
fn vector_global_interest_matches_enabled() {
    #[derive(Clone)]
    struct Probe(Interest, bool, Arc<AtomicUsize>);

    impl<S: Subscriber> Layer<S> for Probe {
        fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
            self.0.clone()
        }
        fn enabled(&self, _: &Metadata<'_>, _: Context<'_, S>) -> bool {
            self.1
        }
        fn on_event(&self, _: &Event<'_>, _: Context<'_, S>) {
            self.2.fetch_add(1, Ordering::Relaxed);
        }
    }

    let site = tracing::callsite! {
        name: "vector_global_interest_matches_enabled",
        kind: metadata::Kind::EVENT,
        level: Level::INFO,
        fields: value
    };

    for (global, allowed) in [
        (Interest::never(), false),
        (Interest::sometimes(), false),
        (Interest::sometimes(), true),
        (Interest::always(), true),
    ] {
        for swap in [false, true] {
            let count = Arc::new(AtomicUsize::new(0));
            let variable = Probe(global.clone(), allowed, count.clone());
            let recorder = Probe(Interest::always(), true, count.clone());
            let probes = if swap {
                vec![recorder, variable]
            } else {
                vec![variable, recorder]
            };
            let subscriber = Registry::default().with(probes);
            let registered = subscriber.register_callsite(site.metadata());
            assert_eq!(registered.is_never(), global.is_never());
            assert_eq!(registered.is_always(), global.is_always());
            assert_eq!(registered.is_sometimes(), global.is_sometimes());
            let dispatch = Dispatch::new(subscriber);
            dispatcher::with_default(&dispatch, || {
                tracing::info!(target: "vector_global_interest", "event");
            });
            assert_eq!(count.load(Ordering::Relaxed), if allowed { 2 } else { 0 });
        }
    }
}

#[test]
fn vector_preserves_independent_layer_filtering() {
    let seen = Arc::new(AtomicUsize::new(0));
    let hidden = Arc::new(AtomicUsize::new(0));
    let filters = vec![
        Recorder(hidden.clone()).with_filter(LevelFilter::OFF),
        Recorder(seen.clone()).with_filter(LevelFilter::TRACE),
    ];
    let dispatch = Dispatch::new(Registry::default().with(filters));
    dispatcher::with_default(&dispatch, || {
        tracing::debug!("only one vector child wants this")
    });
    assert_eq!(hidden.load(Ordering::Relaxed), 0);
    assert_eq!(seen.load(Ordering::Relaxed), 1);
}

#[test]
fn adapters_forward_dispatch_registration_and_id_changes() {
    #[derive(Clone)]
    struct Observer {
        registrations: Arc<AtomicUsize>,
        changes: Arc<Mutex<Vec<(u64, u64)>>>,
    }

    impl<S: Subscriber> Layer<S> for Observer {
        fn on_register_dispatch(&self, _: &Dispatch) {
            self.registrations.fetch_add(1, Ordering::Relaxed);
        }
        fn on_id_change(&self, old: &span::Id, new: &span::Id, _: Context<'_, S>) {
            self.changes
                .lock()
                .unwrap()
                .push((old.into_u64(), new.into_u64()));
        }
    }

    struct Remapping;
    impl Subscriber for Remapping {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn clone_span(&self, span: &span::Id) -> span::Id {
            span::Id::from_u64(span.into_u64() + 1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, _: &Event<'_>) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
        fn current_span(&self) -> Current {
            Current::none()
        }
    }

    let registrations = Arc::new(AtomicUsize::new(0));
    let changes = Arc::new(Mutex::new(Vec::new()));
    let layer = Observer {
        registrations: registrations.clone(),
        changes: changes.clone(),
    };
    fn run(layer: impl Layer<Remapping> + Send + Sync) {
        let dispatch = Dispatch::new(Remapping.with(layer));
        assert_eq!(dispatch.clone_span(&span::Id::from_u64(1)).into_u64(), 2);
    }

    run(layer.clone());
    run(Box::new(layer.clone()) as Box<dyn Layer<Remapping> + Send + Sync>);
    run(Some(layer.clone()));
    run(vec![layer.clone(), layer.clone()]);
    run(Some(vec![Some(layer)]));
    assert_eq!(
        (
            registrations.load(Ordering::Relaxed),
            &*changes.lock().unwrap()
        ),
        (6, &vec![(1, 2); 6])
    );
}

#[test]
fn rejected_event_does_not_poison_next_callsite() {
    struct GlobalGate;
    impl<S: Subscriber> Layer<S> for GlobalGate {
        fn event_enabled(&self, event: &Event<'_>, _: Context<'_, S>) -> bool {
            event.metadata().target() != "global_skip"
        }
    }
    struct LocalGate;
    impl<S: Subscriber> Filter<S> for LocalGate {
        fn enabled(&self, _: &Metadata<'_>, _: &Context<'_, S>) -> bool {
            true
        }
        fn callsite_enabled(&self, _: &'static Metadata<'static>) -> Interest {
            Interest::always()
        }
        fn event_enabled(&self, event: &Event<'_>, _: &Context<'_, S>) -> bool {
            event.metadata().target() != "global_skip"
        }
    }

    let count = Arc::new(AtomicUsize::new(0));
    let dispatch = Dispatch::new(
        Registry::default()
            .with(GlobalGate)
            .with(Recorder(count.clone()).with_filter(LocalGate)),
    );
    let rejected = tracing::callsite! {
        name: "rejected_event_does_not_poison_next_callsite_rejected",
        kind: metadata::Kind::EVENT,
        target: "global_skip",
        level: Level::INFO,
        fields: value
    };
    let accepted = tracing::callsite! {
        name: "rejected_event_does_not_poison_next_callsite_accepted",
        kind: metadata::Kind::EVENT,
        target: "global_accept",
        level: Level::INFO,
        fields: value
    };
    // Drive the actual Dispatch event path without re-running metadata
    // enabled() for these Always-interest sites.
    for site in [rejected, accepted] {
        assert!(dispatch.register_callsite(site.metadata()).is_always());
        let values = site.metadata().fields().value_set(&[]);
        dispatch.event(&Event::new(site.metadata(), &values));
    }
    assert_eq!(count.load(Ordering::Relaxed), 1);
}

#[test]
fn registry_downcasts_are_linear_in_layer_count() {
    struct CountRegistryLookups(Arc<AtomicUsize>);

    impl<S: Subscriber> Layer<S> for CountRegistryLookups {
        unsafe fn downcast_raw(&self, id: TypeId) -> Option<*const ()> {
            if id == TypeId::of::<Registry>() {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            if id == TypeId::of::<Self>() {
                Some(self as *const _ as *const ())
            } else {
                None
            }
        }
    }

    let lookups = Arc::new(AtomicUsize::new(0));
    let subscriber = Registry::default()
        .with(CountRegistryLookups(lookups.clone()))
        .with(CountRegistryLookups(lookups.clone()))
        .with(CountRegistryLookups(lookups.clone()))
        .with(CountRegistryLookups(lookups.clone()))
        .with(CountRegistryLookups(lookups.clone()))
        .with(CountRegistryLookups(lookups.clone()))
        .with(CountRegistryLookups(lookups.clone()))
        .with(CountRegistryLookups(lookups.clone()));
    let dispatch = Dispatch::new(subscriber);
    let span = dispatcher::with_default(&dispatch, || tracing::info_span!("drop_path"));
    let clone = span.clone();
    lookups.store(0, Ordering::Relaxed);
    drop(clone);
    assert_eq!(lookups.swap(0, Ordering::Relaxed), 7);
    drop(span);
    assert_eq!(lookups.load(Ordering::Relaxed), 7);
}

#[test]
fn explicit_hidden_parent_is_not_replaced_by_ambient_or_ancestor() {
    struct Capture(Arc<Mutex<Vec<Option<&'static str>>>>);
    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
            self.0
                .lock()
                .unwrap()
                .push(ctx.event_span(event).map(|span| span.name()));
        }
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let filter = FilterFn::new(|metadata| metadata.name() != "hidden_child");
    let dispatch = Dispatch::new(
        Registry::default()
            .with(Identity::new())
            .with(Capture(seen.clone()).with_filter(filter)),
    );
    dispatcher::with_default(&dispatch, || {
        let root = tracing::info_span!("visible_root");
        let child = tracing::info_span!(parent: &root, "hidden_child");
        let ambient = tracing::info_span!("ambient_span");
        let _guard = ambient.enter();
        tracing::info!(parent: &child, "a filtered-out parent");
        tracing::info!(parent: &root, "a visible parent");
        tracing::info!(parent: None, "a root event");
        tracing::info!("a contextual event");
    });
    assert_eq!(
        *seen.lock().unwrap(),
        [None, Some("visible_root"), None, Some("ambient_span")]
    );
}
