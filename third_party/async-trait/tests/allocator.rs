#![no_std]
#![deny(rust_2018_idioms)]
#![forbid(unused_extern_crates)]

mod facade {
    pub use async_trait::async_trait as erase;
}

mod import_only {
    use super::facade::erase;

    // Neither alloc nor Box is imported here. The shadow names must remain
    // in scope for code written by the caller, but not for macro internals.
    struct Box(u32);
    mod alloc {}

    #[erase(?Send)]
    trait Value {
        async fn get(&self) -> u32;
        async fn identity<Box>(&self, value: Box) -> Box {
            value
        }
    }

    #[erase(?Send)]
    impl Value for Box {
        async fn get(&self) -> u32 {
            self.0
        }
    }

    #[erase]
    trait Other {
        async fn ready(&self) -> bool {
            true
        }
    }

    #[erase]
    impl Other for Box {}

    #[erase]
    trait Disabled {
        #[cfg(any())]
        async fn unseen();
    }

    impl Disabled for Box {}

    trait Plain {
        fn value(&self) -> u32;
    }

    #[erase]
    impl Plain for Box {
        fn value(&self) -> u32 {
            self.0
        }
    }

    #[test]
    fn allocates_without_std_or_imports() {
        fn accepts_disabled<T: Disabled>(_: &T) {}

        let value = Box(41);
        accepts_disabled(&value);
        assert_eq!(value.value(), 41);
        let erased: &dyn ValueForObject = &value;
        assert_eq!(futures::executor::block_on(erased.read()), 41);
        assert_eq!(futures::executor::block_on(value.identity(Box(42))).0, 42);
        assert!(futures::executor::block_on(value.ready()));
    }

    #[erase(?Send)]
    trait ValueForObject {
        async fn read(&self) -> u32;
    }

    #[erase(?Send)]
    impl ValueForObject for Box {
        async fn read(&self) -> u32 {
            self.get().await
        }
    }
}
