/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

mod any;
mod cell;
mod collections;
mod function;
mod mem;
mod net;
mod primitive;
mod sync;
mod thread;
mod time;
mod tuple;
mod unsorted;

pub use self::collections::visit_std_hash_map_with_hasher;
pub use self::collections::visit_std_hash_set_with_hasher;
pub use self::sync::TrackedArcWeak;
pub use self::sync::TrackedRcWeak;

#[cfg(test)]
fn check_std_snapshot<Root: crate::Allocative, Item>(
    root: &Root,
    template: &str,
    sizes: &[(&str, usize)],
    warning: Option<&str>,
) {
    let mut expected = template
        .replace("{root}", std::any::type_name::<Root>())
        .replace("{item}", std::any::type_name::<Item>());
    for (name, bytes) in sizes {
        expected = expected.replace(name, &bytes.to_string());
    }
    let expected = expected
        .lines()
        .filter(|row| !row.starts_with('#') && !row.ends_with(" 0"))
        .map(|row| format!("{row}\n"))
        .collect::<String>();

    let mut builder = crate::FlameGraphBuilder::default();
    builder.visit_root(root);
    let output = builder.finish();
    assert_eq!(output.flamegraph().write(), expected);
    let warnings = output.warnings();
    if let Some(warning) = warning {
        assert_eq!(warnings.lines().count(), 1, "{warnings}");
        assert!(warnings.contains(warning), "{warnings}");
    } else {
        assert!(warnings.is_empty(), "{warnings}");
    }
}
