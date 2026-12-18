//! Scoped cache envelope, raw revision comparison and bounded serialization.

use super::ModelsCache;
use crate::catalog::validate_catalog_capabilities;
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::openai_models::ModelInfo;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::de::MapAccess;
use serde::de::Visitor;
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

const MAX_CACHED_SCOPES: usize = 8;
// Each scoped remote listing is bounded to 32 MiB by ModelsClient.
pub(super) const MAX_CACHE_BYTES: usize = MAX_CACHED_SCOPES * 32 * 1024 * 1024;
// Keep the envelope's schema key to fence publications by cache format across
// processes. Older rows lost Ultra preferences, access metadata and retirement
// dates; their validators must not renew a partial catalog on a 304.
const CACHE_SCHEMA_VERSION: u32 = 5;

#[derive(Clone)]
pub(crate) struct CacheWriteBasis {
    pub(super) disk_revision: DiskRevision,
    client_version: String,
    provider_cache_identity: String,
    pub(super) catalog_validated: bool,
}

impl CacheWriteBasis {
    pub(super) fn matches(
        &self,
        entry: Option<&CacheEntry<'_>>,
        expected_version: &str,
        expected_identity: &str,
    ) -> bool {
        self.client_version == expected_version
            && self.provider_cache_identity == expected_identity
            && match (&self.disk_revision, entry) {
                (DiskRevision::Missing, None) => true,
                (
                    DiskRevision::Entry(expected),
                    Some(CacheEntry {
                        fields: actual,
                        header: Ok(_),
                        ..
                    }),
                ) => {
                    expected.len() == actual.len()
                        && expected.iter().zip(actual).all(
                            |((key, value), (other_key, other_value))| {
                                key == other_key && value.get() == other_value.get()
                            },
                        )
                }
                (DiskRevision::Opaque(expected), Some(entry)) if entry.header.is_err() => {
                    expected.as_slice() == entry.contents
                }
                _ => false,
            }
    }
}

#[derive(Clone)]
pub(super) enum DiskRevision {
    Missing,
    // Compare the full selected entry, excluding the outer sibling list. A
    // revision or ETag alone is not a complete comparison, and moving an
    // unchanged current entry into "previous" is not a conflicting write.
    Entry(Arc<OwnedRawFields>),
    Opaque(Arc<Vec<u8>>),
}

/// Typed metadata for the selected entry only, without decoding its model list.
pub(super) struct ModelsCacheHeader {
    pub(super) fetched_at: DateTime<Utc>,
    pub(super) etag: Option<String>,
}

impl ModelsCacheHeader {
    fn parse(fields: &RawFields<'_>, duplicate_header: bool) -> io::Result<Self> {
        if duplicate_header {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "duplicate models cache entry field",
            ));
        }
        // Decode the revision to reject malformed metadata, even though the
        // mutation guard compares the selected raw fields.
        let _: u64 = required_cache_field(fields, "revision")?;
        Ok(Self {
            fetched_at: required_cache_field(fields, "fetched_at")?,
            etag: optional_cache_field(fields, "etag")?,
        })
    }

    /// Time since the entry was fetched; `None` for a future timestamp.
    pub(super) fn age(&self) -> Option<Duration> {
        Utc::now()
            .signed_duration_since(self.fetched_at)
            .to_std()
            .ok()
    }
}

type RawFields<'a> = BTreeMap<String, &'a RawValue>;
type OwnedRawFields = BTreeMap<String, Box<RawValue>>;

// Parse each raw value once while detecting duplicate known fields; unknown
// extensions remain opaque raw values for exact comparison and preservation.
struct IndexedFields<'a> {
    fields: RawFields<'a>,
    duplicate_header: bool,
}

impl<'de> Deserialize<'de> for IndexedFields<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = IndexedFields<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a models cache object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = RawFields::new();
                let mut duplicate_header = false;
                while let Some((key, value)) = map.next_entry::<String, &'de RawValue>()? {
                    let known = matches!(
                        key.as_str(),
                        "revision"
                            | "fetched_at"
                            | "etag"
                            | "effort_updates_schema"
                            | "client_version"
                            | "provider_cache_identity"
                            | "models"
                    );
                    if fields.insert(key, value).is_some() && known {
                        duplicate_header = true;
                    }
                }
                Ok(IndexedFields {
                    fields,
                    duplicate_header,
                })
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}

/// The flat envelope has the newest entry at the top. Keep the previous list
/// raw: a lookup of that top entry does not need to parse the sibling index.
struct CacheFileIndex<'a> {
    top: RawFields<'a>,
    duplicate_header: bool,
    previous: Option<&'a RawValue>,
}

impl<'a> CacheFileIndex<'a> {
    fn parse(contents: &'a [u8]) -> io::Result<Self> {
        let IndexedFields {
            mut fields,
            duplicate_header,
        } = serde_json::from_slice(contents).map_err(invalid_json)?;
        let previous = fields.remove("previous");
        Ok(Self {
            top: fields,
            duplicate_header,
            previous,
        })
    }

    fn previous(&self) -> Vec<&'a RawValue> {
        self.previous
            .and_then(|previous| serde_json::from_str(previous.get()).ok())
            .unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct CacheEntryKey<'a> {
    #[serde(borrow)]
    provider_cache_identity: Option<&'a RawValue>,
    #[serde(borrow)]
    client_version: Option<&'a RawValue>,
    #[serde(borrow)]
    revision: Option<&'a RawValue>,
    #[serde(borrow)]
    effort_updates_schema: Option<&'a RawValue>,
}

impl<'a> CacheEntryKey<'a> {
    fn from_top(top: &RawFields<'a>) -> Self {
        Self {
            provider_cache_identity: top.get("provider_cache_identity").copied(),
            client_version: top.get("client_version").copied(),
            revision: top.get("revision").copied(),
            effort_updates_schema: top.get("effort_updates_schema").copied(),
        }
    }

    fn parse(raw: &'a RawValue) -> Option<Self> {
        if !raw.get().trim_ascii_start().starts_with('{') {
            return None;
        }
        serde_json::from_str(raw.get()).ok()
    }

    fn provider_cache_identity(&self) -> Option<String> {
        serde_json::from_str(self.provider_cache_identity?.get()).ok()
    }

    fn client_version(&self) -> Option<String> {
        serde_json::from_str(self.client_version?.get()).ok()
    }

    fn revision(&self) -> Option<u64> {
        serde_json::from_str(self.revision?.get()).ok()
    }

    fn effort_updates_schema(&self) -> Option<u32> {
        serde_json::from_str(self.effort_updates_schema?.get()).ok()
    }

    fn matches(&self, expected_version: &str, expected_identity: &str) -> bool {
        self.provider_cache_identity().as_deref() == Some(expected_identity)
            && self.client_version().as_deref() == Some(expected_version)
            && self.effort_updates_schema() == Some(CACHE_SCHEMA_VERSION)
    }

    fn should_retain(&self, version: &str, identity: &str) -> bool {
        // Do not carry legacy catalogs or synthesized metadata into a new
        // publication. Preserve future versions opaquely for their own writers.
        self.provider_cache_identity()
            .is_some_and(|other_identity| match self.effort_updates_schema() {
                Some(schema) if schema > CACHE_SCHEMA_VERSION => true,
                Some(CACHE_SCHEMA_VERSION) => {
                    other_identity != identity || self.client_version().as_deref() != Some(version)
                }
                _ => false,
            })
    }
}

pub(super) enum CachePublication {
    Catalog {
        client_version: String,
        identity: String,
        fetched_at: DateTime<Utc>,
        cache: ModelsCache,
    },
    Renewed {
        fields: Arc<OwnedRawFields>,
        client_version: String,
        identity: String,
        fetched_at: DateTime<Utc>,
    },
}

impl CachePublication {
    /// Merge a publication with the exact snapshot validated under the file lock.
    pub(super) fn merge(self, contents: Option<&[u8]>) -> io::Result<Vec<u8>> {
        let existing = contents.and_then(|contents| CacheFileIndex::parse(contents).ok());
        let (version, identity) = self.scope();
        let mut last_revision = 0;
        let mut retained_top = None;
        let mut retained_previous = Vec::new();
        if let Some(existing) = &existing {
            // A readable revision participates in anti-ABA allocation even
            // when the corresponding catalog was written by a newer binary.
            let key = CacheEntryKey::from_top(&existing.top);
            last_revision = key.revision().unwrap_or(0);
            if key.should_retain(version, identity) {
                // Retain raw field values without nesting the outer previous list.
                retained_top =
                    Some(serde_json::value::to_raw_value(&existing.top).map_err(invalid_json)?);
            }
            for previous in existing.previous() {
                let Some(key) = CacheEntryKey::parse(previous) else {
                    continue;
                };
                last_revision = last_revision.max(key.revision().unwrap_or(0));
                if key.should_retain(version, identity) {
                    retained_previous.push(previous);
                }
            }
        }
        // Never reuse a numeric revision that an older writer may be
        // comparing. Exhaustion is a failed optional write, not a wrap.
        let revision = last_revision.checked_add(1).ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidData, "models cache revision exhausted")
        })?;
        let previous = retained_top
            .as_deref()
            .into_iter()
            .chain(retained_previous)
            .take(MAX_CACHED_SCOPES - 1)
            .collect();
        self.serialize(revision, previous)
    }

    fn scope(&self) -> (&str, &str) {
        match self {
            Self::Catalog {
                client_version,
                identity,
                ..
            }
            | Self::Renewed {
                client_version,
                identity,
                ..
            } => (client_version, identity),
        }
    }

    fn serialize(self, revision: u64, previous: Vec<&RawValue>) -> io::Result<Vec<u8>> {
        match self {
            Self::Catalog {
                client_version,
                identity,
                fetched_at,
                cache,
            } => {
                #[derive(Serialize)]
                struct Catalog {
                    effort_updates_schema: u32,
                    revision: u64,
                    fetched_at: DateTime<Utc>,
                    client_version: String,
                    provider_cache_identity: String,
                    #[serde(flatten)]
                    cache: ModelsCache,
                }

                let current = Catalog {
                    effort_updates_schema: CACHE_SCHEMA_VERSION,
                    revision,
                    fetched_at,
                    client_version,
                    provider_cache_identity: identity,
                    cache,
                };
                serialize_cache_file(&ModelsCacheFile { current, previous })
            }
            Self::Renewed {
                fields, fetched_at, ..
            } => {
                // Keep the validated model payload and unknown extensions raw.
                let fetched_at = serde_json::value::to_raw_value(&fetched_at).map_err(invalid_json)?;
                let revision = serde_json::value::to_raw_value(&revision).map_err(invalid_json)?;
                let mut current: BTreeMap<_, _> = fields
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_ref()))
                    .collect();
                current.insert("fetched_at", fetched_at.as_ref());
                current.insert("revision", revision.as_ref());
                serialize_cache_file(&ModelsCacheFile { current, previous })
            }
        }
    }
}

pub(super) fn cache_size_error() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        format!("models cache exceeds {MAX_CACHE_BYTES} bytes"),
    )
}

fn serialize_cache_file(value: &impl Serialize) -> io::Result<Vec<u8>> {
    #[derive(Default)]
    struct CacheBytes(Vec<u8>);

    impl io::Write for CacheBytes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_CACHE_BYTES - self.0.len() {
                return Err(cache_size_error());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut bytes = CacheBytes::default();
    serde_json::to_writer(&mut bytes, value).map_err(invalid_json)?;
    Ok(bytes.0)
}

// Keep the latest entry at the top with a bounded list of recently used scopes.
#[derive(Serialize)]
struct ModelsCacheFile<'a, T> {
    #[serde(flatten)]
    current: T,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    previous: Vec<&'a RawValue>,
}

pub(super) struct CacheEntry<'a> {
    contents: &'a [u8],
    pub(super) fields: RawFields<'a>,
    pub(super) header: io::Result<ModelsCacheHeader>,
}

/// Select only the requested scope from a single owned file snapshot.
pub(super) fn select_cache_entry<'a>(
    contents: &'a [u8],
    expected_version: &str,
    expected_identity: &str,
) -> Option<CacheEntry<'a>> {
    let index = match CacheFileIndex::parse(contents) {
        Ok(index) => index,
        Err(error) => {
            // An unreadable file is an opaque basis: a fetch may replace it,
            // but only if its contents haven't changed in the meantime.
            return Some(CacheEntry {
                contents,
                fields: RawFields::new(),
                header: Err(error),
            });
        }
    };
    // Select only the current format, searching in publication order.
    let top_key = CacheEntryKey::from_top(&index.top);
    let (contents, indexed) = if top_key.matches(expected_version, expected_identity) {
        (
            contents,
            Ok(IndexedFields {
                fields: index.top,
                duplicate_header: index.duplicate_header,
            }),
        )
    } else {
        let raw = index.previous().into_iter().find(|raw| {
            CacheEntryKey::parse(raw)
                .is_some_and(|key| key.matches(expected_version, expected_identity))
        })?;
        let contents = raw.get().as_bytes();
        (contents, serde_json::from_slice(contents).map_err(invalid_json))
    };
    let (fields, header) = match indexed {
        Ok(entry) => {
            let header = ModelsCacheHeader::parse(&entry.fields, entry.duplicate_header);
            (entry.fields, header)
        }
        Err(err) => (RawFields::new(), Err(err)),
    };
    Some(CacheEntry {
        contents,
        fields,
        header,
    })
}

pub(super) fn write_basis_from_entry(
    entry: Option<&CacheEntry<'_>>,
    expected_version: &str,
    expected_identity: &str,
) -> CacheWriteBasis {
    let disk_revision = match entry {
        Some(CacheEntry {
            fields,
            header: Ok(_),
            ..
        }) => DiskRevision::Entry(Arc::new(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), (*value).to_owned()))
                .collect(),
        )),
        Some(entry) => DiskRevision::Opaque(Arc::new(entry.contents.to_vec())),
        None => DiskRevision::Missing,
    };
    CacheWriteBasis {
        disk_revision,
        client_version: expected_version.to_owned(),
        provider_cache_identity: expected_identity.to_owned(),
        catalog_validated: false,
    }
}

fn invalid_json(err: serde_json::Error) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, err.to_string())
}

fn optional_cache_field<T: DeserializeOwned>(
    fields: &RawFields<'_>,
    name: &str,
) -> io::Result<Option<T>> {
    match fields.get(name) {
        Some(raw) => serde_json::from_str(raw.get()).map_err(invalid_json),
        None => Ok(None),
    }
}

fn required_cache_field<T: DeserializeOwned>(fields: &RawFields<'_>, name: &str) -> io::Result<T> {
    let raw = fields.get(name).ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidData, format!("missing models cache field {name}"))
    })?;
    serde_json::from_str(raw.get()).map_err(invalid_json)
}

pub(super) fn decode_models(fields: &RawFields<'_>) -> io::Result<Vec<ModelInfo>> {
    let models: Vec<ModelInfo> = required_cache_field(fields, "models")?;
    validate_catalog_capabilities(&models)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    Ok(models)
}
