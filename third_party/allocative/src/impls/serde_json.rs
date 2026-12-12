/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "serde_json")]

use std::io;
use std::mem;

use serde::Serialize;
use serde_json::Number;
use serde_json::Value;
use serde_json::ser::Formatter;

use crate::Allocative;
use crate::Key;
use crate::Visitor;
use crate::impls::common::PTR_NAME;

// Dependency features may be unified by a consumer. The serializer's public
// formatter distinguishes a borrowed digit string from an inline number.
struct MeasureNumber<'a>(&'a mut Option<usize>);

impl Formatter for MeasureNumber<'_> {
    fn write_number_str<W: ?Sized + io::Write>(
        &mut self,
        _writer: &mut W,
        value: &str,
    ) -> io::Result<()> {
        *self.0 = Some(value.len());
        Ok(())
    }

    fn write_i64<W: ?Sized + io::Write>(&mut self, _writer: &mut W, _value: i64) -> io::Result<()> {
        Ok(())
    }

    fn write_u64<W: ?Sized + io::Write>(&mut self, _writer: &mut W, _value: u64) -> io::Result<()> {
        Ok(())
    }

    fn write_f64<W: ?Sized + io::Write>(&mut self, _writer: &mut W, _value: f64) -> io::Result<()> {
        Ok(())
    }
}

impl Allocative for Number {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        let mut digit_bytes = None;
        let mut serializer =
            serde_json::Serializer::with_formatter(io::sink(), MeasureNumber(&mut digit_bytes));
        if self.serialize(&mut serializer).is_err() {
            visitor.mark_incomplete("serde_json number serialization did not expose storage");
        } else if let Some(bytes) = digit_bytes {
            visitor.mark_incomplete("serde_json number's spare digit capacity is not exposed");
            let mut data = visitor.enter_unique(PTR_NAME, mem::size_of::<*const ()>());
            data.visit_simple(Key::new("digits"), bytes);
        }
    }
}

impl Allocative for serde_json::Map<String, Value> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.mark_incomplete(
            "serde_json object backing storage is not exposed; counting live fields only",
        );
        visitor.visit_generic_map_fields(self.iter());
    }
}

// The ordinary parser rejects nesting before this point. Bound traversal and
// flamegraph rendering for programmatically constructed values as well.
const MAX_JSON_DEPTH: u16 = 128;

impl Allocative for Value {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if visitor.json_depth == MAX_JSON_DEPTH
            && matches!(self, Value::Array(_) | Value::Object(_))
        {
            visitor.mark_incomplete("serde_json traversal depth limit reached");
            return;
        }
        visitor.json_depth += 1;
        match self {
            Value::Null | Value::Bool(_) => {}
            Value::Number(n) => visitor.visit_field(Key::new("Number"), n),
            Value::String(s) => visitor.visit_field(Key::new("String"), s),
            Value::Array(a) => visitor.visit_field(Key::new("Array"), a),
            Value::Object(o) => visitor.visit_field(Key::new("Object"), o),
        }
    }
}
