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

fn config_load_error(err: &std::io::Error) -> JSONRPCErrorError {
    if matches!(
        err.get_ref(),
        Some(source) if source.is::<crate::config_manager::ConfigGenerationChanged>()
    ) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_audit_failing_config_load_keeps_actions_and_retry_reason() {
        let auth_error = CloudConfigBundleLoadError::new(
            CloudConfigBundleLoadErrorCode::Auth,
            Some(401),
            "disposable auth fixture",
        );
        let auth: std::io::Result<()> = Err(std::io::Error::other(auth_error));
        let error = auth.map_config_load_error().expect_err("fixture fails");
        let data = error.data.expect("structured auth error");
        assert_eq!(data["reason"], "cloudConfigBundle");
        assert_eq!(data["action"], "relogin");
        assert_eq!(data["statusCode"], 401);
        let changed: std::io::Result<()> = Err(std::io::Error::other(
            crate::config_manager::ConfigGenerationChanged,
        ));
        assert!(is_config_generation_changed(
            &changed.map_config_load_error().expect_err("fixture fails")
        ));
    }
}
