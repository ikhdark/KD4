use super::shared::v2_enum_from_core;
use codex_protocol::config_types::WindowsSandboxSetupMode as CoreWindowsSandboxSetupMode;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

v2_enum_from_core! {
    rename_all = "camelCase";
    export_to = "v2/";
    pub enum WindowsSandboxSetupMode from CoreWindowsSandboxSetupMode {
        Elevated,
        Unelevated,
    }
}
