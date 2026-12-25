//! Owns the change stamp of a physical rollout used to reuse a decoded view.

use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use crate::payload_artifact::PayloadBodyVersion;

/// A native change stamp for one resolved physical rollout, used only to
/// reuse an already decoded, version-scoped read projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolloutHistoryVersion {
    physical: PathBuf,
    stamp: PayloadBodyVersion,
}

impl RolloutHistoryVersion {
    pub async fn read(path: &Path) -> Option<Self> {
        let physical = crate::try_existing_rollout_path(path).await.ok().flatten()?;
        tokio::task::spawn_blocking(move || {
            use std::io::Seek;
            let mut file = crate::open_regular_rollout_identity_file(&physical).ok()?;
            let stamp = PayloadBodyVersion::from_file(&file)?;
            if physical.extension().is_some_and(|extension| extension == "jsonl") {
                file.seek(std::io::SeekFrom::End(-1)).ok()?;
                let mut tail = [0];
                file.read_exact(&mut tail).ok()?;
                // Never cache a projection of an unterminated live append.
                if tail != *b"\n" || PayloadBodyVersion::from_file(&file)? != stamp {
                    return None;
                }
            }
            Some(Self { physical, stamp })
        }).await.ok().flatten()
    }
}
