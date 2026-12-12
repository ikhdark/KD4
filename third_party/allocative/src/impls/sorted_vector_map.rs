/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "sorted_vector_map")]

use sorted_vector_map::SortedVectorMap;
use sorted_vector_map::SortedVectorSet;

use crate::Key;
use crate::allocative_trait::Allocative;
use crate::impls::common::DATA_NAME;
use crate::impls::common::KEY_NAME;
use crate::impls::common::VALUE_NAME;
use crate::visitor::Visitor;

impl<K: Allocative + Ord, V: Allocative> Allocative for SortedVectorMap<K, V> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.mark_incomplete("SortedVectorMap spare capacity is not exposed");
        {
            let mut data = visitor.enter_unique(DATA_NAME, std::mem::size_of::<*const ()>());
            let mut entries = data.enter(
                Key::new("entries"),
                self.len() * std::mem::size_of::<(K, V)>(),
            );
            for (k, v) in self.iter() {
                entries.visit_field(KEY_NAME, k);
                entries.visit_field(VALUE_NAME, v);
            }
        }
        visitor.exit();
    }
}

impl<V: Allocative + Ord> Allocative for SortedVectorSet<V> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.mark_incomplete("SortedVectorSet spare capacity is not exposed");
        visitor.visit_generic_set_fields(self.iter());
        visitor.exit();
    }
}
