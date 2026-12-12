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
