//! A dependency-free stage-zero executable. Rustc compiles it before Cargo
//! enters the shared Windows resource pool to build the KDR application.
mod case_tracker {
    include!(env!("KDR_CASE_TRACKER_SOURCE"));
}
mod artifact_retention;
#[cfg(kdr_benchmark_policy)]
mod benchmark_policy {
    include!(env!("KDR_BENCHMARK_POLICY_SOURCE"));
}
mod environment;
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
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    process::{Command, ExitCode},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The copy of the build inputs inside the kept build target.
const SNAPSHOT: &str = "kdr-source";
const NATIVE_BUILD_SOURCE: &str = "../KD4/scripts/build/kdr-native";
/// Cargo's own target directory inside it.
const OUTPUTS: &str = "cargo";
/// Names the Cargo settings that everything in `OUTPUTS` was built with.
const OUTPUTS_KEY: &str = "cargo-settings.key";

fn build_lock(path: &Path) -> io::Result<File> {
    loop {
        let answer = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
            .open(path)
            .and_then(|file| {
                artifact_retention::check_regular(&file)?;
                Ok(file)
            });
        match answer {
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) => {
                thread::sleep(Duration::from_millis(100))
            }
            other => return other,
        }
    }
}

fn direct_source_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    check_direct_source(path, &metadata)?;
    Ok(metadata)
}

fn check_direct_source(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    if metadata.file_attributes() & 0x400 != 0 {
        return Err(io::Error::other(format!(
            "native build source cannot use a reparse point: {}",
            path.display()
        )));
    }
    Ok(())
}

fn collect_sources(root: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
    if !direct_source_metadata(root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing source {}", root.display()),
        ));
    }
    collect_tree(root, found)
}

fn collect_tree(root: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = entry.metadata()?;
        if metadata.is_dir() && matches!(entry.file_name().to_str(), Some(".git" | "target")) {
            continue;
        }
        check_direct_source(&path, &metadata)?;
        if metadata.is_dir() {
            collect_tree(&path, found)?;
        } else if metadata.is_file() {
            found.push(path);
        }
    }
    Ok(())
}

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

fn vendor_config(kd4: &Path) -> io::Result<Option<PathBuf>> {
    let path = kd4.join("codex-rs/.cargo/cargo-vendor.local.toml");
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// One file's bytes from a read during which nothing rewrote it. Another
/// session saving the file is a reason to wait, not to fail the build.
fn read_settled(path: &Path) -> io::Result<Vec<u8>> {
    for _ in 0..150 {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) => {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(e) => return Err(e),
        };
        let before = file.metadata()?;
        let mut bytes = Vec::with_capacity(before.len() as usize);
        file.read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        if bytes.len() as u64 == after.len() && before.modified()? == after.modified()? {
            return Ok(bytes);
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(io::Error::other(format!(
        "source stayed busy: {}",
        path.display()
    )))
}

/// How far a manifest-relative path climbs above the package root.
fn climb(path: &Path) -> usize {
    let (mut level, mut highest) = (0isize, 0isize);
    for part in path.components() {
        match part {
            Component::ParentDir => level -= 1,
            Component::Normal(_) => level += 1,
            _ => (),
        }
        highest = highest.max(-level);
    }
    highest as usize
}

/// Where a build input lands in a snapshot whose package root is `package`.
/// None for inputs Cargo keeps reading in place: KD4's Cargo settings and
/// absolute patch paths. Resolved here because `..` may not reach Windows.
fn snapshot_path(root: &Path, package: &Path, base: &Path, path: &Path) -> Option<PathBuf> {
    let mut place = package.to_path_buf();
    for part in path.strip_prefix(root).ok()?.components() {
        match part {
            Component::Normal(name) => place.push(name),
            Component::ParentDir => {
                place.pop();
            }
            Component::CurDir => (),
            _ => return None,
        }
    }
    place.starts_with(base).then_some(place)
}

/// Windows file names differ by case only in spelling.
fn file_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// Remove what an earlier snapshot holds and this one does not.
fn prune_snapshot(dir: &Path, keep: &BTreeSet<String>) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            prune_snapshot(&path, keep)?;
            let _ = fs::remove_dir(&path); // succeeds only once it is empty
        } else if !keep.contains(&file_key(&path)) {
            fs::remove_file(&path).or_else(|_| fs::remove_dir(&path))?;
        }
    }
    Ok(())
}

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct Inputs {
    /// Names every input by content.
    identity: String,
    /// Where Cargo runs: the package root, or its copy in a snapshot.
    package: PathBuf,
    /// Snapshot only: the inputs Cargo reads where they are, as hashed.
    in_place: Vec<(PathBuf, Vec<u8>)>,
}

impl Inputs {
    fn in_place_unchanged(&self) -> bool {
        self.in_place
            .iter()
            .all(|(path, bytes)| read_settled(path).is_ok_and(|now| now == *bytes))
    }

    /// Names the toolchain and Cargo settings, which every output depends on.
    fn settings(&self) -> io::Result<String> {
        let mut hash = checksum::Sha256::new()?;
        for (path, bytes) in &self.in_place {
            hash.update(path.as_os_str().as_encoded_bytes())?;
            hash.update(&[0])?;
            hash.update(&(bytes.len() as u64).to_le_bytes())?;
            hash.update(bytes)?;
        }
        Ok(hex(hash.finish()?))
    }
}

/// Name the build inputs by content. With `snapshot`, also bring that
/// directory to the hashed bytes of everything below the package root or a
/// relative patch path: Cargo then compiles exactly what the identity names,
/// whatever is edited in the meantime. A file that did not change is left
/// alone, so Cargo recompiles only what did.
fn identify(
    root: &Path,
    kd4: &Path,
    vendor: Option<&Path>,
    recipe: &str,
    extra: &[&str],
    snapshot: Option<&Path>,
) -> io::Result<Inputs> {
    let mut attempts = 0;
    loop {
        match identify_once(root, kd4, vendor, recipe, extra, snapshot) {
            // A listed file can be gone before it is read, as with another
            // session's temporary save file. List again.
            Err(e) if e.kind() == io::ErrorKind::NotFound && attempts < 5 => attempts += 1,
            other => return other,
        }
    }
}

fn identify_once(
    root: &Path,
    kd4: &Path,
    vendor: Option<&Path>,
    recipe: &str,
    extra: &[&str],
    snapshot: Option<&Path>,
) -> io::Result<Inputs> {
    let manifests = [
        root.join("Cargo.toml"),
        root.join("Cargo.lock"),
        kd4.join("codex-rs/rust-toolchain.toml"),
        kd4.join("scripts/build/cargo-config.toml"),
    ];
    let mut paths = manifests.to_vec();
    paths.extend(vendor.map(Path::to_path_buf));
    collect_sources(&root.join("backend/src"), &mut paths)?;
    collect_sources(&root.join("scripts/runtime"), &mut paths)?;
    paths.push(root.join("frontend/scripts/frontend_project.rs"));
    paths.push(root.join("mobile_capture/scripts/capture_status.rs"));
    // These paths are specified by KDR's own manifest. Registry packages
    // come from the checkout-local mirror when configured, or Cargo's offline cache.
    direct_source_metadata(&manifests[0])?;
    let manifest_bytes = read_settled(&manifests[0])?;
    let manifest = std::str::from_utf8(&manifest_bytes).map_err(io::Error::other)?;
    let mut patches = false;
    let mut above = climb(Path::new(NATIVE_BUILD_SOURCE));
    collect_sources(&root.join(NATIVE_BUILD_SOURCE), &mut paths)?;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            patches = line == "[patch.crates-io]";
        }
        if patches
            && let Some((_, end)) = line.split_once("path = \"")
            && let Some((path, _)) = end.split_once('"')
        {
            above = above.max(climb(Path::new(path)));
            collect_sources(&root.join(path), &mut paths)?;
        }
    }
    for path in extra {
        above = above.max(climb(Path::new(path)));
        collect_sources(&root.join(path), &mut paths)?;
    }
    paths.sort();
    paths.dedup();
    // Nest the package so that the manifest's `..` patch paths stay inside.
    let package = snapshot.map(|base| {
        let mut package = base.to_path_buf();
        package.extend(std::iter::repeat_n("kdr-package", above));
        package
    });
    let copies: Vec<Option<PathBuf>> = paths
        .iter()
        .map(|path| snapshot_path(root, package.as_deref()?, snapshot?, path))
        .collect();
    if let Some(base) = snapshot {
        // First, so that a file can take the place of a directory and back.
        prune_snapshot(base, &copies.iter().flatten().map(|p| file_key(p)).collect())?;
    }
    let mut hash = checksum::Sha256::new()?;
    // Earlier bootstraps could leave a partial final directory. Version the
    // generation namespace instead of adopting or deleting any such directory.
    hash.update(b"KDR native image v3\0")?;
    hash.update(recipe.as_bytes())?;
    let mut in_place = Vec::new();
    for (path, copy) in paths.into_iter().zip(copies) {
        if !manifests[2..].contains(&path) && vendor != Some(path.as_path()) {
            direct_source_metadata(&path)?;
        }
        let bytes = if path == manifests[0] {
            manifest_bytes.clone()
        } else {
            read_settled(&path)?
        };
        hash.update(path.as_os_str().as_encoded_bytes())?;
        hash.update(&[0])?;
        hash.update(&(bytes.len() as u64).to_le_bytes())?;
        hash.update(&bytes)?;
        match copy {
            // An unchanged file keeps its timestamp, which is how Cargo knows.
            Some(copy) if fs::read(&copy).is_ok_and(|old| old == bytes) => (),
            Some(copy) => {
                fs::create_dir_all(copy.parent().expect("a snapshot file has a parent"))?;
                fs::write(copy, &bytes)?;
            }
            None if snapshot.is_some() => in_place.push((path, bytes)),
            None => (),
        }
    }
    Ok(Inputs {
        identity: hex(hash.finish()?),
        package: package.unwrap_or_else(|| root.to_path_buf()),
        in_place,
    })
}

fn build_state(root: &Path) -> io::Result<PathBuf> {
    let owner = resources::canonical_main_root(root);
    let local = owner.join(".local");
    if owner != root && fs::canonicalize(root.join(".local"))? != fs::canonicalize(&local)? {
        return Err(io::Error::other(
            "KDR workspace does not link to the canonical local store",
        ));
    }
    // Use the physical owner, not the workspace junction, and keep rejecting
    // redirected owner storage. Retained executables and locks stay in place.
    fs::create_dir_all(&local)?;
    artifact_retention::validate_store(&local)?;
    let builds = local.join("builds");
    fs::create_dir_all(&builds)?;
    artifact_retention::validate_store(&builds)?;
    let state = builds.join("kdr-native");
    fs::create_dir_all(&state)?;
    artifact_retention::validate_store(&state)?;
    Ok(state)
}

fn maintain_generations(state: &Path, current: Option<&Path>) {
    if let Err(error) = artifact_retention::sweep(state, current) {
        eprintln!("KDR executable maintenance: {error}");
    }
}

fn maintain_targets(state: &Path) {
    if let Err(error) = artifact_retention::sweep_targets(state) {
        eprintln!("KDR Cargo target maintenance: {error}");
    }
}

/// Compiler inputs inherited by Cargo, after the native owner applies its
/// wrapper/linker policy. Do not hash caller argv or bridge/control variables.
fn cargo_recipe_env(cargo: &Command) -> BTreeMap<String, OsString> {
    fn relevant(name: &str) -> bool {
        matches!(
            name,
            "PATH" | "PATHEXT" | "LIB" | "LIBPATH" | "INCLUDE" | "LINK" | "_LINK_"
                | "CC" | "CXX" | "AR" | "CFLAGS" | "CXXFLAGS" | "CPPFLAGS"
                | "RUSTFLAGS" | "RUSTDOCFLAGS" | "CARGO" | "CARGO_HOME" | "CARGO_INCREMENTAL"
                | "CARGO_ENCODED_RUSTFLAGS" | "CARGO_ENCODED_RUSTDOCFLAGS"
                | "NODEFAULTCURRENTDIRECTORYINEXEPATH"
        ) || ["RUSTC", "RUSTDOC", "RUSTUP_", "CARGO_PROFILE_", "CARGO_TARGET_", "CARGO_BUILD_"]
            .iter()
            .any(|&prefix| name.starts_with(prefix))
            && !matches!(
                name,
                "CARGO_BUILD_TARGET" | "CARGO_BUILD_BUILD_DIR" | "CARGO_TARGET_DIR" | "CARGO_BUILD_JOBS"
            )
    }

    let mut inputs: BTreeMap<_, _> = env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.to_str()?.to_ascii_uppercase();
            relevant(&name).then_some((name, value))
        })
        .collect();
    for (name, value) in cargo.get_envs() {
        let Some(name) = name.to_str().map(str::to_ascii_uppercase) else {
            continue;
        };
        if relevant(&name) {
            match value {
                Some(value) => {
                    inputs.insert(name, value.to_owned());
                }
                None => {
                    inputs.remove(&name);
                }
            }
        }
    }
    inputs
}

fn hash_recipe_field(hash: &mut checksum::Sha256, value: &OsStr) -> io::Result<()> {
    let bytes = value.as_encoded_bytes();
    hash.update(&(bytes.len() as u64).to_le_bytes())?;
    hash.update(bytes)
}

/// Capture the Cargo configuration visible above the private snapshot and
/// in the Cargo home. The shared and explicit vendor config are source inputs.
fn cargo_recipe(state: &Path, cargo: &Command) -> io::Result<String> {
    let env = cargo_recipe_env(cargo);
    let home = match env.get("CARGO_HOME").filter(|value| !value.is_empty()) {
        Some(path) => {
            let path = Path::new(path);
            path.is_absolute().then(|| path.to_path_buf())
        }
        None => env::home_dir().map(|path| path.join(".cargo")),
    };
    let mut hash = checksum::Sha256::new()?;
    hash.update(&(env.len() as u64).to_le_bytes())?;
    for (key, value) in &env {
        hash_recipe_field(&mut hash, OsStr::new(key))?;
        hash_recipe_field(&mut hash, value)?;
    }
    for directory in state.ancestors().map(|path| path.join(".cargo")).chain(home) {
        for name in ["config", "config.toml"] {
            let path = directory.join(name);
            let bytes = match read_settled(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            hash_recipe_field(&mut hash, path.as_os_str())?;
            hash.update(&(bytes.len() as u64).to_le_bytes())?;
            hash.update(&bytes)?;
        }
    }
    Ok(hex(hash.finish()?))
}

fn cargo_for(root: &Path, kd4: &Path, vendor: Option<&Path>) -> io::Result<Command> {
    let mut cargo = Command::new("cargo.exe");
    cargo
        .current_dir(root)
        .arg(format!("+{}", environment::toolchain(kd4)?))
        .arg("--offline")
        .arg("--config")
        .arg(kd4.join("scripts/build/cargo-config.toml"));
    if let Some(vendor) = vendor {
        cargo.arg("--config").arg(vendor);
    }
    cargo.args(["build", "--locked", "--bin", "kdr-native"]);
    environment::compiler_env(&mut cargo);
    Ok(cargo)
}

/// Only for a target that no Cargo job is using.
fn release_target(target: &Path) {
    if let Err(error) = artifact_retention::finish_warm_target(target) {
        eprintln!("KDR Cargo target release ({}): {error}", target.display());
    }
}

fn cargo_in_target<T>(
    root: &Path,
    target: &Path,
    mut cargo: Command,
    use_output: impl FnOnce(u32) -> io::Result<T>,
) -> io::Result<T> {
    let outputs = target.join(OUTPUTS);
    // Cargo may create debug/ before building anything. Require the native
    // artifact from a completed compile before claiming warm admission.
    let cold = !fs::symlink_metadata(outputs.join("debug/kdr-native.exe")).is_ok_and(|metadata| {
        metadata.is_file() && metadata.len() != 0 && metadata.file_attributes() & 0x400 == 0
    });
    // The result locator corresponds to this invocation, not an inherited
    // target triple or build-dir elsewhere. Keep Cargo's host selection.
    cargo
        .arg("--target-dir")
        .arg(&outputs)
        .env("CARGO_BUILD_BUILD_DIR", &outputs)
        .env_remove("CARGO_BUILD_TARGET");
    let (result, settled) = resources::run_with_settlement(root, &mut cargo, cold, None);
    let code = match result {
        Ok(code) => code,
        Err(error) if settled => {
            if let Err(release) = artifact_retention::finish_warm_target(target) {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "{error}; could not release Cargo target {}: {release}",
                        target.display(),
                    ),
                ));
            }
            return Err(error);
        }
        Err(error) => {
            // The resource owner could not confirm settlement. Do not reuse
            // the target or claim that it is safe to delete.
            if let Err(mark) = artifact_retention::abandon_warm_target(target) {
                eprintln!("KDR Cargo target record ({}): {mark}", target.display());
            }
            return Err(io::Error::other(format!(
                "{error}; retained Cargo target {}",
                target.display(),
            )));
        }
    };
    let output = use_output(code);
    release_target(target);
    output
}

type Image = (PathBuf, artifact_retention::GenerationLease);

/// The published executable for these inputs, if there is one.
fn retained(
    state: &Path,
    kind: artifact_retention::Generation,
    identity: &str,
) -> io::Result<Option<Image>> {
    let dir = kind.directory(state, identity);
    let hit = dir.join("kdr-native.exe");
    let _generations = build_lock(&state.join("native-generation.lock"))?;
    match fs::symlink_metadata(&hit) {
        Ok(_) => {
            // Every other idle executable is superseded. Until this one
            // exists the previous one stays: `last_published` runs it while
            // the sources do not build.
            maintain_generations(state, Some(&dir));
            return Ok(Some((hit.clone(), artifact_retention::acquire(&hit)?)));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    // A Run generation interrupted during retirement may still have its
    // record. The retention owner reclaims only a recognized, idle generation.
    artifact_retention::release_generation(&dir)?;
    Ok(None)
}

fn binary(
    root: &Path,
    state: &Path,
    kind: artifact_retention::Generation,
) -> io::Result<Image> {
    let kd4 = environment::kd4_root(root);
    // A published executable needs no build, so it does not wait for one.
    let vendor = vendor_config(&kd4)?;
    let command = cargo_for(root, &kd4, vendor.as_deref())?;
    let recipe = cargo_recipe(state, &command)?;
    let inputs = identify(root, &kd4, vendor.as_deref(), &recipe, &[], None)?;
    if let Some(found) = retained(state, kind, &inputs.identity)? {
        return Ok(found);
    }
    let _lock = build_lock(&state.join("native-publish.lock"))?;
    maintain_targets(state);
    // KD4's toolchain and Cargo settings are the inputs Cargo reads where
    // they are. A build they changed under is built again, not published.
    for _ in 0..4 {
        if let Some(image) = build(root, state, kind, &kd4)? {
            return Ok(image);
        }
    }
    Err(io::Error::other(
        "KD4's Rust toolchain or Cargo settings changed during four builds in a row",
    ))
}

/// Outputs of another toolchain or other flags are never reused, so they
/// would only accumulate in a kept target.
fn fresh_outputs(target: &Path, inputs: &Inputs) -> io::Result<()> {
    let settings = inputs.settings()?;
    let key = target.join(OUTPUTS_KEY);
    if fs::read_to_string(&key).is_ok_and(|built| built == settings) {
        return Ok(());
    }
    match fs::remove_dir_all(target.join(OUTPUTS)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => fs::write(key, settings),
    }
}

/// The final directory is the commit point. Keep partial files inside the
/// private Cargo output, where readers and generation sweepers cannot see
/// them, including if this process is terminated before the rename.
fn publish_generation(
    kind: artifact_retention::Generation,
    dir: &Path,
    outputs: &Path,
    mut input: File,
) -> io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let staging = outputs.join(format!("publish-{}-{nanos}.tmp", std::process::id()));
    kind.create(&staging)?;
    let publish = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(staging.join("kdr-native.exe"))?;
        io::copy(&mut input, &mut file)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&staging, dir)
    })();
    if publish.is_err() {
        // This invocation just created and validated this private directory.
        let _ = fs::remove_dir_all(&staging);
    }
    publish
}

/// One build from a snapshot. None when the inputs Cargo reads in place
/// changed while it ran.
fn build(
    root: &Path,
    state: &Path,
    kind: artifact_retention::Generation,
    kd4: &Path,
) -> io::Result<Option<Image>> {
    // Cargo compiles a private copy taken now and the executable is published
    // under that copy's identity. An edit made while Cargo runs belongs to
    // the next build; it cannot fail or alter this one.
    let target = artifact_retention::prepare_warm_target(state, artifact_retention::Warm::Build)?;
    let prepared: io::Result<_> = (|| {
        let vendor = vendor_config(kd4)?;
        let snapshot = target.join(SNAPSHOT);
        let mut cargo = cargo_for(root, kd4, vendor.as_deref())?;
        let recipe = cargo_recipe(state, &cargo)?;
        let inputs = identify(root, kd4, vendor.as_deref(), &recipe, &[], Some(&snapshot))?;
        // Another caller may have published these inputs while this one
        // waited for the lock.
        let found = retained(state, kind, &inputs.identity)?;
        if found.is_none() {
            fresh_outputs(&target, &inputs)?;
        }
        cargo.current_dir(&inputs.package);
        Ok((inputs, found, cargo, recipe))
    })();
    let (inputs, cargo, recipe) = match prepared {
        Ok((inputs, None, cargo, recipe)) => (inputs, cargo, recipe),
        Ok((_, found, _, _)) => {
            release_target(&target);
            return Ok(found);
        }
        Err(error) => {
            release_target(&target);
            return Err(error);
        }
    };
    let dir = kind.directory(state, &inputs.identity);
    let hit = dir.join("kdr-native.exe");
    cargo_in_target(root, &target, cargo, |code| {
        if code != 0 {
            return Err(io::Error::other(BuildFailed(code)));
        }
        if !inputs.in_place_unchanged()
            || cargo_recipe(state, &cargo_for(root, kd4, vendor_config(kd4)?.as_deref())?)?
                != recipe
        {
            return Ok(None);
        }
        let _generations = build_lock(&state.join("native-generation.lock"))?;
        let outputs = target.join(OUTPUTS);
        let input = File::open(outputs.join("debug/kdr-native.exe"))?;
        publish_generation(kind, &dir, &outputs, input)?;
        maintain_generations(state, Some(&dir));
        let lease = artifact_retention::acquire(&hit)?;
        Ok(Some((hit, lease)))
    })
}

/// Cargo ran and the sources did not build.
#[derive(Debug)]
struct BuildFailed(u32);

impl std::fmt::Display for BuildFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "managed Rust build exited {}", self.0)
    }
}

impl std::error::Error for BuildFailed {}

/// The newest executable that did build, with its age. Sessions edit these
/// sources while other sessions run commands; a command must not fail on
/// someone else's unfinished edit.
fn last_published(state: &Path) -> io::Result<Option<(Image, Duration)>> {
    let _generations = build_lock(&state.join("native-generation.lock"))?;
    let mut images = Vec::new();
    for entry in fs::read_dir(state)? {
        let image = entry?.path().join("kdr-native.exe");
        if let Ok(written) = fs::metadata(&image).and_then(|info| info.modified()) {
            images.push((written, image));
        }
    }
    images.sort();
    while let Some((written, image)) = images.pop() {
        // Only an executable this store published has a valid record.
        if let Ok(lease) = artifact_retention::acquire(&image) {
            return Ok(Some(((image, lease), written.elapsed().unwrap_or_default())));
        }
    }
    Ok(None)
}

fn use_binary<T>(
    root: &Path,
    runs_command: bool,
    action: impl FnOnce(&Path) -> io::Result<T>,
) -> io::Result<T> {
    let state = build_state(root)?;
    let (image, lease) = match binary(root, &state, artifact_retention::Generation::Run) {
        Ok(image) => image,
        // A requested build reports its failure. A command runs anyway.
        Err(error)
            if runs_command
                && error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<BuildFailed>()) =>
        {
            let Some((image, age)) = last_published(&state)? else {
                return Err(error);
            };
            eprintln!(
                "KDR: {error}: the Rust sources do not build right now (errors above). \
                 Running the last executable that built, from {} min ago; it has none of \
                 the source changes made since. `kdr.cmd build` reports this failure \
                 until the sources build.",
                age.as_secs() / 60,
            );
            image
        }
        Err(error) => return Err(error),
    };
    let result = action(&image);
    // Keep the executable: the next command with the same inputs starts it
    // without compiling. A build for other inputs sweeps every idle
    // generation except its own, so no more than one idle executable remains.
    drop(lease);
    result
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
}

extern "system" fn wait_through_console_interrupt(kind: u32) -> i32 {
    // The attached command receives the same event. Keep the waiting owner
    // alive to observe its exit and release the image. Other close events keep
    // Windows' default handling, with recovery via the next safe sweep.
    i32::from(matches!(kind, 0 | 1))
}

fn dispatch(
    root: &Path,
    args: &[OsString],
    bridge_chunks: usize,
    caller_directory: Option<&Path>,
) -> io::Result<i32> {
    let [command, args @ ..] = args else {
        return Err(io::Error::other("missing native command"));
    };
    use_binary(root, true, |executable| {
        if unsafe { SetConsoleCtrlHandler(Some(wait_through_console_interrupt), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut child = Command::new(executable);
        child.arg(root).arg(command).args(args);
        if let Some(directory) = caller_directory {
            child.current_dir(directory);
        }
        if bridge_chunks != 0 {
            scrub_bridge(&mut child, bridge_chunks);
        }
        Ok(child.status()?.code().unwrap_or(1))
    })
}

const BRIDGE_COUNT: &str = "KDR_NATIVE_ARG_COUNT";
const BRIDGE_CWD: &str = "KDR_NATIVE_CWD";
const BRIDGE_CHUNK: usize = 4096;
const MAX_BRIDGE_WIDE: usize = 32767;

fn scrub_bridge(command: &mut Command, count: usize) {
    command.env_remove(BRIDGE_COUNT).env_remove(BRIDGE_CWD);
    for i in 0..count {
        command.env_remove(format!("KDR_NATIVE_ARG_{i}"));
    }
}

/// The Python bridge passes only a fixed command through cmd.exe. Decode
/// NUL-terminated Windows argv strings without shell evaluation.
fn bridged_args() -> io::Result<(Vec<OsString>, usize)> {
    let invalid = || io::Error::other("invalid KDR native bridge arguments");
    let count = env::var(BRIDGE_COUNT)
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .filter(|n| (1..=(MAX_BRIDGE_WIDE * 4).div_ceil(BRIDGE_CHUNK)).contains(n))
        .ok_or_else(invalid)?;
    let mut wide = Vec::new();
    for i in 0..count {
        let raw = env::var(format!("KDR_NATIVE_ARG_{i}")).map_err(|_| invalid())?;
        if raw.is_empty() || raw.len() > BRIDGE_CHUNK || raw.len() % 4 != 0 || !raw.is_ascii() {
            return Err(invalid());
        }
        for unit in (0..raw.len()).step_by(4) {
            let lo = u8::from_str_radix(&raw[unit..unit + 2], 16).map_err(|_| invalid())?;
            let hi = u8::from_str_radix(&raw[unit + 2..unit + 4], 16).map_err(|_| invalid())?;
            wide.push(u16::from_le_bytes([lo, hi]));
        }
    }
    if wide.len() > MAX_BRIDGE_WIDE || wide.pop() != Some(0) {
        return Err(invalid());
    }
    Ok((
        wide.split(|&w| w == 0).map(OsString::from_wide).collect(),
        count,
    ))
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
    let files: &[(&str, &[u8])] = &[
        (
            "artifact_retention.rs",
            include_bytes!("artifact_retention.rs"),
        ),
        ("bootstrap.rs", include_bytes!("bootstrap.rs")),
        ("environment.rs", include_bytes!("environment.rs")),
        ("private_home.rs", include_bytes!("private_home.rs")),
        ("resources.rs", include_bytes!("resources.rs")),
        ("scratch_path.rs", include_bytes!("scratch_path.rs")),
    ];
    files.iter().all(|(name, expected)| {
        fs::read(root.join(NATIVE_BUILD_SOURCE).join(name)).is_ok_and(|actual| actual == *expected)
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
            [root, option] if option == "--expired-cargo-lanes" => {
                artifact_retention::report_expired_cargo_lanes(
                    &std::path::absolute(Path::new(root))?,
                )?;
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
            [root, option, argv @ ..] if option == "--run" && !argv.is_empty() => {
                let root = std::path::absolute(Path::new(root))?;
                dispatch(&root, argv, 0, None)
            }
            [root, option] if option == "--run-env" => {
                let root = std::path::absolute(Path::new(root))?;
                let (arguments, chunks) = bridged_args()?;
                let directory = env::var_os(BRIDGE_CWD);
                let directory = directory.as_deref().map(Path::new);
                if directory.is_some_and(|path| !path.is_absolute()) {
                    return Err(io::Error::other(
                        "invalid KDR native bridge working directory",
                    ));
                }
                dispatch(&root, &arguments, chunks, directory)
            }
            [root, option] if option == "--build" => {
                let root = std::path::absolute(Path::new(root))?;
                use_binary(&root, false, |_| Ok(0))
            }
            [root] => {
                let root = std::path::absolute(Path::new(root))?;
                let state = build_state(&root)?;
                // A path returned to another process can be used long after
                // this process exits. Do not issue a managed Run generation.
                let (executable, _lease) =
                    binary(&root, &state, artifact_retention::Generation::Handoff)?;
                println!("{}", executable.display());
                Ok(0)
            }
            _ => Err(io::Error::other(
                "usage: kdr-bootstrap.exe KDR_ROOT [--build | --run COMMAND [ARGS...]]",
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
