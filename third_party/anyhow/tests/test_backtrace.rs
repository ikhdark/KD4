#![allow(clippy::let_underscore_untyped)]
#![cfg_attr(error_generic_member_access, feature(error_generic_member_access))]

#[cfg(error_generic_member_access)]
#[test]
fn test_removed_provider_backtrace() {
    use anyhow::Error;
    use std::backtrace::{Backtrace, BacktraceStatus};
    use std::error::{Error as StdError, Request};
    use std::fmt;
    use std::ptr;

    #[derive(Debug)]
    struct OptionalTrace(Option<Backtrace>);

    impl fmt::Display for OptionalTrace {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("optional trace")
        }
    }

    impl StdError for OptionalTrace {
        fn provide<'a>(&'a self, request: &mut Request<'a>) {
            if let Some(trace) = &self.0 {
                request.provide_ref(trace);
            }
        }
    }

    let mut error = Error::new(OptionalTrace(Some(Backtrace::disabled()))).context("outer");
    let trace = error
        .downcast_ref::<OptionalTrace>()
        .unwrap()
        .0
        .as_ref()
        .unwrap();
    assert!(ptr::eq(error.backtrace(), trace));

    error.downcast_mut::<OptionalTrace>().unwrap().0 = None;
    assert_eq!(error.backtrace().status(), BacktraceStatus::Disabled);
    assert_eq!(
        format!("{error:?}"),
        "outer\n\nCaused by:\n    optional trace"
    );
}

#[cfg(error_generic_member_access)]
#[test]
fn test_relocation_discards_only_outer_backtrace() {
    use anyhow::Error;
    use std::backtrace::Backtrace;
    use std::error::request_ref;
    use std::io;
    use std::ptr;

    let native = || io::Error::new(io::ErrorKind::Other, "native error");
    let boxed = Error::new(native()).reallocate_into_boxed_dyn_error_without_backtrace();
    assert!(boxed.downcast_ref::<io::Error>().is_some());
    assert!(request_ref::<Backtrace>(&*boxed).is_none());

    let wrapped = Error::new(native()).context("outer");
    assert!(wrapped.downcast_ref::<io::Error>().is_some());
    let trace = wrapped.backtrace() as *const Backtrace;
    let boxed = wrapped.reallocate_into_boxed_dyn_error_without_backtrace();
    assert!(boxed.downcast_ref::<io::Error>().is_none());
    assert!(ptr::eq(trace, request_ref::<Backtrace>(&*boxed).unwrap()));
}

#[cfg(error_generic_member_access)]
#[test]
fn deep_context_provider_uses_bounded_stack() {
    use std::error::{request_ref, Error as StdError, Request};
    use std::fmt;

    #[derive(Debug)]
    struct Provided(u64);
    impl fmt::Display for Provided {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("provider")
        }
    }
    impl StdError for Provided {
        fn provide<'a>(&'a self, request: &mut Request<'a>) {
            request.provide_ref(&self.0);
        }
    }

    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            let mut error = anyhow::Error::new(Provided(42));
            for _ in 0..16_384 {
                error = error.context("level");
            }
            let leaf = error.downcast_ref::<Provided>().unwrap();
            let object: &(dyn StdError + Send + Sync) = error.as_ref();
            assert!(std::ptr::eq(request_ref::<u64>(object).unwrap(), &leaf.0));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[rustversion::not(nightly)]
#[ignore = "requires nightly"]
#[test]
fn test_backtrace() {}

#[rustversion::nightly]
#[test]
fn test_backtrace() {
    use anyhow::anyhow;

    let error = anyhow!("oh no!");
    let _ = error.backtrace();
}
