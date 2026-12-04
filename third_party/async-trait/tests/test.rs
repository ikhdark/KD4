use async_trait::async_trait;
use std::cell::RefCell;
use std::future::{self, Future};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

struct Noop;

impl Wake for Noop {
    fn wake(self: Arc<Self>) {}
}

fn poll<F: Future + ?Sized>(future: Pin<&mut F>) -> Poll<F::Output> {
    let waker = Waker::from(Arc::new(Noop));
    future.poll(&mut Context::from_waker(&waker))
}

fn ready<F: Future>(future: F) -> F::Output {
    match poll(Box::pin(future).as_mut()) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("expected a ready future"),
    }
}

#[allow(non_upper_case_globals)]
const __ret: usize = 100;
const NUMBER: usize = 7;

macro_rules! consume {
    ($value:expr, $unused:ty) => {
        $value
    };
}

macro_rules! receiver_token {
    (self) => {
        true
    };
    ($other:ident) => {
        false
    };
}

#[derive(Debug)]
struct Receiver(String);

#[allow(non_upper_case_globals)]
#[async_trait]
trait Receivers {
    async fn names(&self, __self: usize) -> usize;
    async fn generics<const __ret: usize>(&self) -> usize
    where
        Self: Sized;
    async fn consume(self) -> String;
    async fn reassign(mut self) -> String;
    async fn describe(&mut self) -> String;
    async fn typed(self: &mut Self) -> usize;
    async fn unused_reference(&self, _non_send: &Rc<()>);
}

#[allow(non_upper_case_globals)]
#[async_trait]
impl Receivers for Receiver {
    async fn names(&self, __self: usize) -> usize {
        let arg = __self;
        let __self = Receiver(String::new());
        macro_rules! lexical_receiver {
            () => {
                self.0.len()
            };
        }
        assert_eq!(stringify!(self), "self");
        assert!(receiver_token!(self));
        assert_eq!(__self.0.len(), 0);
        lexical_receiver!() + arg + consume!(self::NUMBER, usize)
    }

    async fn generics<const __ret: usize>(&self) -> usize
    where
        Self: Sized,
    {
        __ret + self.0.len()
    }

    async fn consume(self) -> String {
        consume!(self, fn()).0
    }

    async fn reassign(mut self) -> String {
        let suffix = self.0.pop().unwrap();
        self = Receiver(suffix.to_string());
        self.0
    }

    async fn describe(&mut self) -> String {
        self.0.push('!');
        format!("{self:?}")
    }

    async fn unused_reference(&self, _non_send: &Rc<()>) {}

    async fn typed(self: &mut Self) -> usize {
        self.0.push('?');
        self.0.len()
    }
}

#[test]
fn receiver_binding_and_macro_tokens() {
    fn dyn_call(value: &dyn Receivers) -> usize {
        ready(value.names(3))
    }
    let mut value = Receiver("abc".into());
    assert_eq!(dyn_call(&value), 13);
    assert_eq!(ready(value.generics::<17>()), 20);
    assert_eq!(ready(value.describe()), r#"Receiver("abc!")"#);
    assert_eq!(ready(value.typed()), 5);
    ready(value.unused_reference(&Rc::new(())));
    assert_eq!(ready(value.consume()), "abc!?");
    assert_eq!(ready(Receiver("abc".into()).reassign()), "c");
    assert_eq!(__ret, 100);
}

type Log = Rc<RefCell<Vec<&'static str>>>;

struct DropLog(&'static str, Log);

impl Drop for DropLog {
    fn drop(&mut self) {
        self.1.borrow_mut().push(self.0);
    }
}

struct Pair {
    visible: DropLog,
    _ignored: DropLog,
}

#[derive(Clone, Copy)]
enum Exit {
    Complete,
    Return,
    Panic,
    Pending,
}

async fn native_drop(
    (visible, _): (DropLog, DropLog),
    Pair { visible: other, .. }: Pair,
    log: Log,
    exit: Exit,
) {
    log.borrow_mut().push("body");
    match exit {
        Exit::Complete => (),
        Exit::Return => return,
        Exit::Panic => panic!("controlled"),
        Exit::Pending => future::pending::<()>().await,
    }
    log.borrow_mut().extend([visible.0, other.0]);
}

struct Pattern;

#[async_trait(?Send)]
trait Patterns {
    async fn drop_arguments(
        (visible, _): (DropLog, DropLog),
        Pair { visible: other, .. }: Pair,
        log: Log,
        exit: Exit,
    ) {
        log.borrow_mut().push("body");
        match exit {
            Exit::Complete => (),
            Exit::Return => return,
            Exit::Panic => panic!("controlled"),
            Exit::Pending => future::pending::<()>().await,
        }
        log.borrow_mut().extend([visible.0, other.0]);
    }

    async fn borrow(
        owned: u8,
        mutable: u8,
        reference: &u8,
        tuple: (u8, u8),
        borrowed: &(u8, u8),
    ) -> u8;
}

#[async_trait(?Send)]
impl Patterns for Pattern {
    async fn borrow(
        ref owned: u8,
        ref mut mutable: u8,
        ref reference: &u8,
        pair @ (x, _): (u8, u8),
        &(y, _): &(u8, u8),
    ) -> u8 {
        *mutable += *owned;
        *mutable + **reference + pair.1 + x + y
    }
}

#[test]
fn ownership_and_patterns() {
    assert_eq!(ready(Pattern::borrow(1, 2, &3, (4, 5), &(6, 7))), 21);
    fn trace(
        make: impl FnOnce((DropLog, DropLog), Pair, Log, Exit) -> Pin<Box<dyn Future<Output = ()>>>,
        exit: Exit,
        should_poll: bool,
    ) -> Vec<&'static str> {
        let log: Log = Default::default();
        let drop_log = |event| DropLog(event, log.clone());
        let mut future = make(
            (drop_log("first visible"), drop_log("first ignored")),
            Pair {
                visible: drop_log("second visible"),
                _ignored: drop_log("second ignored"),
            },
            log.clone(),
            exit,
        );
        assert!(log.borrow().is_empty());
        if should_poll {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| poll(future.as_mut())));
            match exit {
                Exit::Complete | Exit::Return => assert_eq!(result.unwrap(), Poll::Ready(())),
                Exit::Panic => assert!(result.is_err()),
                Exit::Pending => {
                    assert_eq!(result.unwrap(), Poll::Pending);
                    assert_eq!(*log.borrow(), ["body"]);
                }
            }
        }
        drop(future);
        Rc::try_unwrap(log).unwrap().into_inner()
    }

    for (exit, poll) in [
        (Exit::Complete, true),
        (Exit::Return, true),
        (Exit::Panic, true),
        (Exit::Pending, true),
        (Exit::Pending, false),
    ] {
        let native = trace(
            |x, y, log, exit| Box::pin(native_drop(x, y, log, exit)),
            exit,
            poll,
        );
        let generated = trace(Pattern::drop_arguments, exit, poll);
        assert_eq!(native, generated);
    }
}

#[async_trait(?Send)]
trait Signatures<'a, 'life0, 'async_trait> {
    async fn callback(
        callback: fn(&str) -> &str,
        ranked: for<'nested> fn(&'nested str, &str) -> &'nested str,
        closure: impl Fn(&str) -> &str,
        _: [u8; {
            const fn length(_: &u8) -> usize {
                0
            }
            length(&0)
        }],
    ) -> String {
        let local = "value".to_owned();
        closure(ranked(callback(&local), &local)).to_owned()
    }

    async fn collisions<'life1, 'async_trait0>(
        &self,
        value: &'life1 u8,
        other: &'async_trait0 u8,
    ) -> u8 {
        *value + *other
    }

    async fn make() -> [u8; {
           const fn length(_: impl Copy) -> usize {
               0
           }
           length(0u8)
       }] {
        []
    }

    async fn objects(
        anonymous: Box<dyn std::fmt::Display + '_>,
        named: Box<dyn std::fmt::Display + 'a>,
    ) -> String {
        format!("{anonymous} {named}")
    }
}

#[async_trait(?Send)]
impl<'a, 'life0, 'async_trait> Signatures<'a, 'life0, 'async_trait> for Pattern {}

fn first<'a>(x: &'a str, _: &str) -> &'a str {
    x
}

#[test]
fn signature_scopes() {
    assert_eq!(ready(Pattern::callback(|s| s, first, |s| s, [])), "value");
    assert_eq!(ready(Pattern.collisions(&10, &12)), 22);
    assert_eq!(ready(Pattern::make()), []);
    let local = String::from("a");
    let other = String::from("b");
    assert_eq!(
        ready(Pattern::objects(
            Box::new(local.as_str()),
            Box::new(other.as_str())
        )),
        "a b"
    );
}

#[async_trait(?Send)]
trait Configurations {
    async fn receiver(#[cfg(any())] &self) {}
    async fn omitted_reference(#[cfg(any())] value: &String);

    async fn configured(
        #[cfg_attr(all(), cfg_attr(all(), cfg(any())), allow(unused_variables))] removed: String,
        #[cfg_attr(any(), cfg(any()))] kept: String,
        #[cfg(any())] (_removed, _): (String, String),
    ) -> String {
        kept
    }
}

#[async_trait(?Send)]
impl Configurations for Pattern {
    async fn omitted_reference() {}
}

#[test]
fn configured_parameters() {
    ready(Pattern::receiver());
    ready(Pattern::omitted_reference());
    assert_eq!(ready(Pattern::configured("kept".into())), "kept");
}

mod inner_attributes {
    #![deny(unused_variables)]

    use super::{async_trait, Pattern};
    trait SyncMethod {
        fn method(x: u8);
    }

    #[async_trait]
    impl SyncMethod for Pattern {
        #![allow(unused_variables)]
        fn method(x: u8) {}
    }

    #[async_trait]
    trait SyncDefault {
        #![allow(unused_variables)]
        fn default_method(x: u8) {}
    }

    impl SyncDefault for Pattern {}

    #[test]
    fn preserves_inner_lint_policy() {
        Pattern::method(0);
        Pattern::default_method(0);
    }
}

#[async_trait]
trait Consumes<T: Send> {
    async fn default_consume(_value: T) {}
    async fn consume(value: T);
}

#[async_trait]
impl<T: Send> Consumes<T> for Pattern {
    async fn consume(value: T) {
        drop(value);
    }
}

#[test]
fn captured_enclosing_type_parameters_can_borrow() {
    let local = String::from("captured");
    ready(Pattern::default_consume(local.as_str()));
    ready(Pattern::consume(local.as_str()));
}

#[async_trait(?Send)]
trait ConfiguredGenerics<#[cfg(any())] 'missing, #[cfg(all())] 'present> {
    async fn outer(
        #[cfg(any())] absent: &'missing str,
        #[cfg(all())] present: &'present str,
    ) -> usize {
        present.len()
    }
}

#[async_trait(?Send)]
impl<'present> ConfiguredGenerics<'present> for Pattern {}

#[test]
fn conditional_enclosing_lifetimes_follow_configuration() {
    let local = String::from("active");
    assert_eq!(ready(Pattern::outer(&local)), 6);
}

mod markers {
    use super::{async_trait, ready, Arc, Pattern, Pin, Rc};

    trait Sync {}
    impl Sync for Pattern {}

    #[async_trait]
    trait RealSync: ::std::marker::Sync {
        async fn real(&self) {}
    }

    #[async_trait]
    impl RealSync for Pattern {}

    #[async_trait]
    trait PreludeSync: std::marker::Sync {
        async fn prelude(&self) {}
    }

    #[async_trait]
    impl PreludeSync for Pattern {}

    #[async_trait]
    trait Shadowed: Sync {
        async fn check(&self) {}
    }

    #[async_trait]
    impl Shadowed for Pattern {}

    type Shared<T> = Arc<T>;

    #[async_trait]
    trait Wrapped {
        async fn wrapped(self: Pin<Arc<Self>>) {}
        async fn pinned_ref(self: Pin<&Self>) {}

        async fn alias(self: Shared<Self>)
        where
            Self: std::marker::Sync,
        {
        }
    }

    #[async_trait]
    impl Wrapped for Pattern {}

    #[async_trait]
    trait TypeOnly: Sized {
        async fn size() -> usize {
            core::mem::size_of::<Self>()
        }

        async fn pending_value() -> usize
        where
            Self: Default,
        {
            let value = Self::default();
            core::future::ready(()).await;
            core::mem::size_of_val(&value)
        }
    }

    #[async_trait]
    impl TypeOnly for Rc<()> {}
    #[async_trait]
    impl TypeOnly for Pattern {}

    impl Default for Pattern {
        fn default() -> Self {
            Pattern
        }
    }

    #[test]
    fn inferred_marker_bounds() {
        ready((&Pattern as &dyn RealSync).real());
        ready((&Pattern as &dyn PreludeSync).prelude());
        ready(Pattern.check());
        ready(Pin::new(Arc::new(Pattern)).wrapped());
        ready(Pin::new(&Pattern).pinned_ref());
        ready(Arc::new(Pattern).alias());
        assert_eq!(
            ready(<Rc<()> as TypeOnly>::size()),
            core::mem::size_of::<Rc<()>>()
        );
        assert_eq!(ready(Pattern::pending_value()), 0);
    }
}

struct LoggedReceiver {
    visible: DropLog,
    _ignored: DropLog,
}

impl LoggedReceiver {
    async fn native(self, arg: DropLog, mode: Exit, log: Log) {
        log.borrow_mut().push("body");
        let used = self.visible;
        match mode {
            Exit::Complete => (),
            Exit::Return => return,
            Exit::Panic => panic!("controlled"),
            Exit::Pending => future::pending::<()>().await,
        }
        log.borrow_mut().extend([used.0, arg.0]);
    }
}

#[async_trait(?Send)]
trait ReceiverOwnership {
    async fn generated(self, arg: DropLog, mode: Exit, log: Log);
}

#[async_trait(?Send)]
impl ReceiverOwnership for LoggedReceiver {
    async fn generated(self, arg: DropLog, mode: Exit, log: Log) {
        log.borrow_mut().push("body");
        let used = self.visible;
        match mode {
            Exit::Complete => (),
            Exit::Return => return,
            Exit::Panic => panic!("controlled"),
            Exit::Pending => future::pending::<()>().await,
        }
        log.borrow_mut().extend([used.0, arg.0]);
    }
}

#[test]
fn owned_receiver_retains_unused_fields_and_drop_order() {
    fn trace(
        make: impl FnOnce(LoggedReceiver, DropLog, Exit, Log) -> Pin<Box<dyn Future<Output = ()>>>,
        mode: Exit,
        should_poll: bool,
    ) -> Vec<&'static str> {
        let log: Log = Default::default();
        let event = |label| DropLog(label, log.clone());
        let mut future = make(
            LoggedReceiver {
                visible: event("visible"),
                _ignored: event("ignored"),
            },
            event("argument"),
            mode,
            log.clone(),
        );
        assert!(log.borrow().is_empty());
        if should_poll {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| poll(future.as_mut())));
            match mode {
                Exit::Complete | Exit::Return => assert_eq!(result.unwrap(), Poll::Ready(())),
                Exit::Panic => assert!(result.is_err()),
                Exit::Pending => {
                    assert_eq!(result.unwrap(), Poll::Pending);
                    assert_eq!(*log.borrow(), ["body"]);
                }
            }
        }
        drop(future);
        Rc::try_unwrap(log).unwrap().into_inner()
    }

    for (exit, poll) in [
        (Exit::Complete, true),
        (Exit::Return, true),
        (Exit::Panic, true),
        (Exit::Pending, true),
        (Exit::Pending, false),
    ] {
        let native = trace(
            |value, arg, exit, log| Box::pin(value.native(arg, exit, log)),
            exit,
            poll,
        );
        let generated = trace(LoggedReceiver::generated, exit, poll);
        assert_eq!(native, generated);
    }
}

trait Projection {
    type Item: Send + 'static;
}

impl Projection for &str {
    type Item = usize;
}

#[async_trait]
trait CaptureProjection<T: Projection> {
    async fn projected((_value, _other): (T::Item, impl Send)) {}
}

#[async_trait]
impl<T: Projection> CaptureProjection<T> for Pattern {}

#[test]
fn projection_not_its_parameter_must_outlive_future() {
    fn capture<'a>(_: &'a str) -> impl Future<Output = ()> + 'static {
        <Pattern as CaptureProjection<&'a str>>::projected((7, ()))
    }

    let local = String::from("short borrow");
    let future = capture(&local);
    drop(local);
    ready(future);
}
