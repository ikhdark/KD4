//! The canonical content version of a TOML or JSON value.

use serde::Serialize;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;
use std::io;
use toml::Value as TomlValue;

pub fn version_for_toml(value: &TomlValue) -> String {
    // Keep existing content identities for ordinary TOML and non-finite
    // floats. A new domain covers only values containing a real datetime.
    let types = TomlSpecialTypes::scan(value);
    let domain: &[u8] = if types.datetime {
        b"\0toml-datetime-v2\0"
    } else if types.non_finite {
        b"\0toml-nonfinite-v1\0"
    } else {
        b""
    };
    version_in_domain(&CanonicalToml(value), domain)
}

#[derive(Default)]
struct TomlSpecialTypes {
    datetime: bool,
    non_finite: bool,
}

impl TomlSpecialTypes {
    fn scan(value: &TomlValue) -> Self {
        fn visit(value: &TomlValue, types: &mut TomlSpecialTypes) {
            // Datetimes have precedence when selecting the hash domain.
            if types.datetime {
                return;
            }
            match value {
                TomlValue::Datetime(_) => types.datetime = true,
                TomlValue::Float(value) => types.non_finite |= !value.is_finite(),
                TomlValue::Array(items) => {
                    for item in items {
                        visit(item, types);
                    }
                }
                TomlValue::Table(table) => {
                    for item in table.values() {
                        visit(item, types);
                    }
                }
                _ => {}
            }
        }

        let mut types = Self::default();
        visit(value, &mut types);
        types
    }
}

struct CanonicalToml<'a>(&'a TomlValue);

impl Serialize for CanonicalToml<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            TomlValue::String(value) => serializer.serialize_str(value),
            TomlValue::Integer(value) => serializer.serialize_i64(*value),
            TomlValue::Boolean(value) => serializer.serialize_bool(*value),
            TomlValue::Float(value) if value.is_finite() => serializer.serialize_f64(*value),
            // TOML has no null, so no user array can imitate either tag.
            // The second element distinguishes a datetime from float bits.
            TomlValue::Float(value) => ((), value.to_bits()).serialize(serializer),
            TomlValue::Datetime(value) => ((), value.to_string()).serialize(serializer),
            TomlValue::Array(items) => serializer.collect_seq(items.iter().map(CanonicalToml)),
            TomlValue::Table(table) => {
                let mut entries: Vec<_> = table.iter().collect();
                entries.sort_unstable_by_key(|(key, _)| *key);
                serializer.collect_map(
                    entries.into_iter().map(|(key, value)| (key, CanonicalToml(value))),
                )
            }
        }
    }
}

/// Canonical content identity for JSON inputs, including null and nested objects.
pub fn version_for_json(value: &JsonValue) -> String {
    version_in_domain(&CanonicalJson(value), b"")
}

struct CanonicalJson<'a>(&'a JsonValue);

impl Serialize for CanonicalJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            JsonValue::Array(items) => serializer.collect_seq(items.iter().map(CanonicalJson)),
            JsonValue::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_unstable_by_key(|(key, _)| *key);
                serializer.collect_map(
                    entries.into_iter().map(|(key, value)| (key, CanonicalJson(value))),
                )
            }
            value => value.serialize(serializer),
        }
    }
}

struct HashWriter(Sha256);

impl io::Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn version_in_domain(value: &impl Serialize, domain: &[u8]) -> String {
    let mut writer = HashWriter(Sha256::new());
    writer.0.update(domain);
    if serde_json::to_writer(&mut writer, value).is_err() {
        // As before, use only the domain if serialization fails.
        writer.0 = Sha256::new();
        writer.0.update(domain);
    }
    let hash = hex::encode(writer.0.finalize());
    format!("sha256:{hash}")
}
