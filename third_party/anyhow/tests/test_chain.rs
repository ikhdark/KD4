use anyhow::{anyhow, Chain, Error};
use std::cell::Cell;
use std::error::Error as StdError;
use std::fmt::{self, Display};

fn error() -> Error {
    anyhow!({ 0 }).context(1).context(2).context(3)
}

#[test]
fn test_iter() {
    let e = error();
    let mut chain = e.chain();
    assert_eq!("3", chain.next().unwrap().to_string());
    assert_eq!("2", chain.next().unwrap().to_string());
    assert_eq!("1", chain.next().unwrap().to_string());
    assert_eq!("0", chain.next().unwrap().to_string());
    assert!(chain.next().is_none());
    assert!(chain.next_back().is_none());
}

#[test]
fn test_rev() {
    let e = error();
    let mut chain = e.chain().rev();
    assert_eq!("0", chain.next().unwrap().to_string());
    assert_eq!("1", chain.next().unwrap().to_string());
    assert_eq!("2", chain.next().unwrap().to_string());
    assert_eq!("3", chain.next().unwrap().to_string());
    assert!(chain.next().is_none());
    assert!(chain.next_back().is_none());
}

#[test]
fn test_len() {
    let e = error();
    let mut chain = e.chain();
    assert_eq!(4, chain.len());
    assert_eq!((4, Some(4)), chain.size_hint());
    assert_eq!("3", chain.next().unwrap().to_string());
    assert_eq!(3, chain.len());
    assert_eq!((3, Some(3)), chain.size_hint());
    assert_eq!("0", chain.next_back().unwrap().to_string());
    assert_eq!(2, chain.len());
    assert_eq!((2, Some(2)), chain.size_hint());
    assert_eq!("2", chain.next().unwrap().to_string());
    assert_eq!(1, chain.len());
    assert_eq!((1, Some(1)), chain.size_hint());
    assert_eq!("1", chain.next_back().unwrap().to_string());
    assert_eq!(0, chain.len());
    assert_eq!((0, Some(0)), chain.size_hint());
    assert!(chain.next().is_none());
}

#[test]
fn test_stateful_sources() {
    #[derive(Debug)]
    struct Changing {
        calls: Cell<usize>,
        leaf: std::io::Error,
    }

    impl Display for Changing {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("head")
        }
    }

    impl StdError for Changing {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            let calls = self.calls.get();
            self.calls.set(calls + 1);
            (calls != 0).then_some(&self.leaf)
        }
    }

    let head = Changing {
        calls: Cell::new(0),
        leaf: std::io::Error::new(std::io::ErrorKind::Other, "leaf"),
    };
    let mut chain = Chain::new(&head);
    assert_eq!(chain.size_hint(), (1, Some(1)));
    assert_eq!(chain.len(), 1);
    assert_eq!(chain.clone().next_back().unwrap().to_string(), "head");
    assert_eq!(chain.next().unwrap().to_string(), "head");
    assert!(chain.next().is_none());
    assert_eq!(head.calls.get(), 1);
}

#[test]
fn test_source_calls() {
    #[derive(Debug)]
    struct Link {
        calls: Cell<usize>,
        next: Option<Box<Link>>,
    }

    impl Display for Link {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("link")
        }
    }

    impl StdError for Link {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.calls.set(self.calls.get() + 1);
            self.next.as_deref().map(|link| link as &dyn StdError)
        }
    }

    let head = (0..128)
        .fold(None, |next, _| {
            Some(Box::new(Link {
                calls: Cell::new(0),
                next,
            }))
        })
        .unwrap();

    let mut chain = Chain::new(head.as_ref());
    assert_eq!(head.calls.get(), 0);
    assert_eq!(chain.next().unwrap().to_string(), "link");
    assert_eq!(head.calls.get(), 1);
    assert_eq!(head.next.as_ref().unwrap().calls.get(), 0);

    while chain.len() != 0 {
        chain.next().unwrap();
    }

    let mut node = Some(head.as_ref());
    while let Some(link) = node {
        assert_eq!(link.calls.get(), 1);
        node = link.next.as_deref();
    }
}

#[test]
fn cyclic_error_sources_are_bounded() {
    #[derive(Debug)]
    struct First;
    #[derive(Debug)]
    struct Second;

    impl Display for First {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("first")
        }
    }
    impl Display for Second {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("second")
        }
    }
    impl StdError for First {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            Some(&Second)
        }
    }
    impl StdError for Second {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            Some(&First)
        }
    }

    let mut chain = Chain::new(&First);
    let before = chain.len();
    assert!((2..=4).contains(&before));
    assert!(chain.next_back().is_some());
    assert_eq!(chain.count(), before - 1);

    let error = Error::new(First);
    assert!(error.chain().take(5).count() < 5);
    assert!(format!("{:#}", error).contains("second"));
    assert!(format!("{:?}", error).contains("second"));
}

#[test]
fn test_chain_is_covariant() {
    fn shorten<'a>(chain: Chain<'static>, _: &'a u8) -> Chain<'a> {
        chain
    }

    let local = 0;
    assert!(shorten(Chain::default(), &local).next().is_none());
}

#[test]
fn test_default() {
    let mut c = Chain::default();
    assert!(c.next().is_none());
}

#[test]
#[allow(clippy::redundant_clone)]
fn test_clone() {
    let e = error();
    let mut chain = e.chain().clone();
    assert_eq!("3", chain.next().unwrap().to_string());
    assert_eq!("2", chain.next().unwrap().to_string());
    assert_eq!("1", chain.next().unwrap().to_string());
    assert_eq!("0", chain.next().unwrap().to_string());
    assert!(chain.next().is_none());
    assert!(chain.next_back().is_none());
}
