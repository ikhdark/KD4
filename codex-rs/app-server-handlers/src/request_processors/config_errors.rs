use super::CloudConfigBundleLoadError;
use super::CloudConfigBundleLoadErrorCode;
use super::JSONRPCErrorError;
use super::Result;
use super::internal_error;
use super::invalid_request;

fn cloud_config_bundle_load_error(err: &std::io::Error) -> Option<&CloudConfigBundleLoadError> {
    let mut current: Option<&(dyn std::error::Error + 'static)> = err
        .get_ref()
        .map(|source| source as &(dyn std::error::Error + 'static));
    while let Some(source) = current {
        if let Some(cloud_error) = source.downcast_ref::<CloudConfigBundleLoadError>() {
            return Some(cloud_error);
        }
        current = source.source();
    }
    None
}

pub(super) fn config_was_overtaken(err: &std::io::Error) -> bool {
    err.get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<crate::config_manager::ConfigGenerationChanged>)
}

fn config_load_error(err: &std::io::Error) -> JSONRPCErrorError {
    if config_was_overtaken(err) {
        let mut error = internal_error(err.to_string());
        error.data = Some(serde_json::json!({ "reason": "configurationChanged" }));
        return error;
    }
    let data = cloud_config_bundle_load_error(err).map(|cloud_error| {
        let mut data = serde_json::json!({
            "reason": "cloudConfigBundle",
            "errorCode": format!("{:?}", cloud_error.code()),
            "detail": cloud_error.to_string(),
        });
        if let Some(status_code) = cloud_error.status_code() {
            data["statusCode"] = serde_json::json!(status_code);
        }
        if cloud_error.code() == CloudConfigBundleLoadErrorCode::Auth {
            data["action"] = serde_json::json!("relogin");
        }
        data
    });

    let mut error = invalid_request(format!("failed to load configuration: {err}"));
    error.data = data;
    error
}

pub(super) fn is_config_generation_changed(error: &JSONRPCErrorError) -> bool {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("reason"))
        .and_then(serde_json::Value::as_str)
        == Some("configurationChanged")
}

pub(super) trait ConfigLoadResultExt<T> {
    fn map_config_load_error(self) -> Result<T, JSONRPCErrorError>;
}

impl<T> ConfigLoadResultExt<T> for std::io::Result<T> {
    fn map_config_load_error(self) -> Result<T, JSONRPCErrorError> {
        self.map_err(|err| config_load_error(&err))
    }
}
