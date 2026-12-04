/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "once_cell")]

use crate::allocative_trait::Allocative;
use crate::visitor::Visitor;

impl<T: Allocative> Allocative for once_cell::sync::OnceCell<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if let Some(val) = self.get() {
            val.visit(&mut visitor);
        }
        visitor.exit();
    }
}

impl<T: Allocative, F: FnOnce() -> T> Allocative for once_cell::sync::Lazy<T, F> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if let Some(val) = once_cell::sync::Lazy::get(self) {
            val.visit(&mut visitor);
        } else if std::mem::size_of::<F>() != 0 {
            // Lazy::get does not evaluate the initializer; its captures are opaque.
            visitor.mark_incomplete("uninitialized Lazy may retain heap in its initializer");
        }
        visitor.exit();
    }
}

impl<T: Allocative> Allocative for once_cell::unsync::OnceCell<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if let Some(val) = self.get() {
            val.visit(&mut visitor);
        }
        visitor.exit();
    }
}

impl<T: Allocative, F: FnOnce() -> T> Allocative for once_cell::unsync::Lazy<T, F> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if let Some(val) = once_cell::unsync::Lazy::get(self) {
            val.visit(&mut visitor);
        } else if std::mem::size_of::<F>() != 0 {
            // Lazy::get does not evaluate the initializer; its captures are opaque.
            visitor.mark_incomplete("uninitialized Lazy may retain heap in its initializer");
        }
        visitor.exit();
    }
}

#[cfg(test)]
mod tests {
    use crate::estimate_unique_allocated_data;

    #[test]
    fn test_capturing_initializers_are_not_forced() {
        macro_rules! check {
            ($path:ident) => {{
                let text = String::with_capacity(73);
                let bytes = text.capacity();
                let lazy = once_cell::$path::Lazy::new(move || text);
                assert!(!estimate_unique_allocated_data(&lazy).complete);
                assert!(once_cell::$path::Lazy::get(&lazy).is_none());
                once_cell::$path::Lazy::force(&lazy);
                let estimate = estimate_unique_allocated_data(&lazy);
                assert_eq!(estimate.bytes, bytes);
                assert!(estimate.complete);
            }};
        }
        check!(sync);
        check!(unsync);
    }

    #[test]
    fn test_existing_fn_pointer_and_no_capture_initializers() {
        let function: once_cell::sync::Lazy<String> = once_cell::sync::Lazy::new(String::new);
        assert_eq!(estimate_unique_allocated_data(&function).bytes, 0);
        let no_capture = once_cell::unsync::Lazy::new(|| 1u32);
        assert!(estimate_unique_allocated_data(&no_capture).complete);
        assert!(once_cell::unsync::Lazy::get(&no_capture).is_none());
    }
}
