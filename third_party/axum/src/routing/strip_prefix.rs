use http::{Request, Uri};
use std::{
    sync::Arc,
    task::{Context, Poll},
};
use tower::Layer;
use tower_layer::layer_fn;
use tower_service::Service;

#[derive(Clone)]
pub(super) struct StripPrefix<S> {
    inner: S,
    prefix: Prefix,
}

#[derive(Clone)]
enum Prefix {
    // Literal mounts need only a byte prefix check, not a second route lookup.
    Literal {
        base: Arc<str>,
        requires_slash: bool,
    },
    Pattern(Arc<matchit::Router<bool>>),
}

impl Prefix {
    fn new(prefix: &str) -> Self {
        if !prefix.contains(['{', '}']) {
            let base = prefix.strip_suffix('/');
            return Self::Literal {
                base: Arc::from(base.unwrap_or(prefix)),
                requires_slash: base.is_some(),
            };
        }

        // Use Matchit's grammar so captures, capture affixes, and escaped
        // braces have exactly the same interpretation as in the path router.
        let mut router = matchit::Router::new();
        let mut insert = |route: &str, has_tail| {
            router.insert(route, has_tail).unwrap_or_else(|err| {
                panic!("Invalid route {route:?}: {err}")
            });
        };
        insert(prefix, false);
        let with_slash = if prefix.ends_with('/') {
            prefix.to_owned()
        } else {
            let with_slash = format!("{prefix}/");
            insert(&with_slash, false);
            with_slash
        };
        insert(&format!("{with_slash}{{*tail}}"), true);
        Self::Pattern(Arc::new(router))
    }

    fn offset(&self, path: &str) -> Option<usize> {
        match self {
            Self::Literal { base, requires_slash } => {
                let remainder = path.strip_prefix(&**base)?;
                if remainder.starts_with('/') || (remainder.is_empty() && !*requires_slash) {
                    Some(base.len())
                } else {
                    None
                }
            }
            Self::Pattern(router) => {
                let matched = router.at(path).ok()?;
                if *matched.value {
                    // The wildcard consumes everything after the joining
                    // slash. Leave that slash in the remaining path.
                    let (_, tail) = matched.params.iter().last()?;
                    Some(path.len() - tail.len() - 1)
                } else {
                    Some(path.len())
                }
            }
        }
    }
}

impl<S> StripPrefix<S> {
    pub(super) fn layer(prefix: &str) -> impl Layer<S, Service = Self> + Clone {
        let prefix = Prefix::new(prefix);
        layer_fn(move |inner| Self {
            inner,
            prefix: prefix.clone(),
        })
    }
}

impl<S, B> Service<Request<B>> for StripPrefix<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    #[inline]
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> Self::Future {
        if let Some(new_uri) = strip_prefix(req.uri(), &self.prefix) {
            *req.uri_mut() = new_uri;
        }
        self.inner.call(req)
    }
}

fn strip_prefix(uri: &Uri, prefix: &Prefix) -> Option<Uri> {
    let path_and_query = uri.path_and_query()?;
    let offset = prefix.offset(path_and_query.path())?;
    let remaining = &path_and_query.as_str()[offset..];
    let new_path_and_query = if remaining.starts_with('/') {
        remaining.parse().unwrap()
    } else {
        format!("/{remaining}").parse().unwrap()
    };

    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(new_path_and_query);

    Some(Uri::from_parts(parts).unwrap())
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::*;
    use quickcheck::Arbitrary;
    use quickcheck_macros::quickcheck;

    macro_rules! test {
        (
            $name:ident,
            uri = $uri:literal,
            prefix = $prefix:literal,
            expected = $expected:expr,
        ) => {
            #[test]
            fn $name() {
                let uri = $uri.parse().unwrap();
                let new_uri = strip_prefix(&uri, &Prefix::new($prefix)).map(|uri| uri.to_string());
                assert_eq!(new_uri.as_deref(), $expected);
            }
        };
    }

    test!(empty, uri = "/", prefix = "/", expected = Some("/"),);

    test!(
        single_segment,
        uri = "/a",
        prefix = "/a",
        expected = Some("/"),
    );

    test!(
        single_segment_root_uri,
        uri = "/",
        prefix = "/a",
        expected = None,
    );

    // the prefix is empty, so removing it should have no effect
    test!(
        single_segment_root_prefix,
        uri = "/a",
        prefix = "/",
        expected = Some("/a"),
    );

    test!(
        single_segment_no_match,
        uri = "/a",
        prefix = "/b",
        expected = None,
    );

    test!(
        single_segment_trailing_slash,
        uri = "/a/",
        prefix = "/a/",
        expected = Some("/"),
    );

    test!(
        single_segment_trailing_slash_2,
        uri = "/a",
        prefix = "/a/",
        expected = None,
    );

    test!(
        single_segment_trailing_slash_3,
        uri = "/a/",
        prefix = "/a",
        expected = Some("/"),
    );

    test!(
        multi_segment,
        uri = "/a/b",
        prefix = "/a",
        expected = Some("/b"),
    );

    test!(
        multi_segment_2,
        uri = "/b/a",
        prefix = "/a",
        expected = None,
    );

    test!(
        multi_segment_3,
        uri = "/a",
        prefix = "/a/b",
        expected = None,
    );

    test!(
        multi_segment_4,
        uri = "/a/b",
        prefix = "/b",
        expected = None,
    );

    test!(
        multi_segment_trailing_slash,
        uri = "/a/b/",
        prefix = "/a/b/",
        expected = Some("/"),
    );

    test!(
        multi_segment_trailing_slash_2,
        uri = "/a/b",
        prefix = "/a/b/",
        expected = None,
    );

    test!(
        multi_segment_trailing_slash_3,
        uri = "/a/b/",
        prefix = "/a/b",
        expected = Some("/"),
    );

    test!(
        param_0,
        uri = "/",
        prefix = "/{param}",
        expected = None,
    );

    test!(
        param_1,
        uri = "/a",
        prefix = "/{param}",
        expected = Some("/"),
    );

    test!(
        param_2,
        uri = "/a/b",
        prefix = "/{param}",
        expected = Some("/b"),
    );

    test!(
        param_3,
        uri = "/b/a",
        prefix = "/{param}",
        expected = Some("/a"),
    );

    test!(
        param_4,
        uri = "/a/b",
        prefix = "/a/{param}",
        expected = Some("/"),
    );

    test!(
        param_5,
        uri = "/b/a",
        prefix = "/a/{param}",
        expected = None,
    );

    test!(
        param_6,
        uri = "/a/b",
        prefix = "/{param}/a",
        expected = None,
    );

    test!(
        param_7,
        uri = "/b/a",
        prefix = "/{param}/a",
        expected = Some("/"),
    );

    test!(
        param_8,
        uri = "/a/b/c",
        prefix = "/a/{param}/c",
        expected = Some("/"),
    );

    test!(
        param_9,
        uri = "/c/b/a",
        prefix = "/a/{param}/c",
        expected = None,
    );

    test!(
        param_10,
        uri = "/a/",
        prefix = "/{param}",
        expected = Some("/"),
    );

    test!(param_11, uri = "/a", prefix = "/{param}/", expected = None,);

    test!(
        param_12,
        uri = "/a/",
        prefix = "/{param}/",
        expected = Some("/"),
    );

    test!(
        param_13,
        uri = "/a/a",
        prefix = "/a/",
        expected = Some("/a"),
    );

    test!(
        repeated_slashes,
        uri = "/api///x?y=1",
        prefix = "/api",
        expected = Some("///x?y=1"),
    );

    test!(
        repeated_slashes_trailing_mount,
        uri = "/api///x",
        prefix = "/api/",
        expected = Some("///x"),
    );

    test!(
        interior_empty_segment_not_wildcard,
        uri = "/api/no/child",
        prefix = "/api//child",
        expected = None,
    );

    test!(
        escaped_braces,
        uri = "https://example.com/{a}//x?",
        prefix = "/{{a}}",
        expected = Some("https://example.com//x?"),
    );

    test!(
        capture_affix,
        uri = "/v1//x",
        prefix = "/v{version}",
        expected = Some("//x"),
    );

    #[quickcheck]
    fn does_not_panic(case: UriAndPrefix) -> bool {
        strip_prefix(&case.uri, &Prefix::new(&case.prefix));
        true
    }

    #[quickcheck]
    fn preserves_unmatched_path(case: UriAndPrefix) -> bool {
        strip_prefix(&case.uri, &Prefix::new(&case.prefix)) == Some(case.expected)
    }

    #[derive(Clone, Debug)]
    struct UriAndPrefix {
        uri: Uri,
        prefix: String,
        expected: Uri,
    }

    impl Arbitrary for UriAndPrefix {
        fn arbitrary(g: &mut quickcheck::Gen) -> Self {
            let mut mount = String::new();
            let mut prefix = String::new();
            let last = u8::arbitrary(g) % 10;
            for index in 0..=last {
                let (pattern, actual) = match (index, u8::arbitrary(g) % 4) {
                    (_, 0) => (format!("{{p{index}}}"), format!("value{index}")),
                    (_, 1) => ("{{literal}}".into(), "{literal}".into()),
                    (1.., 2) if index < last => (String::new(), String::new()),
                    _ => ("literal".into(), "literal".into()),
                };
                mount.push('/');
                mount.push_str(&actual);
                prefix.push('/');
                prefix.push_str(&pattern);
            }
            let tail = ["/x", "//x", "///?q=1", "/"][(u8::arbitrary(g) % 4) as usize];
            if bool::arbitrary(g) {
                prefix.push('/');
            }
            Self {
                uri: format!("{mount}{tail}").parse().unwrap(),
                prefix,
                expected: tail.parse().unwrap(),
            }
        }
    }
}
