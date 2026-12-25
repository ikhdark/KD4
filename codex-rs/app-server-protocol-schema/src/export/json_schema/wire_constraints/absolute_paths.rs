//! Owns the JSON rule for absolute path fields.

use serde_json::Map;
use serde_json::Value;

use super::wrap_property;

/// Rejects ordinary dot segments in an absolute path. Native verbatim paths keep theirs.
fn dot_segments() -> Value {
    serde_json::json!({
        "type": "string",
        "anyOf": [
            { "pattern": r"^/(?:[\s\S]*/)?\.{1,2}(?:/|$)" },
            {
                "pattern": r"^(?:[A-Za-z]:[\\/]|\\\\)(?:[\s\S]*[\\/])?\.{1,2}(?:[\\/]|$)",
                "not": { "pattern": r"^\\\\\?\\" }
            }
        ]
    })
}

/// The source path of a hook. Unlike the paths below, its UNC form may name a
/// server without a share.
pub(super) fn hook_source_path() -> Value {
    serde_json::json!({
        "pattern": r"^(?:/|[A-Za-z]:[\\/]|\\\\[^\\/]+(?:[\\/][^\\/]+|$))",
        "not": dot_segments(),
        "description": "Absolute output path without ordinary dot segments. The producer normalizes paths on its native platform and preserves native verbatim syntax."
    })
}

pub(super) fn constrain_path_contract(name: &str, object: &mut Map<String, Value>) {
    use serde_json::json;

    // Shape only: the selected runtime still owns its platform rules and
    // normalizes native paths. POSIX, drive-rooted, UNC and device paths are
    // permitted here; a drive-relative path is never absolute on either OS.
    const ABSOLUTE: &str = r"^(?:/|[A-Za-z]:[\\/]|\\\\(?:[^\\/]+)[\\/](?:[^\\/]+))";
    let fields: &[&str] = match name {
        "ThreadStartParams" | "ThreadResumeParams" | "ThreadForkParams" | "TurnStartParams" => {
            wrap_property(object, "runtimeWorkspaceRoots", json!({
                "items": { "pattern": ABSOLUTE }
            }));
            return;
        }
        "FsCopyParams" | "FsCreateDirectoryParams" | "FsGetMetadataParams"
        | "FsReadDirectoryParams" | "FsReadFileParams" | "FsReadFileRangeParams"
        | "FsRemoveParams" | "FsWatchParams" | "FsWriteFileParams" => {
            for field in ["sourcePath", "destinationPath", "path"] {
                wrap_property(object, field, json!({"anyOf": [
                    {"pattern": ABSOLUTE}, {"pattern": "^[Ff][Ii][Ll][Ee]:"}
                ]}));
            }
            return;
        }
        "PluginInstallParams" | "PluginReadParams" | "PluginShareSaveParams"
        | "ProcessSpawnParams" => {
            for field in ["marketplacePath", "pluginPath", "path", "cwd"] {
                wrap_property(object, field, json!({"pattern": ABSOLUTE}));
            }
            return;
        }
        "PluginInstalledParams" | "PluginListParams" => {
            for field in ["cwds"] {
                wrap_property(object, field, json!({"items": {"pattern": ABSOLUTE}}));
            }
            return;
        }
        "SelectedCapabilityRoot" => &["path"],
        "InitializeResponse" => &["codexHome"],
        "ServerPackageLayout" => &["packageDir", "binDir", "resourcesDir", "pathDir"],
        "ServerRuntimeInfo" => &["executablePath", "expectedLocalBinaryPath"],
        "ProjectRoot" => &["path"],
        "PermissionsRequestApprovalParams" => {
            wrap_property(object, "cwdUri", json!({"format": "uri", "pattern": "^[Ff][Ii][Ll][Ee]:"}));
            &["cwd"]
        }
        "ThreadBackgroundTerminal" => &["cwd"],
        "ConfigWriteResponse" => &["filePath"],
        _ => return,
    };
    let shape = json!({
        "pattern": ABSOLUTE,
        "not": dot_segments()
    });
    for field in fields {
        wrap_property(object, field, shape.clone());
    }
}
