use anyhow::{bail, Context, Result};
use std::io;

fn f() -> Result<()> {
    bail!(io::Error::new(io::ErrorKind::PermissionDenied, "oh no!"));
}

fn g() -> Result<()> {
    f().context("f failed")
}

fn h() -> Result<()> {
    g().context("g failed")
}

const EXPECTED_ALTDISPLAY_F: &str = "oh no!";

const EXPECTED_ALTDISPLAY_G: &str = "f failed: oh no!";

const EXPECTED_ALTDISPLAY_H: &str = "g failed: f failed: oh no!";

const EXPECTED_DEBUG_F: &str = "oh no!";

const EXPECTED_DEBUG_G: &str = "\
f failed

Caused by:
    oh no!\
";

const EXPECTED_DEBUG_H: &str = "\
g failed

Caused by:
    0: f failed
    1: oh no!\
";

const EXPECTED_ALTDEBUG_F: &str = "\
Custom {
    kind: PermissionDenied,
    error: \"oh no!\",
}\
";

const EXPECTED_ALTDEBUG_G: &str = "\
Error {
    context: \"f failed\",
    source: Custom {
        kind: PermissionDenied,
        error: \"oh no!\",
    },
}\
";

const EXPECTED_ALTDEBUG_H: &str = "\
Error {
    context: \"g failed\",
    source: Error {
        context: \"f failed\",
        source: Custom {
            kind: PermissionDenied,
            error: \"oh no!\",
        },
    },
}\
";

#[test]
fn test_display() {
    assert_eq!("g failed", h().unwrap_err().to_string());
}

#[test]
fn test_altdisplay() {
    assert_eq!(EXPECTED_ALTDISPLAY_F, format!("{:#}", f().unwrap_err()));
    assert_eq!(EXPECTED_ALTDISPLAY_G, format!("{:#}", g().unwrap_err()));
    assert_eq!(EXPECTED_ALTDISPLAY_H, format!("{:#}", h().unwrap_err()));
}

#[test]
fn test_debug() {
    assert_eq!(EXPECTED_DEBUG_F, format!("{:?}", f().unwrap_err()));
    assert_eq!(EXPECTED_DEBUG_G, format!("{:?}", g().unwrap_err()));
    assert_eq!(EXPECTED_DEBUG_H, format!("{:?}", h().unwrap_err()));
}

#[test]
fn test_debug_follows_the_observed_source_link() {
    use anyhow::Error;
    use std::error::Error as StdError;
    use std::fmt::{self, Display};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct Changing {
        calls: AtomicUsize,
        leaf: io::Error,
    }

    impl Display for Changing {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("changing")
        }
    }

    impl StdError for Changing {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            (self.calls.fetch_add(1, Ordering::Relaxed) == 0).then_some(&self.leaf)
        }
    }

    let error = Error::new(Changing {
        calls: AtomicUsize::new(0),
        leaf: io::Error::new(io::ErrorKind::Other, "leaf"),
    })
    .context("outer");

    assert!(format!("{error:?}").starts_with("outer\n\nCaused by:\n    0: changing\n    1: leaf"));
    assert_eq!(
        error
            .downcast_ref::<Changing>()
            .unwrap()
            .calls
            .load(Ordering::Relaxed),
        1
    );
}

#[test]
fn test_deep_altdebug() {
    fn with_contexts(depth: usize) -> anyhow::Error {
        let mut error = anyhow::anyhow!("leaf");
        for index in 0..depth {
            error = error.context(format!("layer {index}"));
        }
        error
    }

    let before_limit = format!("{:#?}", with_contexts(64));
    assert_eq!(before_limit.matches("context: ").count(), 64);
    assert!(before_limit.contains("layer 0"));
    assert!(before_limit.contains("leaf"));
    assert!(!before_limit.contains("omitted_contexts"));

    assert_eq!(
        format!("{:#?}", with_contexts(65)),
        "Error {\n    context: \"layer 64\",\n    omitted_contexts: 64,\n    source: \"leaf\",\n}"
    );

    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            let error = with_contexts(16_384);
            let formatted = format!("{error:#?}");
            assert_eq!(
                formatted,
                "Error {\n    context: \"layer 16383\",\n    omitted_contexts: 16383,\n    source: \"leaf\",\n}"
            );
            let normal = format!("{error:#}");
            assert!(normal.starts_with("layer 16383: layer 16382"));
            assert!(normal.ends_with(": layer 0: leaf"));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn test_altdebug() {
    assert_eq!(EXPECTED_ALTDEBUG_F, format!("{:#?}", f().unwrap_err()));
    assert_eq!(EXPECTED_ALTDEBUG_G, format!("{:#?}", g().unwrap_err()));
    assert_eq!(EXPECTED_ALTDEBUG_H, format!("{:#?}", h().unwrap_err()));
}
