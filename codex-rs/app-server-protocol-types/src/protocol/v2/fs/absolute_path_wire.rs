//! Owns the wire spelling of absolute filesystem paths.

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serializer;
use serde::de;
use std::borrow::Cow;

// Preserve the legacy string for every Unicode native path. A file URI
// uses the existing PathUri representation only when native JSON cannot
// represent the path.
fn to_wire(path: &AbsolutePathBuf) -> Cow<'_, str> {
    match path.as_path().to_str() {
        Some(path) => Cow::Borrowed(path),
        None => Cow::Owned(PathUri::from_abs_path(path).to_string()),
    }
}

pub(super) fn from_wire<E: de::Error>(path: String) -> Result<AbsolutePathBuf, E> {
    // No absolute native spelling starts with a URI scheme. Do not
    // interpret percent escapes in native paths.
    const FILE_SCHEME: &str = "file:";
    if path
        .get(..FILE_SCHEME.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(FILE_SCHEME))
    {
        return PathUri::parse(&path)
            .map_err(|_| E::custom("invalid filesystem path URI"))?
            .to_abs_path()
            .map_err(|_| E::custom("filesystem path URI is not a native absolute path"));
    }
    AbsolutePathBuf::deserialize(de::value::StringDeserializer::<E>::new(path))
}

pub(super) fn serialize<S>(path: &AbsolutePathBuf, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&to_wire(path))
}

pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<AbsolutePathBuf, D::Error>
where
    D: Deserializer<'de>,
{
    from_wire(String::deserialize(deserializer)?)
}

pub(super) mod list {
    use super::from_wire;
    use super::to_wire;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serializer;

    pub(in super::super) fn serialize<S>(
        paths: &[AbsolutePathBuf],
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(paths.iter().map(to_wire))
    }

    pub(in super::super) fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<Vec<AbsolutePathBuf>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Vec::<String>::deserialize(deserializer)?
            .into_iter()
            .map(from_wire)
            .collect()
    }
}
