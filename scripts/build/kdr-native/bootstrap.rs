//! A dependency-free stage-zero executable. Rustc compiles it before Cargo
//! enters the shared Windows resource pool to build the KDR application.
mod case_tracker {
    include!(env!("KDR_CASE_TRACKER_SOURCE"));
}
mod artifact_retention;
mod environment;
mod private_home;
mod resources;
mod scratch_path;

use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt},
    path::{Component, Path, PathBuf},
    process::{Command, ExitCode},
    thread,
    time::Duration,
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

fn collect_sources(root: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing source {}", root.display()),
        ));
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() && !matches!(entry.file_name().to_str(), Some(".git" | "target")) {
            collect_sources(&entry.path(), found)?;
        } else if file_type.is_file() {
            found.push(entry.path());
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
    extra: &[&str],
    snapshot: Option<&Path>,
) -> io::Result<Inputs> {
    let mut attempts = 0;
    loop {
        match identify_once(root, kd4, vendor, extra, snapshot) {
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
    let manifest = fs::read_to_string(&manifests[0])?;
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
    let mut in_place = Vec::new();
    for (path, copy) in paths.into_iter().zip(copies) {
        let bytes = read_settled(&path)?;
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

fn cargo_for(root: &Path, kd4: &Path, vendor: Option<&Path>, args: &[&str]) -> io::Result<Command> {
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
    cargo.args(args);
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
    // Admission budgets a first build in an empty target as a cold one.
    let cold = !outputs.join("debug").is_dir();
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
            // An error includes unconfirmed job shutdown and receipt failures.
            // Do not reuse the target or claim that it is safe to delete.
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
    // This also recovers a managed publication interrupted before the image
    // became visible. Unrecognized or nonempty directories are never adopted.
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
    let live = identify(root, &kd4, vendor_config(&kd4)?.as_deref(), &[], None)?.identity;
    if let Some(found) = retained(state, kind, &live)? {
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
        let inputs = identify(root, kd4, vendor.as_deref(), &[], Some(&snapshot))?;
        // Another caller may have published these inputs while this one
        // waited for the lock.
        let found = retained(state, kind, &inputs.identity)?;
        if found.is_none() {
            fresh_outputs(&target, &inputs)?;
        }
        let cargo = cargo_for(
            &inputs.package,
            kd4,
            vendor.as_deref(),
            &["build", "--locked", "--bin", "kdr-native"],
        )?;
        Ok((inputs, found, cargo))
    })();
    let (inputs, cargo) = match prepared {
        Ok((inputs, None, cargo)) => (inputs, cargo),
        Ok((_, found, _)) => {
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
        if !inputs.in_place_unchanged() {
            return Ok(None);
        }
        let _generations = build_lock(&state.join("native-generation.lock"))?;
        let mut input = File::open(target.join(OUTPUTS).join("debug/kdr-native.exe"))?;
        kind.create(&dir)?;
        let staging = dir.join(format!("publish-{}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)?;
        let write = (|| {
            io::copy(&mut input, &mut file)?;
            file.flush()?;
            file.sync_all()
        })();
        drop(file);
        let publish = write.and_then(|()| fs::rename(&staging, &hit));
        if publish.is_err() {
            let _ = fs::remove_file(staging);
            let _ = artifact_retention::release_generation(&dir);
        }
        publish?;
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
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    if let Some(root) = args.first()
        && !bootstrap_is_current(Path::new(root))
    {
        return ExitCode::from(253);
    }
    let result = (|| -> io::Result<i32> {
        match &args[..] {
            [_, check] if check == "--bootstrap-current" => Ok(0),
            [_, option, action] if option == "--case-tracker" => {
                let action = action.to_str().ok_or_else(|| io::Error::other("invalid tracker action"))?;
                case_tracker::command(action).map_err(io::Error::other)?;
                Ok(0)
            }
            [root, option, action @ ..] if option == "--private-home" => {
                private_home::command(Path::new(root), action)?;
                Ok(0)
            }
            [root, option] if option == "--expired-cargo-lanes" => {
                artifact_retention::report_expired_cargo_lanes(
                    &std::path::absolute(Path::new(root))?,
                )?;
                Ok(0)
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
