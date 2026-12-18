//! Resolve selected Cargo targets and their local inputs without granting admission.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use super::configuration::CONFIG_MAX_BYTES;
use super::configuration::CONFIG_MAX_FILES;
use super::configuration::ConfigInputs;
use super::configuration::ConfigReadBudget;
use super::configuration::ConfigWalk;
use super::configuration::cargo_home;
use super::configuration::cargo_manifest;
use super::configuration::config_directories;
use super::configuration::read_config_override;
use super::configuration::read_discovered_config;
use super::configuration::read_toml_with_limits;
use super::configuration::resolved;
use super::configuration::workspace_root;
use crate::command_syntax::program_name;

pub struct CargoCompilationSources {
    pub manifests: Vec<PathBuf>,
    pub roots: Vec<PathBuf>,
    /// Positive source evidence is usable, but the candidate set is incomplete.
    pub target_enumeration_errors: usize,
}

/// Targeted source ownership, using the same manifest/path resolver as Cargo
/// admission. Follow declared local dependencies, not every workspace file.
pub fn compilation_sources(
    selection: &str,
    cwd: &Path,
    environment: &HashMap<String, String>,
) -> Option<CargoCompilationSources> {
    use std::collections::VecDeque;
    let commands = serde_json::from_str::<Vec<Vec<String>>>(selection).ok()?;
    let [command] = commands.as_slice() else { return None; };
    let (program, args) = command.split_first()?;
    if !program_name(program).eq_ignore_ascii_case("cargo") { return None; }
    let mut cwd = cwd.to_path_buf();
    let mut manifest = None;
    let mut packages = Vec::new();
    let mut config_overrides = Vec::new();
    let mut targets = CargoTargetSelection::default();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--" {
            break;
        }
        let (key, inline) = arg.split_once('=').map_or((arg.as_str(), None), |(key, value)| (key, Some(value)));
        if matches!(key, "--manifest-path" | "-p" | "--package" | "-C" | "--config"
            | "--bin" | "--example" | "--test" | "--bench" | "-F" | "--features"
            | "--target" | "--target-dir" | "--profile" | "-j" | "--jobs" | "--color"
            | "--message-format" | "--exclude" | "-Z" | "--lockfile-path" | "--artifact-dir"
            | "--out-dir" | "--crate-type" | "--print" | "--registry")
        {
            let value = inline.or_else(|| { index += 1; args.get(index).map(String::as_str) })?;
            match key {
                "--manifest-path" => manifest = Some(value),
                "-C" => cwd = cwd.join(value),
                "--config" => config_overrides.push(value),
                "-p" | "--package" => packages.push(value),
                "--bin" => targets.bins.add(value)?,
                "--example" => targets.examples.add(value)?,
                "--test" => targets.tests.add(value)?,
                "--bench" => targets.benches.add(value)?,
                _ => {}
            }
        } else if let Some(value) = arg.strip_prefix("-p").filter(|value| !value.is_empty()) {
            packages.push(value);
        } else if let Some(value) = arg.strip_prefix("-C").filter(|value| !value.is_empty()) {
            cwd = cwd.join(value);
        } else {
            match key {
                "--lib" => targets.library = true,
                "--bins" => targets.bins.all = true,
                "--examples" => targets.examples.all = true,
                "--tests" => targets.tests.all = true,
                "--benches" => targets.benches.all = true,
                "--all-targets" => targets.all = true,
                _ => {}
            }
        }
        index += 1;
    }
    let direct_manifest = cargo_manifest(&cwd, manifest)?;
    let mut workspace_reads = ConfigReadBudget::default();
    let workspace = workspace_root(&cwd, Some(&direct_manifest), &mut |path| {
        read_toml_with_limits(path, &mut workspace_reads, CONFIG_MAX_FILES, CONFIG_MAX_BYTES)
    }).ok()?;
    let workspace_manifest = workspace.join("Cargo.toml");
    let mut graph_reads = ConfigReadBudget::default();
    let mut read_manifest = |path: &Path| {
        read_toml_with_limits(path, &mut graph_reads, 1024, 16 * 1024 * 1024).ok()
    };
    let workspace_doc = read_manifest(&workspace_manifest)?;
    let workspace_dependencies = workspace_doc.get("workspace").and_then(|value| value.get("dependencies"));
    let mut pending = VecDeque::new();
    let direct_doc = (direct_manifest != workspace_manifest)
        .then(|| read_manifest(&direct_manifest))
        .flatten();
    let direct = if direct_manifest == workspace_manifest { Some(&workspace_doc) } else { direct_doc.as_ref() };
    let mut entries_left = 16_384usize;
    let mut path_bytes_left = 16 * 1024 * 1024usize;
    let mut charge = |path: &Path| {
        entries_left = entries_left.checked_sub(1)?;
        path_bytes_left = path_bytes_left.checked_sub(path.as_os_str().len())?;
        Some(())
    };
    for &package in &packages {
        let name = package.split('@').next()?;
        let selected_manifest = if direct.and_then(package_name) == Some(name) {
            direct_manifest.clone()
        } else if package_name(&workspace_doc) == Some(name) {
            workspace_manifest.clone()
        } else {
            let workspace_table = workspace_doc.get("workspace")?;
            let members = workspace_paths(workspace_table, "members")?;
            let exclusions = workspace_paths(workspace_table, "exclude")?;
            let excluded = |manifest: &Path| {
                exclusions.iter().any(|path| manifest.starts_with(workspace.join(path)))
                    // Cargo's literal members take precedence over exclusions.
                    && !members.iter().any(|path| manifest.starts_with(workspace.join(path)))
            };
            // Preserve the shortcut for named workspace path dependencies, but
            // do not mistake a renamed or excluded dependency for this package.
            let shortcut = (|| {
                let path = workspace_dependencies?.get(name)?.get("path")?.as_str()?;
                Some(workspace.join(path).join("Cargo.toml"))
            })();
            let mut found = None;
            if let Some(path) = shortcut
                && !excluded(&path)
            {
                charge(&path)?;
                if read_manifest(&path).as_ref().and_then(package_name) == Some(name) {
                    found = Some(path);
                }
            }
            if found.is_none() {
                for &member in &members {
                    found = find_workspace_member(&workspace, member, &mut charge, &mut |manifest| {
                        !excluded(manifest)
                            && read_manifest(manifest).as_ref().and_then(package_name) == Some(name)
                    })?;
                    if found.is_some() { break; }
                }
            }
            found?
        };
        charge(&selected_manifest)?;
        pending.push_back((selected_manifest, true));
    }
    if packages.is_empty() { pending.push_back((direct_manifest, true)); }
    let mut manifests = BTreeSet::from([workspace_manifest, workspace.join("Cargo.lock")]);
    let mut roots = BTreeSet::new();
    let mut target_enumeration_errors = 0;
    let mut seen = BTreeSet::new();
    while let Some((manifest, selected)) = pending.pop_front() {
        let manifest = resolved(&manifest).ok()?;
        if !seen.insert(manifest.clone()) { continue; }
        let doc = read_manifest(&manifest)?;
        let directory = manifest.parent()?;
        manifests.insert(manifest.clone());
        let library = doc.get("lib").and_then(|value| value.get("path")).and_then(toml::Value::as_str)
            .map(|path| directory.join(path)).unwrap_or_else(|| directory.join("src/lib.rs"));
        if doc.get("lib").is_some() || doc.get("package").and_then(|value| value.get("autolib")).and_then(toml::Value::as_bool) != Some(false) {
            charge(&library)?;
            roots.insert(library);
        }
        if doc.get("package").and_then(|value| value.get("build")).and_then(toml::Value::as_bool) != Some(false) {
            let build = doc.get("package").and_then(|value| value.get("build")).and_then(toml::Value::as_str)
                .map(|path| directory.join(path)).unwrap_or_else(|| directory.join("build.rs"));
            charge(&build)?;
            roots.insert(build);
        }
        if selected {
            collect_target_roots(&doc, &workspace_doc, directory, &targets, &mut charge,
                &mut roots, &mut target_enumeration_errors)?;
        }
        let mut tables = vec![&doc];
        if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) { tables.extend(targets.values()); }
        for table in tables {
            for kind in ["dependencies", "build-dependencies", "dev-dependencies"] {
                if kind == "dev-dependencies" && (!selected || !targets.uses_dev_dependencies()) { continue; }
                let Some(dependencies) = table.get(kind).and_then(toml::Value::as_table) else { continue; };
                for (name, dependency) in dependencies {
                    let inherited = dependency.get("workspace").and_then(toml::Value::as_bool) == Some(true);
                    let value = if inherited { workspace_dependencies.and_then(|deps| deps.get(name))? } else { dependency };
                    if let Some(path) = value.get("path").and_then(toml::Value::as_str) {
                        let path = (if inherited { &workspace } else { directory }).join(path).join("Cargo.toml");
                        charge(&path)?;
                        pending.push_back((path, false));
                    }
                }
            }
        }
    }
    let mut config_reads = ConfigReadBudget {
        inputs: Some(ConfigInputs::default()),
        ..Default::default()
    };
    // Traverse the same configuration layer/file selection as admission, but
    // retain positive path observations if a config needs repair.
    let home = cargo_home(&cwd, environment);
    let mut walk = ConfigWalk::default();
    for directory in config_directories(&cwd, home.as_deref()) {
        let _ = read_discovered_config(&directory, &mut config_reads, &mut walk);
    }
    for value in config_overrides {
        let _ = read_config_override(value, &cwd, &mut config_reads, &mut walk);
    }
    let config_inputs = config_reads.inputs?;
    if config_inputs.exhausted { return None; }
    for config in config_inputs.paths {
        charge(&config)?;
        manifests.insert(config);
    }
    for directory in cwd.ancestors() {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let toolchain = directory.join(name);
            charge(&toolchain)?;
            manifests.insert(toolchain);
        }
    }
    Some(CargoCompilationSources {
        manifests: manifests.into_iter().collect(),
        roots: roots.into_iter().collect(),
        target_enumeration_errors,
    })
}

fn package_name(doc: &toml::Value) -> Option<&str> {
    doc.get("package")?.get("name")?.as_str()
}

fn workspace_paths<'a>(workspace: &'a toml::Value, key: &str) -> Option<Vec<&'a str>> {
    match workspace.get(key) {
        Some(paths) => paths.as_array()?.iter().map(toml::Value::as_str).collect(),
        None => Some(Vec::new()),
    }
}

enum MemberComponent<'a> {
    Literal(&'a std::ffi::OsStr),
    Pattern(glob::Pattern),
    Recursive,
}

fn find_workspace_member(
    workspace: &Path,
    member: &str,
    charge: &mut impl FnMut(&Path) -> Option<()>,
    matches: &mut impl FnMut(&Path) -> bool,
) -> Option<Option<PathBuf>> {
    if !member.contains(['*', '?', '[']) {
        let manifest = workspace.join(member).join("Cargo.toml");
        charge(&manifest)?;
        return Some(matches(&manifest).then_some(manifest));
    }
    // Validate the complete expression, including placement of recursive **.
    glob::Pattern::new(member).ok()?;
    let components = Path::new(member).components().map(|component| {
        let value = component.as_os_str();
        let text = value.to_str()?;
        Some(match text {
            "**" => MemberComponent::Recursive,
            text if text.contains(['*', '?', '[']) => MemberComponent::Pattern(glob::Pattern::new(text).ok()?),
            _ => MemberComponent::Literal(value),
        })
    }).collect::<Option<Vec<_>>>()?;
    // glob::glob buffers/sorts directory entries before yielding a match.
    // Charge entries as they are read (even if they do not match), and stop
    // as soon as the package is found rather than materializing the glob.
    walk_member_glob(workspace, &components, 0, charge, matches)
}

fn walk_member_glob(
    directory: &Path,
    components: &[MemberComponent<'_>],
    depth: usize,
    charge: &mut impl FnMut(&Path) -> Option<()>,
    matches: &mut impl FnMut(&Path) -> bool,
) -> Option<Option<PathBuf>> {
    if depth >= 128 { return None; }
    let Some((component, rest)) = components.split_first() else {
        let manifest = directory.join("Cargo.toml");
        charge(&manifest)?;
        return Some(matches(&manifest).then_some(manifest));
    };
    if let MemberComponent::Literal(part) = component {
        let directory = directory.join(part);
        charge(&directory)?;
        return walk_member_glob(&directory, rest, depth + 1, charge, matches);
    }
    if matches!(component, MemberComponent::Recursive)
        && let Some(found) = walk_member_glob(directory, rest, depth + 1, charge, matches)?
    {
        return Some(Some(found));
    }
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Some(None),
        Err(_) => return None,
    };
    for entry in entries {
        let entry = entry.ok()?;
        let path = entry.path();
        charge(&path)?;
        if let MemberComponent::Pattern(pattern) = component
            && !pattern.matches_path(Path::new(&entry.file_name()))
        {
            continue;
        }
        if !path.is_dir() { continue; }
        let next = if matches!(component, MemberComponent::Recursive) { components } else { rest };
        if let Some(found) = walk_member_glob(&path, next, depth + 1, charge, matches)? {
            return Some(Some(found));
        }
    }
    Some(None)
}

#[derive(Default)]
struct CargoTargetSelection<'a> {
    all: bool,
    library: bool,
    bins: CargoTargetRequest<'a>,
    examples: CargoTargetRequest<'a>,
    tests: CargoTargetRequest<'a>,
    benches: CargoTargetRequest<'a>,
}

impl CargoTargetSelection<'_> {
    fn uses_dev_dependencies(&self) -> bool {
        self.all || self.examples.requested() || self.tests.requested() || self.benches.requested()
    }

    fn all_binaries(&self) -> bool {
        // The plural test/bench selectors also select bin harnesses, and
        // integration tests/benches can use Cargo-built binaries via
        // CARGO_BIN_EXE_<name>.
        self.all || self.bins.all || self.tests.requested() || self.benches.requested()
            || !(self.library || self.bins.requested() || self.examples.requested())
    }
}

#[derive(Default)]
struct CargoTargetRequest<'a> {
    all: bool,
    names: BTreeSet<&'a str>,
    patterns: Vec<glob::Pattern>,
}

impl<'a> CargoTargetRequest<'a> {
    fn add(&mut self, value: &'a str) -> Option<()> {
        if value.contains(['*', '?', '[']) {
            self.patterns.push(glob::Pattern::new(value).ok()?);
        } else {
            self.names.insert(value);
        }
        Some(())
    }

    fn requested(&self) -> bool {
        self.all || !self.names.is_empty() || !self.patterns.is_empty()
    }

    fn matches(&self, name: &str) -> bool {
        self.names.contains(name) || self.patterns.iter().any(|pattern| pattern.matches(name))
    }
}

fn collect_target_roots(
    doc: &toml::Value,
    workspace_doc: &toml::Value,
    directory: &Path,
    selection: &CargoTargetSelection<'_>,
    charge: &mut dyn FnMut(&Path) -> Option<()>,
    roots: &mut BTreeSet<PathBuf>,
    errors: &mut usize,
) -> Option<()> {
    let Some(package) = doc.get("package") else { return Some(()); };
    let name = package_name(doc)?;
    let edition = package.get("edition");
    let inherited_edition = workspace_doc.get("workspace")
        .and_then(|workspace| workspace.get("package"))
        .and_then(|package| package.get("edition"))
        .and_then(toml::Value::as_str);
    let legacy = edition.and_then(toml::Value::as_str)
        .or_else(|| edition.filter(|value| value.get("workspace").and_then(toml::Value::as_bool) == Some(true)).and(inherited_edition))
        .unwrap_or("2015") == "2015";
    let mut add_root = |path: PathBuf, charge: &mut dyn FnMut(&Path) -> Option<()>| {
        if !roots.contains(&path) {
            charge(&path)?;
            roots.insert(path);
        }
        Some(())
    };
    for (kind, folder, auto_key, request, all) in [
        ("bin", "src/bin", "autobins", &selection.bins, selection.all_binaries()),
        ("example", "examples", "autoexamples", &selection.examples, selection.all || selection.examples.all),
        ("test", "tests", "autotests", &selection.tests, selection.all || selection.tests.all),
        ("bench", "benches", "autobenches", &selection.benches, selection.all || selection.benches.all),
    ] {
        if !all && !request.requested() { continue; }
        let declared = doc.get(kind).and_then(toml::Value::as_array);
        let autodiscover = package.get(auto_key).and_then(toml::Value::as_bool)
            .unwrap_or(!(legacy && declared.is_some()));
        let folder = Path::new(folder);
        let bin = kind == "bin";
        let selected = |name: &str| all || request.matches(name);
        let candidates = |target: &str| {
            let mut paths = vec![folder.join(format!("{target}.rs")), folder.join(target).join("main.rs")];
            if bin && target == name { paths.push(PathBuf::from("src/main.rs")); }
            paths
        };
        let valid_inferred_name = |target: &str| {
            let mut components = Path::new(target).components();
            !target.starts_with('.')
                && matches!(components.next(), Some(Component::Normal(name)) if name == std::ffi::OsStr::new(target))
                && components.next().is_none()
        };
        let mut declared_names = BTreeSet::new();
        let mut declared_paths = BTreeSet::new();
        for target in declared.into_iter().flatten() {
            let target_name = target.get("name").and_then(toml::Value::as_str);
            if let Some(target_name) = target_name { declared_names.insert(target_name); }
            if let Some(path) = target.get("path").and_then(toml::Value::as_str) {
                let path = Path::new(path);
                declared_paths.insert(path);
                if target_name.map_or(all, selected) {
                    add_root(directory.join(path), charge)?;
                }
            } else if let Some(target) = target_name.filter(|target| selected(target) && valid_inferred_name(target)) {
                let paths = candidates(target);
                if legacy && paths.iter().filter(|path| directory.join(path).is_file()).count() != 1 {
                    for path in match kind {
                        "bin" => vec![PathBuf::from("src").join(format!("{target}.rs")), PathBuf::from("src/main.rs"), folder.join("main.rs")],
                        "bench" if target == "bench" => vec![PathBuf::from("src/bench.rs")],
                        _ => Vec::new(),
                    } {
                        if directory.join(&path).is_file() { add_root(directory.join(path), charge)?; }
                    }
                }
                for path in paths { add_root(directory.join(path), charge)?; }
            }
        }
        if !autodiscover { continue; }
        let mut add_inferred = |target: &str, path: PathBuf, charge: &mut dyn FnMut(&Path) -> Option<()>| {
            if !declared_names.contains(target) && !declared_paths.contains(path.as_path()) {
                add_root(directory.join(path), charge)?;
            }
            Some(())
        };
        if bin && selected(name) {
            add_inferred(name, PathBuf::from("src/main.rs"), charge)?;
        }
        // Exact ordinary names have at most two conventional locations. No
        // directory scan is needed; keep missing paths for target repairs.
        if !all && request.patterns.is_empty() {
            for &target in &request.names {
                if !valid_inferred_name(target) || declared_names.contains(target) { continue; }
                for path in candidates(target) { add_inferred(target, path, charge)?; }
            }
            continue;
        }
        let absolute_folder = directory.join(folder);
        match std::fs::read_dir(&absolute_folder) {
            Ok(entries) => for entry in entries {
                let path = match entry {
                    Ok(entry) => entry.path(),
                    Err(_) => {
                        charge(&absolute_folder)?;
                        *errors += 1;
                        continue;
                    }
                };
                charge(&path)?;
                let Some(leaf) = path.file_name().and_then(|leaf| leaf.to_str()) else { continue; };
                if leaf.starts_with('.') { continue; }
                if path.is_dir() {
                    let relative = folder.join(leaf).join("main.rs");
                    if selected(leaf) && directory.join(&relative).is_file() {
                        add_inferred(leaf, relative, charge)?;
                    }
                } else if let Some(stem) = leaf.strip_suffix(".rs").filter(|stem| selected(stem)) {
                    add_inferred(stem, folder.join(leaf), charge)?;
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                charge(&absolute_folder)?;
                *errors += 1;
            }
        }
    }
    Some(())
}
