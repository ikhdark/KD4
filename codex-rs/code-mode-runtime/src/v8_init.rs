use std::sync::OnceLock;

static V8_PLATFORM: OnceLock<Result<v8::SharedRef<v8::Platform>, String>> = OnceLock::new();

/// Initializes the process-wide V8 platform once; later calls reuse the result.
pub(crate) fn ensure_v8_initialized() -> Result<(), String> {
    match V8_PLATFORM.get_or_init(initialize_v8_platform) {
        Ok(_) => Ok(()),
        Err(error_text) => Err(error_text.clone()),
    }
}

fn initialize_v8_platform() -> Result<v8::SharedRef<v8::Platform>, String> {
    v8::icu::set_common_data_78(deno_core_icudata::ICU_DATA)
        .map_err(|error_code| format!("failed to initialize ICU data: {error_code}"))?;
    let platform = v8::new_default_platform(0, false).make_shared();
    v8::V8::initialize_platform(platform.clone());
    v8::V8::initialize();
    Ok(platform)
}
