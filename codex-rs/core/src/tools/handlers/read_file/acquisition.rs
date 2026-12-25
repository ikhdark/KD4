//! Owns which source a read_file request is served from.

use codex_tools::JsonToolOutput;

pub(super) enum EnvironmentFileRead {
    Snapshot((String, String, String, String)),
    Ranges(JsonToolOutput),
}
