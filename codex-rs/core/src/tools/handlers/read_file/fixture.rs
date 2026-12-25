//! Owns reading a file from the retrieval fixture instead of a live source.

use codex_sandboxing::RetrievalFixture;

use crate::FunctionCallError;

use super::MAX_FILE_BYTES;
use super::arguments::ReadFileArgs;
use super::is_host_locator;

pub(super) fn read_fixture_file(
    fixture: &RetrievalFixture,
    args: &ReadFileArgs,
) -> Result<(String, String, String, String), FunctionCallError> {
    if args.revision.is_some() || args.if_file_revision.is_some()
        || args.encoding.is_some() || args.resume_filter.is_some()
        || is_host_locator(&args.path)
    {
        return Err(FunctionCallError::RespondToModel(
            "fixture reads support only UTF-8 file snapshots".into(),
        ));
    }
    let (relative, text) = fixture.scope(&args.path)
        .and_then(|key| fixture.files().get_key_value(&key))
        .ok_or_else(|| FunctionCallError::RespondToModel(
            "read_file requires a file in the retrieval fixture".into(),
        ))?;
    if text.len() > MAX_FILE_BYTES {
        return Err(FunctionCallError::RespondToModel(
            "fixture file exceeds the read_file snapshot limit".into(),
        ));
    }
    let path = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(
        fixture.root().join(relative),
    ).map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    let uri = codex_utils_path_uri::PathUri::from_abs_path(&path);
    Ok((text.clone(), uri.inferred_native_path_string(), "retrieval-fixture".to_string(), uri.to_string()))
}
