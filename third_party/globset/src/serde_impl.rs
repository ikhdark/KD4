use serde::{
    de::{Error, SeqAccess, Visitor},
    {Deserialize, Deserializer, Serialize, Serializer},
};

use crate::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};

/// A Serde wrapper that preserves a glob's matcher options, including the
/// platform-dependent backslash setting.
///
/// Its representation is a versioned tuple of the version, pattern and
/// options. Plain [`Glob`] retains its original string representation for
/// compatibility.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfiguredGlob(pub Glob);

impl AsRef<Glob> for ConfiguredGlob {
    fn as_ref(&self) -> &Glob {
        &self.0
    }
}

impl Serialize for ConfiguredGlob {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (1u8, self.0.glob(), self.0.serde_options()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ConfiguredGlob {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (version, pattern, [case, separator, backslash, empty, unclosed]) =
            <(u8, String, [bool; 5])>::deserialize(deserializer)?;
        if version != 1 {
            return Err(Error::custom("unsupported configured glob version"));
        }
        GlobBuilder::new(&pattern)
            .case_insensitive(case)
            .literal_separator(separator)
            .backslash_escape(backslash)
            .empty_alternates(empty)
            .allow_unclosed_class(unclosed)
            .build()
            .map(ConfiguredGlob)
            .map_err(Error::custom)
    }
}

impl Serialize for Glob {
    fn serialize<S: Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.glob())
    }
}

struct GlobVisitor;

impl<'de> Visitor<'de> for GlobVisitor {
    type Value = Glob;

    fn expecting(
        &self,
        formatter: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
        formatter.write_str("a glob pattern")
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: Error,
    {
        Glob::new(v).map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for Glob {
    fn deserialize<D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        deserializer.deserialize_str(GlobVisitor)
    }
}

struct GlobSetVisitor;

impl<'de> Visitor<'de> for GlobSetVisitor {
    type Value = GlobSet;

    fn expecting(
        &self,
        formatter: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
        formatter.write_str("an array of glob patterns")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut builder = GlobSetBuilder::new();
        while let Some(glob) = seq.next_element()? {
            builder.add(glob);
        }
        builder.build().map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for GlobSet {
    fn deserialize<D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(GlobSetVisitor)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::{ConfiguredGlob, Glob, GlobBuilder, GlobSet};

    #[test]
    fn glob_deserialize_borrowed() {
        let string = r#"{"markdown": "*.md"}"#;

        let map: HashMap<String, Glob> =
            serde_json::from_str(&string).unwrap();
        assert_eq!(map["markdown"], Glob::new("*.md").unwrap());
    }

    #[test]
    fn glob_deserialize_owned() {
        let string = r#"{"markdown": "*.md"}"#;

        let v: serde_json::Value = serde_json::from_str(&string).unwrap();
        let map: HashMap<String, Glob> = serde_json::from_value(v).unwrap();
        assert_eq!(map["markdown"], Glob::new("*.md").unwrap());
    }

    #[test]
    fn glob_deserialize_error() {
        let string = r#"{"error": "["}"#;

        let map = serde_json::from_str::<HashMap<String, Glob>>(&string);

        assert!(map.is_err());
    }

    #[test]
    fn glob_json_works() {
        let test_glob = Glob::new("src/**/*.rs").unwrap();

        let ser = serde_json::to_string(&test_glob).unwrap();
        assert_eq!(ser, "\"src/**/*.rs\"");

        let de: Glob = serde_json::from_str(&ser).unwrap();
        assert_eq!(test_glob, de);
    }

    #[test]
    fn configured_glob_preserves_options() {
        let pat = GlobBuilder::new(r"[Ab{\*x,}")
            .case_insensitive(true)
            .literal_separator(true)
            .backslash_escape(true)
            .empty_alternates(true)
            .allow_unclosed_class(true)
            .build()
            .unwrap();
        let matcher = pat.compile_matcher();
        assert!(matcher.is_match("[ab"));
        assert!(matcher.is_match("[ab*x"));
        assert!(!matcher.is_match("dir/[ab"));
        let glob = ConfiguredGlob(pat);
        let ser = serde_json::to_string(&glob).unwrap();
        let de: ConfiguredGlob = serde_json::from_str(&ser).unwrap();
        assert_eq!(glob, de);
        assert!(de.0.compile_matcher().is_match("[ab*x"));
        assert!(serde_json::from_str::<ConfiguredGlob>(&ser.replacen("[1,", "[2,", 1)).is_err());
    }

    #[test]
    fn glob_set_deserialize() {
        let j = r#" ["src/**/*.rs", "README.md"] "#;
        let set: GlobSet = serde_json::from_str(j).unwrap();
        assert!(set.is_match("src/lib.rs"));
        assert!(!set.is_match("Cargo.lock"));
    }
}
