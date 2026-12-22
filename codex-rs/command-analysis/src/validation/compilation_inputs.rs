//! Literal compilation launch inputs and Cargo selection identity.

use super::repository_runners;
use super::runners::read_current_justfile;

fn literal_program_name(program: &str) -> Option<&str> {
    let name = program.rsplit(['/', '\\']).next()?;
    Some(match name.rsplit_once('.') {
        Some((stem, extension)) if extension.eq_ignore_ascii_case("exe") => stem,
        _ => name,
    })
}

/// Literal launch lowering for named compiler operands. This is not a claim
/// that arbitrary project or transitive compiler inputs have been discovered.
fn literal_compilation_launch(
    command: &[String],
    depth: usize,
    context: &mut Vec<Vec<String>>,
) -> Option<Vec<String>> {
    if depth > 8 { return None; }
    let (program, args) = command.split_first()?;
    let binary = literal_program_name(program)?.to_ascii_lowercase();
    let child = match binary.as_str() {
        "pwsh" | "powershell" => codex_shell_command::powershell::extract_powershell_command(command)
            .and_then(|(_, script)| codex_shell_command::validation::standalone_powershell_argv(script))?,
        "sh" | "bash" => codex_shell_command::bash::extract_bash_command(command)
            .and_then(|(_, script)| codex_shell_command::validation::standalone_argv(script))?,
        name if codex_shell_command::validation::is_execution_wrapper(name) => {
            let codex_shell_command::validation::ExecutionWrapper::Child(index) =
                codex_shell_command::validation::decode_execution_wrapper(&binary, args) else { return None; };
            let wrapper = &args[..index];
            if binary == "rustup" {
                // The decoded prefix ends with the selected toolchain and an
                // optional separator. Rustup's display flags are not inputs.
                let toolchain = wrapper.last().filter(|arg| *arg != "--")
                    .or_else(|| wrapper.iter().rev().nth(1))?;
                context.push(vec![binary, toolchain.clone()]);
            } else if matches!(binary.as_str(), "env" | "command" | "exec")
                && !wrapper.is_empty()
                && !(wrapper.len() == 1 && wrapper[0] == "--")
            {
                context.push(std::iter::once(binary).chain(wrapper.iter().cloned()).collect());
            }
            args[index..].to_vec()
        }
        _ => return Some(command.to_vec()),
    };
    literal_compilation_launch(&child, depth + 1, context)
}

/// Extra input identity for a single statically decoded compiler launch.
/// This does not grant admission or authorize a retry of opaque shell text.
pub fn compilation_wrapper_context(command: &[String]) -> Vec<Vec<String>> {
    let mut context = Vec::new();
    if literal_compilation_launch(command, 0, &mut context).is_none() {
        context.clear();
    }
    context
}

pub(crate) fn is_typescript_launch(command: &[String]) -> bool {
    let Some(launch) = literal_compilation_launch(command, 0, &mut Vec::new()) else { return false; };
    let Some((program, args)) = launch.split_first() else { return false; };
    match literal_program_name(program).map(str::to_ascii_lowercase).as_deref() {
        Some("tsc" | "vue-tsc") => true,
        Some("node") => codex_shell_command::validation::node_typescript_args(args).is_some(),
        _ => false,
    }
}

pub fn explicit_compilation_inputs(selection: &str, launch_command: &[String]) -> Option<Vec<std::path::PathBuf>> {
    let commands = serde_json::from_str::<Vec<Vec<String>>>(selection).ok()?;
    let [command] = commands.as_slice() else { return None; };
    let (program, args) = command.split_first()?;
    let binary = literal_program_name(program)?;
    let actual = literal_compilation_launch(launch_command, 0, &mut Vec::new())?;
    let (actual_program, actual_args) = actual.split_first()?;
    if !literal_program_name(actual_program)?.eq_ignore_ascii_case(binary)
        || actual_args != args { return None; }
    // This only establishes named repair inputs. Retain the complete Node
    // invocation in the admission identity; it is not reusable success.
    let (binary, args) = if binary == "node"
        && let Some(tail) = codex_shell_command::validation::node_typescript_args(args)
    {
        ("tsc", tail)
    } else {
        (binary, args)
    };
    let paths = if binary == "node" {
        match args {
            [flag, path] if matches!(flag.as_str(), "--check" | "-c") => std::slice::from_ref(path),
            _ => return None,
        }
    } else if codex_shell_command::validation::is_python_launcher(&binary.to_ascii_lowercase()) {
        let (module, tail) = codex_shell_command::validation::python_module(args)?;
        if module != "py_compile" { return None; }
        tail
    } else if matches!(binary, "tsc" | "vue-tsc") {
        use codex_shell_command::validation::TypeScriptArgument;
        let mut files = Vec::new();
        for arg in codex_shell_command::validation::typescript_arguments(args) {
            match arg {
                TypeScriptArgument::Source(file) => {
                    let (_, extension) = file.rsplit_once('.')?;
                    if file.contains("://") || file.contains(['*', '?', '[', ']', '$', '`'])
                        || !matches!(extension.to_ascii_lowercase().as_str(),
                            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "vue")
                    {
                        return None;
                    }
                    files.push(std::path::PathBuf::from(file));
                }
                TypeScriptArgument::NoEmit(_) | TypeScriptArgument::CompilerOption => {}
                TypeScriptArgument::Project | TypeScriptArgument::NonCheck
                | TypeScriptArgument::Unknown => return None,
            }
        }
        return (!files.is_empty()).then_some(files);
    } else if matches!(binary, "javac" | "deno") {
        let args = if binary == "deno" {
            if args.first().is_none_or(|arg| arg != "check") { return None; }
            &args[1..]
        } else { args };
        let mut files = Vec::new();
        let mut index = 0;
        while let Some(arg) = args.get(index) {
            if matches!(arg.as_str(), "--noEmit" | "--strict" | "--skipLibCheck" | "--allowJs") {
            } else if binary == "javac" && matches!(arg.as_str(), "-d" | "-encoding" | "--release" | "-source" | "-target") {
                index += 1; args.get(index)?;
            } else if matches!(arg.as_str(), "-Werror" | "-nowarn" | "-parameters" | "-g") {
            } else if !arg.starts_with('-') && !arg.contains("://")
                && (if binary == "javac" { arg.ends_with(".java") } else {
                    [".ts", ".tsx", ".js", ".jsx", ".vue"].iter().any(|extension| arg.ends_with(extension))
                }) {
                files.push(std::path::PathBuf::from(arg));
            } else { return None; }
            index += 1;
        }
        return (!files.is_empty() && files.iter().all(|path|
            !path.to_string_lossy().contains(['*', '?', '[', ']', '$', '`']))).then_some(files);
    } else { return None; };
    if paths.is_empty() || paths.len() > 256 || paths.iter().any(|path|
        path.is_empty() || path.starts_with('-') || path.contains(['*', '?', '[', ']', '$', '`'])) {
        return None;
    }
    Some(paths.iter().map(std::path::PathBuf::from).collect())
}

pub fn compilation_cargo_cwd(command: &[String], cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    let command = literal_compilation_launch(command, 0, &mut Vec::new())?;
    let (program, args) = command.split_first()?;
    let binary = literal_program_name(program)?.to_ascii_lowercase();
    // A Cargo directory override changes both project identity and the meaning
    // of relative flags. This proof covers the launch cwd only; decline reuse
    // if the direct or managed invocation might override it.
    if args.iter().any(|argument| argument.starts_with("-C") || argument == "--directory"
        || argument.starts_with("--directory="))
    {
        return None;
    }
    if matches!(binary.as_str(), "cargo" | "cargo-real") { return Some(cwd.to_path_buf()); }
    let runners = repository_runners(cwd);
    let owner = runners.iter().find(|runner| runner.is_rust_build_status() && runner.matches(program, args))?;
    let root = &owner.path_context.as_ref()?.0;
    if binary == "just" {
        let source = read_current_justfile(&root.join("justfile"))?;
        let setting = source.lines().find_map(|line| line.strip_prefix("set working-directory := "))?;
        let directory = serde_json::from_str::<String>(setting).ok()?;
        Some(root.join(directory))
    } else if matches!(binary.as_str(), "python" | "python3" | "py") {
        // The authenticated run-lane owner guards Cargo children to this
        // checkout's Cargo workspace before starting the compiler.
        Some(root.join("codex-rs"))
    } else { None }
}

/// Distinct target/options inputs get their own first admission. Canonicalize
/// known option spellings and sets without losing Cargo precedence or rewriting
/// delegated arguments. Unknown option arity keeps the entire leaf literal.
pub fn compilation_source_selection(selection: &str) -> String {
    let Ok(mut commands) = serde_json::from_str::<Vec<Vec<String>>>(selection) else {
        return selection.to_owned();
    };
    for command in &mut commands {
        if command.first().is_some_and(|program| matches!(program.as_str(), "cargo" | "cargo-real"))
            && let Some(canonical) = canonical_cargo_source_selection(command)
        {
            *command = canonical;
        }
    }
    serde_json::to_string(&commands).unwrap_or_else(|_| selection.to_owned())
}

fn canonical_cargo_source_selection(command: &[String]) -> Option<Vec<String>> {
    let mut groups = Vec::<Vec<String>>::new();
    let mut features = std::collections::BTreeSet::new();
    // Rustup's leading +toolchain is a compilation input, not an opaque
    // option. Keep it exact without disabling normalization of Cargo flags.
    let toolchain = command.get(1).filter(|arg| arg.starts_with('+') && arg.len() > 1);
    let mut index = if toolchain.is_some() { 2 } else { 1 };
    while let Some(arg) = command.get(index) {
        if arg == "--" {
            break;
        }
        // Decode the same short option boundary as admission. Only the
        // prefix consists of switches: e.g. -qrpfoo selects a release check
        // of foo, while the r in -prfoo is part of the package name.
        if let Some(short) = arg.strip_prefix('-').filter(|s| !s.is_empty() && !s.starts_with('-')) {
            let rest = short.trim_start_matches(['v', 'q', 'r']);
            let switches = &short[..short.len() - rest.len()];
            if switches.contains('r') {
                groups.push(vec!["--release".to_owned()]);
            }
            if rest.is_empty() {
                index += 1;
                continue;
            }
            if !rest.starts_with(['m', 'p', 'F', 'j']) {
                return None;
            }
        }
        let (flag, inline) = codex_shell_command::validation::cargo_option(arg);
        let flag = match flag {
            "-p" => "--package",
            "-F" => "--features",
            "-j" => "--jobs",
            other => other,
        };
        index += 1;
        match flag {
            "--color" | "--message-format" | "--jobs" | "--target-dir" | "--package"
            | "--features" | "--manifest-path" | "--target" | "--profile" | "--config"
            | "--bin" | "--example" | "--test" | "--bench" => {
                let value = if let Some(value) = inline {
                    value
                } else {
                    let value = command.get(index)?.as_str();
                    if value == "--" {
                        return None;
                    }
                    index += 1;
                    value
                };
                match flag {
                    "--color" | "--message-format" | "--jobs" | "--target-dir" => {}
                    "--features" => features.extend(
                        value.split([',', ' ']).filter(|feature| !feature.is_empty()),
                    ),
                    _ => groups.push(vec![flag.to_owned(), value.to_owned()]),
                }
            }
            // Do not let a malformed value on a switch reserve the same
            // unchanged-input key as a valid command without that switch.
            "--quiet" | "--verbose" | "--keep-going" | "--future-incompat-report"
            | "--locked" | "--offline" | "--frozen" if inline.is_none() => {}
            "--timings" => {}
            "check" | "--release" | "--lib" | "--bins" | "--examples" | "--tests"
            | "--benches" | "--all-targets" | "--all-features" | "--no-default-features"
                if inline.is_none() =>
            {
                groups.push(vec![arg.clone()]);
            }
            _ => return None,
        }
    }
    if !features.is_empty() {
        groups.push(vec![
            "--features".to_owned(),
            features.into_iter().collect::<Vec<_>>().join(","),
        ]);
    }
    // Stable by flag: multiple --config values merge left to right; any
    // other repeated value option keeps its original order too. Package
    // selectors are a set, so their existing order-independent key is safe.
    groups.sort_by(|left, right| {
        left[0].cmp(&right[0]).then_with(|| {
            if left[0] == "--package" {
                left[1].cmp(&right[1])
            } else {
                std::cmp::Ordering::Equal
            }
        })
    });
    Some(
        std::iter::once(command[0].clone())
            .chain(toolchain.cloned())
            .chain(groups.into_iter().flatten())
            .chain(command[index..].iter().cloned())
            .collect(),
    )
}
