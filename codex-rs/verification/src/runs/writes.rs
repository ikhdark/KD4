//! Owns which code files a command line can change, by the names in its text.

use codex_shell_command::git;
use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::LaunchContents;
use codex_shell_command::launch::Script;
use codex_shell_command::launch::ScriptCode;
use codex_shell_command::launch::only_formats;
use codex_shell_command::launch::program_name;
use codex_shell_command::launch::started_script;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::BufRead;
use std::io::BufReader;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use super::names::code_names;
use super::variables::Variables;
use super::variables::expression;
use super::variables::is_computed;
use crate::changes::can_run;

const MAX_NAMES: usize = 64;

/// What a compiler, a check, or a formatter does to the files that it is given is no edit.
fn leaves_code(command: &FoundCommand) -> bool {
    use CommandClass::*;
    let Some((program, args)) = command.argv.split_first() else { return true };
    matches!(command.class, Compilation | Build | Checks | Tests) || only_formats(program, args)
}

/// Whether it starts a file instead of code on the command line, which can write one.
fn starts_file(command: &FoundCommand) -> bool {
    let is_inline = matches!(started_script(command), Some(Script { code: ScriptCode::Inline(_), .. }));
    command.class == CommandClass::Run && !is_inline
}

/// The code files that a command line names and can change, whether or not they exist yet. The
/// value tells whether something runs after the last command that names the file.
pub fn named_code(contents: &LaunchContents, text: &str, cwd: &Path) -> BTreeMap<PathBuf, bool> {
    let commands = &contents.commands;
    let mut files = BTreeMap::new();
    let lower = text.to_ascii_lowercase();
    if commands.iter().all(leaves_code) && !lower.contains("io.file]::") {
        return files;
    }
    let environment = Default::default();
    let resolve = |word: &str, folder: &Path| {
        let variables = Variables { text, folder, home: None, environment: &environment, open: Default::default() };
        is_computed(word).then(|| variables.value(word)).flatten().unwrap_or_else(|| word.to_owned())
    };
    let mut folders = BTreeSet::from([cwd.to_path_buf()]);
    let mut literal = code_names(text);
    // Bound guesses from free text across the entire launch, not once per argument.
    let mut selected = BTreeSet::new();
    let mut previous = None;
    let mut has_writer = false;
    for (index, command) in commands.iter().enumerate() {
        let mut folder = command.place.base.as_deref().unwrap_or(cwd).to_path_buf();
        for step in &command.place.folders {
            folder.push(resolve(step, &folder));
        }
        folders.insert(folder.clone());
        for word in command.argv.iter().chain(&command.input) {
            for name in code_names(word) {
                literal.remove(name);
            }
        }
        let argv = command.argv.iter().map(|word| resolve(word, &folder)).collect::<Vec<_>>();
        let Some((program, args)) = argv.split_first() else { continue };
        let runs_after = commands[index..].iter().any(starts_file);
        let mut record = |path: PathBuf| {
            if can_run(&path) && let Ok(path) = std::path::absolute(path) {
                files.insert(path, runs_after);
            }
        };
        let binary = program_name(program);
        if binary == "git" {
            git_paths(args, &folder, text, previous.as_deref(), &mut record);
        } else if !leaves_code(command) {
            has_writer = true;
            let mut select = |name: &str| {
                if selected.len() < MAX_NAMES || selected.contains(name) {
                    selected.insert(name.to_owned());
                    record(folder.join(name));
                }
            };
            for word in argv.iter().chain(&command.input) {
                for name in code_names(word) {
                    select(name);
                }
                // The AST drops the quotes from a path with spaces.
                if word.contains(' ') && !word.contains(['\n', '\r']) && Path::new(word).extension().is_some()
                    && can_run(Path::new(word))
                {
                    select(word);
                }
            }
        }
        previous = match binary.as_str() {
            "get-content" | "gc" | "cat" | "type" => args.iter().find(|arg| !arg.starts_with('-')).map(|arg| folder.join(arg)),
            _ => None,
        };
    }
    // Redirections and inline scripts can name files outside the command words.
    if has_writer {
        for name in literal.into_iter().take(MAX_NAMES - selected.len()) {
            for folder in &folders {
                if let Ok(path) = std::path::absolute(folder.join(name)) {
                    files.entry(path).or_insert_with(|| commands.iter().any(starts_file));
                }
            }
        }
    }
    // A static method call is an expression, not a PowerShell command.
    for (at, _) in lower.match_indices("io.file]::") {
        let Some((method, args)) = text[at..].split_once('(') else { continue };
        let method = method.to_ascii_lowercase();
        if !method.starts_with("io.file]::write") && !method.starts_with("io.file]::append")
            && !matches!(method.as_str(), "io.file]::delete" | "io.file]::create")
        {
            continue;
        }
        let tail = &args[expression(args, &[]).len()..];
        let runs_after = commands.iter().any(|cmd| starts_file(cmd) && cmd.argv.first().is_some_and(|p| tail.contains(p)));
        for folder in &folders {
            let variables = Variables { text, folder, home: None, environment: &environment, open: Default::default() };
            if let Some(name) = variables.value(expression(args, &[',']))
                && let Ok(path) = std::path::absolute(folder.join(name))
                && can_run(&path)
            {
                files.insert(path, runs_after);
            }
        }
    }
    files
}

/// Merge, pull, branch switches and stash pop name no files and deliberately stay out.
fn git_paths(args: &[String], folder: &Path, text: &str, piped: Option<&Path>, record: &mut impl FnMut(PathBuf)) {
    let Some((at, action)) = git::subcommand(args, |_, _| true) else { return };
    let mut folder = folder.to_path_buf();
    let mut globals = args[..at].iter().map(String::as_str);
    while let Some(option) = globals.next() {
        match option {
            "-C" | "--work-tree" => folder.push(globals.next().unwrap_or_default()),
            "-c" | "--config-env" | "--exec-path" | "--git-dir" | "--namespace" | "--super-prefix" => {
                globals.next();
            }
            _ => {
                if let Some(path) = option.strip_prefix("-C").or_else(|| option.strip_prefix("--work-tree=")) {
                    folder.push(path);
                }
            }
        }
    }
    let args = &args[at + 1..];
    if action == "apply" {
        return apply_paths(args, &folder, text, piped, record);
    }
    if !matches!(action, "checkout" | "restore" | "mv" | "rm") {
        return;
    }
    let mut paths = Vec::new();
    let mut options = args.iter().map(String::as_str);
    while let Some(arg) = options.next() {
        match arg {
            "--" => {
                if action == "checkout" {
                    paths.clear();
                }
                paths.extend(options);
                break;
            }
            "--source" | "-s" if action == "restore" => { options.next(); }
            "-b" | "-B" | "--orphan" if action == "checkout" => return,
            _ if arg.starts_with('-') => {}
            _ => paths.push(arg),
        }
    }
    if action == "checkout" && !args.iter().any(|arg| arg == "--") {
        // A lone positional argument can just be the branch.
        if paths.len() < 2 {
            return;
        }
        paths.remove(0);
    }
    if action == "mv" && let Some(destination) = paths.pop() {
        let destination = folder.join(destination);
        if destination.is_dir() {
            for name in paths.iter().filter_map(|path| Path::new(path).file_name()) {
                record(destination.join(name));
            }
        } else {
            record(destination);
        }
    }
    for path in paths {
        record(folder.join(path));
    }
}

/// Patch inputs are relative to Git's working folder; their headers are relative to the checkout.
fn apply_paths(args: &[String], folder: &Path, text: &str, piped: Option<&Path>, record: &mut impl FnMut(PathBuf)) {
    let root = folder.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(folder);
    let mut strip = 1;
    let mut directory = "";
    let mut inputs = Vec::new();
    let mut options = args.iter().map(String::as_str);
    while let Some(arg) = options.next() {
        match arg {
            "--" => {
                inputs.extend(options);
                break;
            }
            "--cached" => return,
            "--check" | "--stat" | "--numstat" | "--summary" if !args.iter().any(|arg| arg == "--apply") => return,
            "-p" => strip = options.next().and_then(|n| n.parse().ok()).unwrap_or(strip),
            "--directory" => directory = options.next().unwrap_or_default(),
            "-C" | "--include" | "--exclude" | "--whitespace" | "--build-fake-ancestor" => { options.next(); }
            "-" => inputs.push(arg),
            _ if arg.starts_with("-p") => strip = arg[2..].parse().unwrap_or(strip),
            _ if arg.starts_with("--directory=") => directory = &arg["--directory=".len()..],
            _ if arg.starts_with('-') => {}
            _ => inputs.push(arg),
        }
    }
    let mut header = |name: &str| {
        let name = name.split('\t').next().unwrap_or_default();
        let decoded = name.strip_prefix('"').and_then(|s| s.strip_suffix('"')).and_then(unquote_path);
        let name = decoded.as_deref().unwrap_or(name);
        if name == "/dev/null" {
            return;
        }
        let path = Path::new(name).components().skip(strip).collect::<PathBuf>();
        let path = Path::new(directory).join(path);
        if path.components().all(|part| matches!(part, Component::Normal(_) | Component::CurDir)) {
            record(root.join(path));
        }
    };
    let mut line = |line: &str| {
        if let Some(path) = line.strip_prefix("--- ").or_else(|| line.strip_prefix("+++ ")) {
            header(path);
        } else if let Some(pair) = line.strip_prefix("diff --git ")
            && let Some(at) = pair.find(" b/").or_else(|| pair.find(" \"b/"))
        {
            header(&pair[..at]);
            header(&pair[at + 1..]);
        }
    };
    // A here-string can go to Git directly or through a patch file created by this very command.
    text.lines().for_each(&mut line);
    let stdin = inputs.is_empty() || inputs.contains(&"-");
    let files = inputs.into_iter().filter(|input| *input != "-").map(|input| folder.join(input));
    for path in files.chain(piped.filter(|_| stdin).map(Path::to_path_buf)) {
        if path.is_file() && let Ok(file) = std::fs::File::open(path) {
            for bytes in BufReader::new(file).split(b'\n').map_while(Result::ok) {
                if let Ok(header) = std::str::from_utf8(&bytes) {
                    line(header.trim_end_matches('\r'));
                }
            }
        }
    }
}

/// Git normally quotes the UTF-8 bytes of non-ASCII file names in octal.
fn unquote_path(mut name: &str) -> Option<String> {
    let mut bytes = Vec::new();
    while let Some((prefix, escaped)) = name.split_once('\\') {
        bytes.extend_from_slice(prefix.as_bytes());
        let (octal, rest) = escaped.split_at_checked(3)?;
        bytes.push(u8::from_str_radix(octal, 8).ok()?);
        name = rest;
    }
    bytes.extend_from_slice(name.as_bytes());
    String::from_utf8(bytes).ok()
}
