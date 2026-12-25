//! Owns bounded rendering of a JSON literal as a TypeScript type.

use std::io::Write;

use serde_json::Value as JsonValue;

use super::RenderBudget;
use super::Rendered;

pub(super) const EMPTY_OBJECT: &str = "Record<string, never>";

pub(super) fn render_bounded_literal(value: &JsonValue, budget: &mut RenderBudget) -> Rendered {
    bound_literal_traversal(value, budget)?;
    // Stop serialization before a large literal is copied, without reserving the
    // whole output allowance for each ordinary enum member.
    let mut writer = BoundedLiteralWriter {
        bytes: Vec::new(),
        limit: budget.bytes,
    };
    write_typescript_literal(value, &mut writer).map_err(|_| ())?;
    budget.spend(writer.bytes.len().max(1))?;
    String::from_utf8(writer.bytes).map_err(|_| ())
}

fn bound_literal_traversal(value: &JsonValue, budget: &mut RenderBudget) -> Result<(), ()> {
    budget.visit(|budget| match value {
        JsonValue::Array(values) => values
            .iter()
            .try_for_each(|value| bound_literal_traversal(value, budget)),
        JsonValue::Object(values) => {
            // Structural TS object types cannot enforce all constant-object
            // semantics (notably extra keys). Keep the authoritative schema.
            budget.incomplete = true;
            values.values().try_for_each(|value| bound_literal_traversal(value, budget))
        }
        _ => Ok(()),
    })
}

struct BoundedLiteralWriter {
    bytes: Vec<u8>,
    limit: usize,
}

fn write_typescript_literal(value: &JsonValue, writer: &mut BoundedLiteralWriter) -> std::io::Result<()> {
    match value {
        JsonValue::Number(number) if number.as_i64().is_some_and(|number| number.unsigned_abs() > crate::MAX_JS_SAFE_INTEGER)
            || number.as_u64().is_some_and(|number| number > crate::MAX_JS_SAFE_INTEGER) => write!(writer, "{number}n"),
        JsonValue::Array(values) => {
            writer.write_all(b"[")?;
            for (index, value) in values.iter().enumerate() {
                if index != 0 { writer.write_all(b",")?; }
                write_typescript_literal(value, writer)?;
            }
            writer.write_all(b"]")
        }
        JsonValue::Object(values) => {
            if values.is_empty() { return writer.write_all(EMPTY_OBJECT.as_bytes()); }
            writer.write_all(b"{")?;
            for (index, (key, value)) in values.iter().enumerate() {
                if index != 0 { writer.write_all(b",")?; }
                serde_json::to_writer(&mut *writer, key).map_err(std::io::Error::other)?;
                writer.write_all(b":")?;
                write_typescript_literal(value, writer)?;
            }
            writer.write_all(b"}")
        }
        _ => serde_json::to_writer(writer, value).map_err(std::io::Error::other),
    }
}

impl std::io::Write for BoundedLiteralWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other("schema rendering limit reached"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
