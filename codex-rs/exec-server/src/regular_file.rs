use std::io;
use std::path::Path;

pub(crate) async fn open(path: &Path) -> io::Result<tokio::fs::File> {
    let (file, _) = open_with_metadata(path).await?;
    Ok(file)
}

pub(crate) async fn open_with_metadata(
    path: &Path,
) -> io::Result<(tokio::fs::File, std::fs::Metadata)> {
    let path = path.to_path_buf();
    let (file, metadata) = tokio::task::spawn_blocking(move || open_sync(&path))
        .await
        .map_err(io::Error::other)??;
    Ok((tokio::fs::File::from_std(file), metadata))
}

pub(crate) use codex_file_system::open_guarded_regular_file_for_read as open_sync;
