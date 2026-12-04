// `pub` only for the `__private` re-export consumed by generated code.
#![allow(clippy::must_use_candidate)]

use ahash::AHashMap;
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{from_str, Value};
use std::{fmt, sync::LazyLock};

pub(crate) type ContentMediaTypeCheckType = fn(&str) -> bool;

// Use serde_json's normal token parser instead of IgnoredAny: it must still
// check numbers, UTF-16 escapes, trailing data and the normal recursion limit.
struct JsonSyntax;

impl<'de> Deserialize<'de> for JsonSyntax {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(JsonSyntax)
    }
}

impl<'de> Visitor<'de> for JsonSyntax {
    type Value = Self;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self, A::Error> {
        while sequence.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        while map.next_entry::<Self, Self>()?.is_some() {}
        Ok(self)
    }
}

pub fn is_json(instance_string: &str) -> bool {
    // Value interprets private map keys when serde_json's arbitrary_precision
    // or raw_value feature is enabled. Strings can spell those keys using
    // escapes; let Value handle both cases rather than duplicating its behavior.
    if instance_string.bytes().any(|byte| matches!(byte, b'$' | b'\\')) {
        from_str::<Value>(instance_string).is_ok()
    } else {
        from_str::<JsonSyntax>(instance_string).is_ok()
    }
}

pub(crate) static DEFAULT_CONTENT_MEDIA_TYPE_CHECKS: LazyLock<
    AHashMap<&'static str, ContentMediaTypeCheckType>,
> = LazyLock::new(|| {
    let mut map: AHashMap<&'static str, ContentMediaTypeCheckType> = AHashMap::with_capacity(1);
    map.insert("application/json", is_json);
    map
});
