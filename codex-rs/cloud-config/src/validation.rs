use codex_config::AbsolutePathBuf;
use codex_config::CloudConfigBundle;
use codex_config::CloudConfigBundleLayers;
use codex_config::CloudConfigLayerError;
use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;
use codex_config::compose_requirements;

pub(crate) fn validate_bundle(
    bundle: &CloudConfigBundle,
    base_dir: &AbsolutePathBuf,
) -> Result<(), CloudConfigBundleLoadError> {
    // Parser diagnostics can include managed TOML lines. This error is sent
    // over RPC, so report the failed stage without copying the payload.
    let bundle_layers = CloudConfigBundleLayers::from_borrowed_bundle(bundle, base_dir)
        .map_err(|err| match err {
            CloudConfigLayerError::Parse { .. } => invalid_bundle("failed to parse config.toml"),
            CloudConfigLayerError::Invalid { .. } => invalid_bundle("invalid config.toml fragment"),
        })?;
    let CloudConfigBundleLayers {
        baseline_requirements,
        enterprise_managed_requirements,
        system_overlay_requirements,
        ..
    } = bundle_layers;

    compose_requirements(
        baseline_requirements
            .into_iter()
            .chain(enterprise_managed_requirements)
            .chain(system_overlay_requirements),
    )
    .map_err(|_| invalid_bundle("failed to compose requirements.toml"))?;

    Ok(())
}

fn invalid_bundle(reason: &'static str) -> CloudConfigBundleLoadError {
    CloudConfigBundleLoadError::new(
        CloudConfigBundleLoadErrorCode::InvalidBundle,
        /*status_code*/ None,
        format!("invalid cloud config bundle: {reason}"),
    )
}
