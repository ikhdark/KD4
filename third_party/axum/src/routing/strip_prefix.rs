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
