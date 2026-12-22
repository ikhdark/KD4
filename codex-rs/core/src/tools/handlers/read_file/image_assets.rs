//! Materialize the host's bundled image workflow only when its locator is read.
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use sha2::Digest;
use sha2::Sha256;

macro_rules! asset {
    ($path:literal) => {
        (
            $path,
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../ext/image-generation/assets/",
                $path
            )),
        )
    };
}

const ASSETS: &[(&str, &[u8])] = &[
    asset!("LICENSE.txt"),
    asset!("references/cli.md"),
    asset!("references/codex-network.md"),
    asset!("references/image-api.md"),
    asset!("references/prompting.md"),
    asset!("references/sample-prompts.md"),
    asset!("scripts/image_gen.py"),
    asset!("scripts/remove_chroma_key.py"),
];

pub(super) fn resolve(home: &Path, isolated: bool) -> io::Result<PathBuf> {
    let mut hash = Sha256::new();
    for &(path, bytes) in ASSETS {
        hash.update(path);
        hash.update(bytes.len().to_le_bytes());
        hash.update(bytes);
    }
    let name = format!("imagegen-{}", hex::encode(hash.finalize()));
    let root = home.join(&name);
    if !root.try_exists()? {
        // Publish the entire bundle at once. A concurrent reader may win the rename.
        let stage = tempfile::tempdir_in(home)?;
        for &(path, bytes) in ASSETS {
            let file = stage.path().join(path);
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(file, bytes)?;
        }
        if let Err(error) = fs::rename(stage.path(), &root)
            && !root.is_dir()
        {
            return Err(error);
        }
    }
    // Never overwrite a modified helper or direct the model to run it.
    for &(path, bytes) in ASSETS {
        if fs::read(root.join(path))? != bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("modified image asset: {path}"),
            ));
        }
    }
    Ok(if isolated {
        Path::new("../home").join(name)
    } else {
        root
    })
}
