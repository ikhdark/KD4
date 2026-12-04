use crate::config::migrate::UnrecognizedSqlFiles;
use crate::error::BoxDynError;
use crate::migrate::{migration, Migration, MigrationType};
use crate::sql_str::{AssertSqlSafe, SqlSafeStr};
use futures_core::future::BoxFuture;

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// In the default implementation, a MigrationSource is a directory which
/// contains the migration SQL scripts. All these scripts must be stored in
/// files with names using the format `<VERSION>_<DESCRIPTION>.sql`, where
/// `<VERSION>` is a string that can be parsed into `i64` and its value is
/// greater than zero, and `<DESCRIPTION>` is a string.
///
/// Files that don't end in `.sql` are silently ignored. A `.sql` file that doesn't match this
/// format is an error by default, since it is usually a migration that was named incorrectly;
/// see [`ResolveConfig::unrecognized_sql_files`] to warn or ignore instead.
///
/// You can create a new empty migration script using sqlx-cli:
/// `sqlx migrate add <DESCRIPTION>`.
///
/// Note that migrations for each database are tracked using the
/// `_sqlx_migrations` table (stored in the database). If a migration's hash
/// changes and it has already been run, this will cause an error.
pub trait MigrationSource<'s>: Debug {
    fn resolve(self) -> BoxFuture<'s, Result<Vec<Migration>, BoxDynError>>;
}

impl<'s> MigrationSource<'s> for &'s Path {
    fn resolve(self) -> BoxFuture<'s, Result<Vec<Migration>, BoxDynError>> {
        // Behavior changed from previous because `canonicalize()` is potentially blocking
        // since it might require going to disk to fetch filesystem data.
        self.to_owned().resolve()
    }
}

impl MigrationSource<'static> for PathBuf {
    fn resolve(self) -> BoxFuture<'static, Result<Vec<Migration>, BoxDynError>> {
        // Technically this could just be `Box::pin(spawn_blocking(...))`
        // but that would actually be a breaking behavior change because it would call
        // `spawn_blocking()` on the current thread
        Box::pin(async move {
            crate::rt::spawn_blocking(move || {
                let migrations_with_paths = resolve_blocking(&self)?;

                Ok(migrations_with_paths.into_iter().map(|(m, _p)| m).collect())
            })
            .await
        })
    }
}

/// A [`MigrationSource`] implementation with configurable resolution.
///
/// `S` may be `PathBuf`, `&Path` or any type that implements `Into<PathBuf>`.
///
/// See [`ResolveConfig`] for details.
#[derive(Debug)]
pub struct ResolveWith<S>(pub S, pub ResolveConfig);

impl<'s, S: Debug + Into<PathBuf> + Send + 's> MigrationSource<'s> for ResolveWith<S> {
    fn resolve(self) -> BoxFuture<'s, Result<Vec<Migration>, BoxDynError>> {
        Box::pin(async move {
            let path = self.0.into();
            let config = self.1;

            let migrations_with_paths =
                crate::rt::spawn_blocking(move || resolve_blocking_with_config(&path, &config))
                    .await?;

            Ok(migrations_with_paths.into_iter().map(|(m, _p)| m).collect())
        })
    }
}

#[derive(thiserror::Error, Debug)]
#[error("{message}")]
pub struct ResolveError {
    message: String,
    #[source]
    source: Option<io::Error>,
}

/// Configuration for migration resolution using [`ResolveWith`].
#[derive(Debug, Default)]
pub struct ResolveConfig {
    ignored_chars: BTreeSet<char>,
    unrecognized_sql_files: UnrecognizedSqlFiles,
}

impl ResolveConfig {
    /// Return a default, empty configuration.
    pub fn new() -> Self {
        ResolveConfig {
            ignored_chars: BTreeSet::new(),
            unrecognized_sql_files: UnrecognizedSqlFiles::default(),
        }
    }

    /// Ignore a character when hashing migrations.
    ///
    /// The migration SQL string itself will still contain the character,
    /// but it will not be included when calculating the checksum.
    ///
    /// This can be used to ignore whitespace characters so changing formatting
    /// does not change the checksum.
    ///
    /// Adding the same `char` more than once is a no-op.
    ///
    /// ### Note: Changes Migration Checksum
    /// This will change the checksum of resolved migrations,
    /// which may cause problems with existing deployments.
    ///
    /// **Use at your own risk.**
    pub fn ignore_char(&mut self, c: char) -> &mut Self {
        self.ignored_chars.insert(c);
        self
    }

    /// Ignore one or more characters when hashing migrations.
    ///
    /// The migration SQL string itself will still contain these characters,
    /// but they will not be included when calculating the checksum.
    ///
    /// This can be used to ignore whitespace characters so changing formatting
    /// does not change the checksum.
    ///
    /// Adding the same `char` more than once is a no-op.
    ///
    /// ### Note: Changes Migration Checksum
    /// This will change the checksum of resolved migrations,
    /// which may cause problems with existing deployments.
    ///
    /// **Use at your own risk.**
    pub fn ignore_chars(&mut self, chars: impl IntoIterator<Item = char>) -> &mut Self {
        self.ignored_chars.extend(chars);
        self
    }

    /// Set what to do with a `.sql` file whose name does not parse as
    /// `<VERSION>_<DESCRIPTION>.sql`.
    ///
    /// Defaults to [`UnrecognizedSqlFiles::Error`]. Files that don't end in `.sql` are ignored
    /// regardless of this setting.
    pub fn unrecognized_sql_files(&mut self, behavior: UnrecognizedSqlFiles) -> &mut Self {
        self.unrecognized_sql_files = behavior;
        self
    }

    /// Iterate over the set of ignored characters.
    ///
    /// Duplicate `char`s are not included.
    pub fn ignored_chars(&self) -> impl Iterator<Item = char> + '_ {
        self.ignored_chars.iter().copied()
    }
}

// FIXME: paths should just be part of `Migration` but we can't add a field backwards compatibly
// since it's `#[non_exhaustive]`.
#[doc(hidden)]
pub fn resolve_blocking(path: &Path) -> Result<Vec<(Migration, PathBuf)>, ResolveError> {
    resolve_blocking_with_config(path, &ResolveConfig::new())
}

#[doc(hidden)]
pub fn resolve_blocking_with_config(
    path: &Path,
    config: &ResolveConfig,
) -> Result<Vec<(Migration, PathBuf)>, ResolveError> {
    let path = path.canonicalize().map_err(|e| ResolveError {
        message: format!("error canonicalizing path {}", path.display()),
        source: Some(e),
    })?;

    let s = fs::read_dir(&path).map_err(|e| ResolveError {
        message: format!("error reading migration directory {}", path.display()),
        source: Some(e),
    })?;

    let mut migrations = Vec::new();

    for res in s {
        let entry = res.map_err(|e| ResolveError {
            message: format!(
                "error reading contents of migration directory {}",
                path.display()
            ),
            source: Some(e),
        })?;

        let file_name = entry.file_name();
        if !file_name.as_encoded_bytes().ends_with(b".sql") {
            continue;
        }

        let entry_path = entry.path();
        // Follow symlinks for SQL candidates, but do not inspect ignored directory entries.
        let metadata = fs::metadata(&entry_path).map_err(|e| ResolveError {
            message: format!(
                "error getting metadata of migration path {}",
                entry_path.display()
            ),
            source: Some(e),
        })?;

        if !metadata.is_file() {
            continue;
        }

        // Keep supporting filenames with non-UTF-8 descriptions.
        let file_name = file_name.to_string_lossy();
        let parsed = file_name.split_once('_').and_then(|(prefix, description)| {
            let version = prefix.parse::<i64>().ok().filter(|version| *version > 0)?;
            let migration_type = MigrationType::from_filename(description);
            let description = description.strip_suffix(migration_type.suffix())?;
            Some((version, migration_type, description))
        });

        let Some((version, migration_type, description)) = parsed else {
            match config.unrecognized_sql_files {
                UnrecognizedSqlFiles::Error => {
                    return Err(ResolveError {
                        message: format!(
                            "error parsing migration filename {file_name:?}; \
                             expected the format `<VERSION>_<DESCRIPTION>.sql` with a positive \
                             integer version (e.g. `01_foo.sql`)"
                        ),
                        source: None,
                    });
                }
                UnrecognizedSqlFiles::Warn => {
                    tracing::warn!(
                        "skipping {file_name:?}: not of the format \
                         `<VERSION>_<DESCRIPTION>.sql` with a positive integer version \
                         (e.g. `01_foo.sql`)"
                    );
                }
                UnrecognizedSqlFiles::Ignore => {}
            }
            continue;
        };
        let description = description.replace('_', " ");

        let sql = fs::read_to_string(&entry_path).map_err(|e| ResolveError {
            message: format!(
                "error reading contents of migration {}: {e}",
                entry_path.display()
            ),
            source: Some(e),
        })?;

        // opt-out of migration transaction
        let no_tx = sql.starts_with("-- no-transaction");

        let checksum = checksum_with(&sql, &config.ignored_chars);

        migrations.push((
            Migration::with_checksum(
                version,
                Cow::Owned(description),
                migration_type,
                AssertSqlSafe(sql).into_sql_str(),
                checksum.into(),
                no_tx,
            ),
            entry_path,
        ));
    }

    migrations.sort();

    Ok(migrations)
}

fn checksum_with(sql: &str, ignored_chars: &BTreeSet<char>) -> Vec<u8> {
    if ignored_chars.is_empty() {
        // This is going to be much faster because it doesn't have to UTF-8 decode `sql`.
        return migration::checksum(sql);
    }

    migration::checksum_fragments(sql.split(|c| ignored_chars.contains(&c)))
}

#[test]
fn checksum_with_ignored_chars() {
    // Ensure that `checksum_with` returns the same digest for a given set of ignored chars
    // as the equivalent string with the characters removed.
    let ignored_chars = [
        ' ', '\t', '\r', '\n',
        // Zero-width non-breaking space (ZWNBSP), often added as a magic-number at the beginning
        // of UTF-8 encoded files as a byte-order mark (BOM):
        // https://en.wikipedia.org/wiki/Byte_order_mark
        '\u{FEFF}',
    ];

    // Copied from `examples/postgres/axum-social-with-tests/migrations/3_comment.sql`
    let sql = "\
        \u{FEFF}create table comment (\r\n\
            \tcomment_id uuid primary key default gen_random_uuid(),\r\n\
            \tpost_id uuid not null references post(post_id),\r\n\
            \tuser_id uuid not null references \"user\"(user_id),\r\n\
            \tcontent text not null,\r\n\
            \tcreated_at timestamptz not null default now()\r\n\
        );\r\n\
        \r\n\
        create index on comment(post_id, created_at);\r\n\
    ";

    let stripped_sql = sql.replace(&ignored_chars[..], "");

    let ignored_chars = BTreeSet::from(ignored_chars);

    let digest_ignored = checksum_with(sql, &ignored_chars);
    let digest_stripped = migration::checksum(&stripped_sql);

    assert_eq!(digest_ignored, digest_stripped);
}

const INVALID_NAMES: &[&str] = &[
    "schema.sql",
    "schema_dump.sql",
    "_name.sql",
    "9223372036854775808_name.sql",
    "-1_name.sql",
    "0_name.sql",
];

#[test]
fn resolve_errors_on_each_invalid_sql_filename() {
    for name in INVALID_NAMES {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(name), "SELECT 1;").unwrap();

        let error = resolve_blocking(dir.path()).unwrap_err();
        assert!(
            error.to_string().contains(name),
            "error should name the offending file {name}, got: {error}"
        );
    }
}

#[test]
fn resolve_can_skip_invalid_sql_filenames() {
    let dir = tempfile::tempdir().unwrap();
    for name in INVALID_NAMES {
        fs::write(dir.path().join(name), "SELECT 1;").unwrap();
    }
    for name in ["1_foo.sql", "9223372036854775807_bar.sql"] {
        fs::write(dir.path().join(name), "SELECT 1;").unwrap();
    }

    for behavior in [UnrecognizedSqlFiles::Warn, UnrecognizedSqlFiles::Ignore] {
        let mut config = ResolveConfig::new();
        config.unrecognized_sql_files(behavior);

        let migrations = resolve_blocking_with_config(dir.path(), &config).unwrap();
        let versions: Vec<_> = migrations.into_iter().map(|(m, _)| m.version).collect();
        assert_eq!(versions, [1, i64::MAX]);
    }
}

#[test]
fn resolve_keeps_repeated_suffixes_in_descriptions() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        "1_daily_report.sql.sql",
        "2_daily_report.up.sql.up.sql",
        "2_daily_report.down.sql.down.sql",
        "3_daily_report.sql",
    ] {
        fs::write(dir.path().join(name), "SELECT 1;").unwrap();
    }

    let migrations = resolve_blocking(dir.path()).unwrap();
    let descriptions: Vec<_> = migrations
        .iter()
        .map(|(m, _)| (m.description.as_ref(), m.migration_type))
        .collect();
    assert_eq!(
        descriptions,
        [
            ("daily report.sql", MigrationType::Simple),
            ("daily report.up.sql", MigrationType::ReversibleUp),
            ("daily report.down.sql", MigrationType::ReversibleDown),
            ("daily report", MigrationType::Simple),
        ],
    );
}

#[test]
fn resolve_does_not_ignore_invalid_sql_contents() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("1_invalid.sql"), [0xff]).unwrap();
    let mut config = ResolveConfig::new();
    config.unrecognized_sql_files(UnrecognizedSqlFiles::Ignore);
    let error = resolve_blocking_with_config(dir.path(), &config).unwrap_err();
    assert_eq!(error.source.unwrap().kind(), io::ErrorKind::InvalidData);
}

#[cfg(windows)]
#[test]
fn resolve_ignores_non_sql_entries_before_following_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing-target");
    std::os::windows::fs::symlink_file(&missing, dir.path().join("README.md")).unwrap();
    fs::write(dir.path().join("1_foo.sql"), "SELECT 1;").unwrap();
    assert_eq!(resolve_blocking(dir.path()).unwrap().len(), 1);

    // SQL candidates still follow symlinks and report real filesystem errors.
    std::os::windows::fs::symlink_file(&missing, dir.path().join("2_actual.sql")).unwrap();
    let error = resolve_blocking(dir.path()).unwrap_err();
    assert_eq!(error.source.unwrap().kind(), io::ErrorKind::NotFound);
}

#[test]
fn resolve_ignores_files_not_ending_in_sql() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("README.md"), "these are the migrations").unwrap();
    fs::write(dir.path().join(".gitkeep"), "").unwrap();
    fs::write(dir.path().join("1_foo.sql"), "create table foo();").unwrap();

    let migrations = resolve_blocking(dir.path()).unwrap();

    assert_eq!(migrations.len(), 1);
    assert_eq!(migrations[0].0.version, 1);
    assert_eq!(migrations[0].0.description, "foo");
}
