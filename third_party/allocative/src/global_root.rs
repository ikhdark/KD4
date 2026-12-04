/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::sync::{Arc, LazyLock, Mutex};

use crate::allocative_trait::Allocative;

type Root = &'static (dyn Allocative + Sync + 'static);
static ROOTS: LazyLock<Mutex<Arc<Vec<Root>>>> = LazyLock::new(Mutex::default);

/// Register global root which can be later traversed by profiler.
///
/// Use the [`root`](crate::root) macro or call this function once per root.
/// Repeated registration with the same non-zero-sized trait-object identity
/// is ignored. Zero-sized roots can share addresses and are not deduplicated.
pub fn register_root(root: &'static (dyn Allocative + Sync + 'static)) {
    let mut roots = ROOTS.lock().unwrap();
    if std::mem::size_of_val(root) == 0
        || !roots.iter().any(|&existing| std::ptr::eq(existing, root))
    {
        Arc::make_mut(&mut roots).push(root);
    }
}

pub(crate) fn roots() -> Arc<Vec<Root>> {
    // Release the registry lock before executing any user visits.
    Arc::clone(&ROOTS.lock().unwrap())
}

#[cfg(test)]
mod tests {
    use crate as allocative;
    use crate::Allocative;
    use crate::FlameGraphBuilder;

    #[derive(Allocative)]
    #[expect(dead_code)]
    struct TestGlobalRoot {
        x: u32,
    }

    #[allocative::root]
    static TEST_GLOBAL_ROOT: TestGlobalRoot = TestGlobalRoot { x: 17 };

    #[test]
    fn repeat_registration_does_not_duplicate_an_object() {
        static ONE: u64 = 1;
        static TWO: u64 = 2;
        let one: &(dyn Allocative + Sync) = &ONE;
        let two: &(dyn Allocative + Sync) = &TWO;
        super::register_root(one);
        super::register_root(two);
        super::register_root(one);
        let roots = super::roots();
        assert_eq!(
            1,
            roots
                .iter()
                .filter(|&&root| std::ptr::eq(root, one))
                .count()
        );
        assert_eq!(
            1,
            roots
                .iter()
                .filter(|&&root| std::ptr::eq(root, two))
                .count()
        );
    }

    #[test]
    fn snapshot_survives_subsequent_registration() {
        static ROOT: u16 = 37;
        let root: &'static (dyn Allocative + Sync) = &ROOT;
        let snapshot = super::roots();
        super::register_root(root);
        let newer = super::roots();
        assert!(!snapshot.iter().any(|&entry| std::ptr::eq(entry, root)));
        assert!(newer.iter().any(|&entry| std::ptr::eq(entry, root)));
    }

    #[test]
    fn test_derive() {
        let mut fg = FlameGraphBuilder::default();
        fg.visit_global_roots();
        let fg = fg.finish_and_write_flame_graph();
        let count = fg
            .lines()
            .filter(|line| line.ends_with("::TestGlobalRoot;x;u32 4"))
            .count();
        assert_eq!(1, count, "{fg}");
    }
}
