//! Owns the record of target directories that builds started from here filled.

use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::cargo_launch::CargoBuild;

const FOLDER: &str = "cache/build-seed";
const MAX_RECORDS: usize = 256;

#[derive(Deserialize, Serialize)]
struct Record {
    target: PathBuf,
    recipe: String,
    selection: String,
}

/// A target directory with units to offer.
pub(crate) struct Donor {
    pub(crate) target: PathBuf,
    /// The same packages and features were built there before.
    pub(crate) same_selection: bool,
}

/// One small file per target directory and recipe, so that parallel sessions never share a
/// file that one of them rewrites.
pub(crate) struct Donors(PathBuf);

impl Donors {
    pub(crate) fn of(home: &Path) -> Self {
        Self(home.join(FOLDER))
    }

    /// The directories that an equal recipe filled, the latest first. Gone ones are forgotten.
    pub(crate) fn for_build(&self, build: &CargoBuild) -> Vec<Donor> {
        let mut records = Vec::new();
        for (path, used) in self.records() {
            let Some(record) = std::fs::read(&path).ok()
                .and_then(|text| serde_json::from_slice::<Record>(&text).ok()) else { continue };
            if record.target.is_dir() {
                records.push((used, record));
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
        records.sort_unstable_by_key(|(used, _)| std::cmp::Reverse(*used));
        let mut found: Vec<Donor> = Vec::new();
        for (_, record) in &records {
            // Files can only be linked within one drive.
            let same_drive = record.target.components().next() == build.target.components().next();
            if same_drive && record.recipe == build.recipe && record.target != build.target
                && found.iter().all(|donor| donor.target != record.target)
            {
                found.push(Donor {
                    target: record.target.clone(),
                    same_selection: records.iter().any(|(_, other)| {
                        other.target == record.target
                            && other.recipe == build.recipe
                            && other.selection == build.selection
                    }),
                });
            }
        }
        found
    }
    /// Units are usable one by one, so a directory counts from the start of its first build.
    pub(crate) fn add(&self, build: &CargoBuild) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.0)?;
        let record = Record {
            target: build.target.clone(),
            recipe: build.recipe.clone(),
            selection: build.selection.clone(),
        };
        let text = serde_json::to_vec(&record)?;
        std::fs::write(self.0.join(format!("{}.json", hex::encode(Sha256::digest(&text)))), &text)?;
        let mut records = self.records();
        if records.len() > MAX_RECORDS {
            records.sort_unstable_by_key(|(_, used)| *used);
            for (path, _) in &records[..records.len() - MAX_RECORDS] {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }

    fn records(&self) -> Vec<(PathBuf, SystemTime)> {
        std::fs::read_dir(&self.0).into_iter().flatten().flatten()
            .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "json"))
            .filter_map(|entry| Some((entry.path(), entry.metadata().ok()?.modified().ok()?)))
            .collect()
    }
}
