//! A dependency-free executable that plain rustc compiles. It runs the KDR
//! commands that must work before, and without, any Cargo build.
mod case_tracker {
    include!(env!("KDR_CASE_TRACKER_SOURCE"));
}
mod artifact_retention;
mod cargo_diagnostic_pins;
mod cargo_diagnostic_retirement;
#[cfg(kdr_benchmark_policy)]
mod benchmark_policy {
    include!(env!("KDR_BENCHMARK_POLICY_SOURCE"));
}
#[cfg(kdr_frontend_ipc)]
mod frontend_ipc {
    include!(env!("KDR_FRONTEND_IPC_SOURCE"));
}
#[cfg(kdr_link_diagnostics)]
mod link_diagnostics {
    include!(env!("KDR_LINK_DIAGNOSTICS_SOURCE"));
}
mod private_home;
#[cfg(kdr_prompt_source)]
mod prompt_source {
    include!(env!("KDR_PROMPT_SOURCE"));
}
mod resources;
#[cfg(kdr_request_census)]
mod request_census {
    include!(env!("KDR_REQUEST_CENSUS_SOURCE"));
}
mod scratch_path;
#[cfg(kdr_runtime_verification)]
mod runtime_verification {
    include!(concat!(env!("KDR_RUNTIME_VERIFICATION_SOURCE"), "/mod.rs"));
}

use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

const NATIVE_BUILD_SOURCE: &str = "../KD4/scripts/build/kdr-native";

mod checksum {
    use std::{
        io,
        ptr::{null, null_mut},
    };
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptOpenAlgorithmProvider(
            handle: *mut usize,
            id: *const u16,
            implementation: *const u16,
            flags: u32,
        ) -> i32;
        fn BCryptCloseAlgorithmProvider(handle: usize, flags: u32) -> i32;
        fn BCryptCreateHash(
            alg: usize,
            handle: *mut usize,
            object: *mut u8,
            length: u32,
            secret: *const u8,
            secret_len: u32,
            flags: u32,
        ) -> i32;
        fn BCryptHashData(handle: usize, data: *const u8, length: u32, flags: u32) -> i32;
        fn BCryptFinishHash(handle: usize, result: *mut u8, size: u32, flags: u32) -> i32;
        fn BCryptDestroyHash(handle: usize) -> i32;
    }
    fn status(code: i32) -> io::Result<()> {
        if code >= 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "SHA-256 failed: NTSTATUS {code:#x}"
            )))
        }
    }
    pub struct Sha256 {
        provider: usize,
        hash: usize,
    }
    impl Sha256 {
        pub fn new() -> io::Result<Self> {
            let mut sha = Self {
                provider: 0,
                hash: 0,
            };
            let alg = [83, 72, 65, 50, 53, 54, 0];
            status(unsafe {
                BCryptOpenAlgorithmProvider(&mut sha.provider, alg.as_ptr(), null(), 0)
            })?;
            status(unsafe {
                BCryptCreateHash(sha.provider, &mut sha.hash, null_mut(), 0, null(), 0, 0)
            })?;
            Ok(sha)
        }
        pub fn update(&mut self, bytes: &[u8]) -> io::Result<()> {
            for chunk in bytes.chunks(1024 * 1024) {
                status(unsafe {
                    BCryptHashData(self.hash, chunk.as_ptr(), chunk.len() as u32, 0)
                })?;
            }
            Ok(())
        }
        pub fn finish(self) -> io::Result<[u8; 32]> {
            let mut result = [0; 32];
            status(unsafe { BCryptFinishHash(self.hash, result.as_mut_ptr(), 32, 0) })?;
            Ok(result)
        }
    }
    impl Drop for Sha256 {
        fn drop(&mut self) {
            if self.hash != 0 {
                unsafe {
                    BCryptDestroyHash(self.hash);
                }
            }
            if self.provider != 0 {
                unsafe {
                    BCryptCloseAlgorithmProvider(self.provider, 0);
                }
            }
        }
    }
}

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn benchmark_policy_is_current(root: &Path) -> bool {
    let source = root.join("scripts/runtime/benchmark_policy.rs");
    #[cfg(kdr_benchmark_policy)]
    return fs::read(source)
        .is_ok_and(|actual| actual == include_bytes!(env!("KDR_BENCHMARK_POLICY_SOURCE")));
    // Older checkouts still use the other bootstrap commands.
    #[cfg(not(kdr_benchmark_policy))]
    return source.try_exists().is_ok_and(|exists| !exists);
}

fn runtime_verifier_is_current(root: &Path) -> bool {
    #[cfg(kdr_runtime_verification)]
    return runtime_verification::sources_current(root);
    #[cfg(not(kdr_runtime_verification))]
    return root
        .join("scripts/runtime/verification/mod.rs")
        .try_exists()
        .is_ok_and(|exists| !exists);
}

fn frontend_ipc_is_current(root: &Path) -> bool {
    let source = root.join("scripts/frontend/windows_ipc_qualification.rs");
    let source = match source.try_exists() {
        Ok(true) => source,
        Ok(false) => root.join("frontend/scripts/windows_ipc_qualification.rs"),
        Err(_) => return false,
    };
    #[cfg(kdr_frontend_ipc)]
    return fs::read(source)
        .is_ok_and(|actual| actual == include_bytes!(env!("KDR_FRONTEND_IPC_SOURCE")));
    #[cfg(not(kdr_frontend_ipc))]
    return source.try_exists().is_ok_and(|exists| !exists);
}

fn request_census_is_current(root: &Path) -> bool {
    let source = root.join("scripts/runtime/request_census.rs");
    #[cfg(kdr_request_census)]
    return fs::read(source)
        .is_ok_and(|actual| actual == include_bytes!(env!("KDR_REQUEST_CENSUS_SOURCE")));
    #[cfg(not(kdr_request_census))]
    return source.try_exists().is_ok_and(|exists| !exists);
}

fn link_diagnostics_is_current(root: &Path) -> bool {
    let source = root.join("scripts/build/link_diagnostics.rs");
    #[cfg(kdr_link_diagnostics)]
    return fs::read(source)
        .is_ok_and(|actual| actual == include_bytes!(env!("KDR_LINK_DIAGNOSTICS_SOURCE")));
    #[cfg(not(kdr_link_diagnostics))]
    return source.try_exists().is_ok_and(|exists| !exists);
}

fn prompt_source_is_current(root: &Path) -> bool {
    let source = root.join("scripts/runtime/prompt_source.rs");
    #[cfg(kdr_prompt_source)]
    return fs::read(source).is_ok_and(|actual| actual == include_bytes!(env!("KDR_PROMPT_SOURCE")));
    #[cfg(not(kdr_prompt_source))]
    return source.try_exists().is_ok_and(|exists| !exists);
}

fn bootstrap_is_current(root: &Path) -> bool {
    let Ok(checkout) = std::path::absolute(root) else {
        return false;
    };
    let build_source = resources::canonical_main_root(&checkout).join(NATIVE_BUILD_SOURCE);
    let files: &[(&str, &[u8])] = &[
        (
            "artifact_retention.rs",
            include_bytes!("artifact_retention.rs"),
        ),
        ("bootstrap.rs", include_bytes!("bootstrap.rs")),
        ("cargo_diagnostic_pins.rs", include_bytes!("cargo_diagnostic_pins.rs")),
        ("cargo_diagnostic_retirement.rs", include_bytes!("cargo_diagnostic_retirement.rs")),
        ("private_home.rs", include_bytes!("private_home.rs")),
        ("resources.rs", include_bytes!("resources.rs")),
        ("scratch_path.rs", include_bytes!("scratch_path.rs")),
    ];
    files.iter().all(|(name, expected)| {
        fs::read(build_source.join(name)).is_ok_and(|actual| actual == *expected)
    }) && fs::read(root.join("scripts/runtime/cases/tracker.rs"))
        .is_ok_and(|actual| actual == include_bytes!(env!("KDR_CASE_TRACKER_SOURCE")))
        && benchmark_policy_is_current(root)
        && runtime_verifier_is_current(root)
        && frontend_ipc_is_current(root)
        && link_diagnostics_is_current(root)
        && request_census_is_current(root)
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    if let Some(root) = args.first()
        && (!bootstrap_is_current(Path::new(root))
            || (args.get(1).is_some_and(|arg| arg == "--prompt-source")
                && !prompt_source_is_current(Path::new(root))))
    {
        // Application results below are restricted to u8. This launcher-only
        // signal means no command began and can be retried without replaying it.
        std::process::exit(256);
    }
    let result = (|| -> io::Result<i32> {
        match &args[..] {
            [_, check] if check == "--bootstrap-current" => Ok(0),
            #[cfg(kdr_prompt_source)]
            [_, option, mode] if option == "--prompt-source" => {
                prompt_source::command(mode)?;
                Ok(0)
            }
            #[cfg(kdr_request_census)]
            [_, option] if option == "--request-census" => {
                request_census::command()?;
                Ok(0)
            }
            #[cfg(kdr_benchmark_policy)]
            [_, option] if option == "--benchmark-policy" => {
                benchmark_policy::command()?;
                Ok(0)
            }
            #[cfg(kdr_frontend_ipc)]
            [_, option, router, client] if option == "--frontend-ipc-router" => {
                frontend_ipc::command(router, client)?;
                Ok(0)
            }
            [_, option, action] if option == "--case-tracker" => {
                let action = action.to_str().ok_or_else(|| io::Error::other("invalid tracker action"))?;
                case_tracker::command(action).map_err(io::Error::other)?;
                Ok(0)
            }
            [root, option, action @ ..] if option == "--private-home" => {
                private_home::command(Path::new(root), action)?;
                Ok(0)
            }
            #[cfg(kdr_runtime_verification)]
            [root, option] if option == "--verify-runtime" => {
                runtime_verification::command(Path::new(root))
            }
            #[cfg(kdr_runtime_verification)]
            [root, option, binary, digest] if option == "--verify-kda-python" => {
                let digest = digest.to_str().ok_or_else(|| io::Error::other("invalid KDA executable digest"))?;
                runtime_verification::verify_kda_python(Path::new(root), Path::new(binary), digest)
            }
            #[cfg(kdr_runtime_verification)]
            [root, option, binary, digest] if option == "--verify-kda-facts" => {
                let digest = digest.to_str().ok_or_else(|| io::Error::other("invalid KDA executable digest"))?;
                runtime_verification::verify_kda_fact_reports(Path::new(root), Path::new(binary), digest)
            }
            #[cfg(kdr_runtime_verification)]
            [root, option, binary, dispatcher_digest, cargo_digest] if option == "--verify-cargo" => {
                let invalid = || io::Error::other("invalid Cargo executable digest");
                runtime_verification::verify_cargo(
                    Path::new(root),
                    Path::new(binary),
                    dispatcher_digest.to_str().ok_or_else(invalid)?,
                    cargo_digest.to_str().ok_or_else(invalid)?,
                )?;
                Ok(0)
            }
            [root, option] if option == "--cargo-diagnostic-case-pins" => {
                let root = std::path::absolute(Path::new(root))?;
                cargo_diagnostic_retirement::pin_case_references(
                    resources::canonical_main_root(&root),
                )?;
                Ok(0)
            }
            [root, option] if option == "--expire-cargo-diagnostics" => {
                let root = std::path::absolute(Path::new(root))?;
                cargo_diagnostic_retirement::expire(resources::canonical_main_root(&root))?;
                Ok(0)
            }
            [root, option] if option == "--cargo-diagnostic-storage" => {
                let root = std::path::absolute(Path::new(root))?;
                artifact_retention::report_cargo_diagnostic_storage(
                    resources::canonical_main_root(&root),
                )?;
                Ok(0)
            }
            [root, option] if option == "--expired-cargo-lanes" => {
                let root = std::path::absolute(Path::new(root))?;
                artifact_retention::report_expired_cargo_lanes(&root)?;
                // Keep diagnostics on stderr: the legacy lane consumer parses
                // the exact tab-separated stdout protocol above.
                if let Err(error) =
                    cargo_diagnostic_retirement::expire(resources::canonical_main_root(&root))
                {
                    eprintln!("Cargo diagnostic expiry did not complete: {error}");
                }
                Ok(0)
            }
            #[cfg(kdr_link_diagnostics)]
            [root, option] if option == "--link-diagnostics" => {
                Ok(link_diagnostics::command(&std::path::absolute(Path::new(root))?))
            }
            [root, option] if option == "--scratch-directory" => {
                let root = std::path::absolute(Path::new(root))?;
                let owner = resources::canonical_main_root(&root);
                let path = scratch_path::directory(&root, owner)?;
                let output = path.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "KDR scratch path is not Unicode")
                })?;
                io::stdout().lock().write_all(output.as_bytes())?;
                Ok(0)
            }
            _ => Err(io::Error::other(
                "usage: kdr-bootstrap.exe KDR_ROOT OPTION [ARGS...]",
            )),
        }
    })();
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("KDR: {error}");
            ExitCode::FAILURE
        }
    }
}
