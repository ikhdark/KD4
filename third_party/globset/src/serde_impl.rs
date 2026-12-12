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
