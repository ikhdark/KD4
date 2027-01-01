//! Owns which code of a project one started program runs, by its image, its arguments and its folder.

use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::Place;
use codex_shell_command::launch::Script;
use codex_shell_command::launch::ScriptLanguage;
use codex_shell_command::launch::Starter;
use codex_shell_command::launch::app_server;
use codex_shell_command::launch::cargo_subcommand_index;
use codex_shell_command::launch::follows_changes;
use codex_shell_command::launch::is_browser;
use codex_shell_command::launch::is_built;
use codex_shell_command::launch::is_launcher;
use codex_shell_command::launch::is_network_client;
use codex_shell_command::launch::is_process_wrapper;
use codex_shell_command::launch::is_shell_script;
use codex_shell_command::launch::only_formats;
use codex_shell_command::launch::powershell_start;
use codex_shell_command::launch::program_name;
use codex_shell_command::launch::served_script;
use codex_shell_command::launch::started_script;
use codex_shell_command::launch::started_tool;
use codex_shell_command::launch::starter;
use codex_shell_command::launch::tool_class;
use codex_utils_pty::ProcessDetails;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use super::build::Build;
use super::copies::copies;
use super::launch::Code;
use super::launch::Ends;
use super::launch::Files;
use super::launch::Launch;
use super::launch::Run;
use super::launch::Surroundings;
use super::names;
use super::names::Words;
use super::names::file_key;
use super::names::keys;
use super::packages::built_parts;
use super::packages::is_installed;
use super::program::Program;
use super::script::Loaded;
use super::served::deployed;
use super::served::project;
use super::shell;
use super::starts::existing;
use super::starts::interpreted;
use super::starts::is_own_script;
use super::starts::names_own_path;
use super::starts::program_file;
use super::visit::Visit;
use super::visit::Visitor;

const MAX_TEXT_CHARS: usize = 120;
/// They build the project of their folder and start it.
const BUILD_AND_RUN: &[&str] =
    &["dart", "dotnet", "flutter", "go", "gradle", "gradlew", "mvn", "mvnw", "sbt", "swift", "zig"];
/// The program that Cargo makes of a `build.rs`. What it builds lists that file among its sources.
const BUILD_SCRIPTS: &[&str] = &["build-script-", "build_script_"];

struct Reader<'a> {
    around: &'a Surroundings,
    folder: &'a Path,
    launch: Launch,
    /// The folders that hold what it runs.
    places: BTreeSet<PathBuf>,
}

/// Reads manifests, scripts and file times, so call it on a blocking thread.
pub(super) fn read(details: &ProcessDetails, parent: Option<&Launch>, around: &Surroundings) -> Launch {
    let image = details.image.to_string_lossy();
    let args = details.argv.get(1..).unwrap_or_default();
    let (tool, args) = started_tool(&image, args).unwrap_or_else(|| (image.clone().into_owned(), args));
    let class = tool_class(&tool, args);
    // Windows starts some of its own beside every console.
    if class.is_none() && is_part_of_windows(&details.image) {
        return Launch { checks: parent.is_some_and(|parent| parent.checks), ..Launch::default() };
    }
    let argv = std::iter::once(tool).chain(args.iter().cloned()).collect();
    let input = parent.and_then(|parent| parent.shell.as_ref()?.piped_into(&image));
    let class = class.unwrap_or(CommandClass::Run);
    let command = FoundCommand { argv, class, place: Place::default(), decides_exit: true, input };
    let mut reader = Reader { around, folder: &details.folder, launch: Launch::default(), places: BTreeSet::new() };
    reader.launch.checks = parent.is_some_and(|parent| parent.checks);
    reader.command(&command);
    if !reader.launch.runs.is_empty() {
        reader.launch.copies = copies(&around.edited, reader.places.iter().map(PathBuf::as_path));
    }
    reader.launch
}

impl Reader<'_> {
    fn command(&mut self, command: &FoundCommand) {
        let Some((tool, args)) = command.argv.split_first() else { return };
        self.launch.only_formats = only_formats(tool, args);
        if self.launch.checks {
            return;
        }
        if starter(tool) == Some(Starter::Shell) {
            return self.shell(command, tool, args);
        }
        // A task name is not the class of its children. Read the programs the runner started.
        if is_process_wrapper(tool) {
            return;
        }
        if matches!(program_name(tool).as_str(), "cargo" | "cargo-real")
            && matches!(cargo_subcommand_index(args), Ok(Some(at)) if args[at] == "install")
            && args.iter().any(|arg| arg == "--path" || arg.starts_with("--path="))
        {
            self.launch.build = Some(Build::by(command, self.folder, self.packages(command)));
            self.launch.checks = true;
            return;
        }
        if is_browser(tool) {
            return self.launch.visits.extend(Visit::by_browser(args, self.folder));
        }
        match command.class {
            CommandClass::Utility if is_network_client(tool) => {
                self.launch.visits.push(Visit::read(Visitor::Client, &args.join(" "), self.folder));
            }
            CommandClass::Utility | CommandClass::Tooling => {}
            CommandClass::Run => self.run(command, tool, args),
            CommandClass::Tests if is_own_script(command, self.folder) => self.run(command, tool, args),
            CommandClass::Build => {
                self.launch.build = Some(Build::by(command, self.folder, self.packages(command)));
                self.launch.checks = true;
            }
            CommandClass::Compilation | CommandClass::Checks | CommandClass::Tests => {
                self.launch.part = Build::of_part(command, self.folder);
                self.launch.checks = true;
            }
        }
    }

    fn packages(&self, command: &FoundCommand) -> Option<super::build::Packages> {
        (self.around.packages)(command, self.folder, &self.around.environment)
    }

    fn push(&mut self, command: &FoundCommand, code: Code) {
        self.places.insert(self.folder.to_path_buf());
        self.places.extend(command.argv.iter().skip(1).map(|word| self.folder.join(word)).filter(|path| path.is_dir()));
        if let Code::Program(program) = &code {
            // The project of a program lies around its build folder.
            let around = program.path.ancestors().skip(1).find(|folder| !is_built(&folder.join("file").to_string_lossy()));
            self.places.extend(around.map(Path::to_path_buf));
        }
        let text = text(&command.argv, self.folder);
        self.launch.runs.push(Run { text, place: file_key(self.folder), code, ends: Ends::AsProgram });
    }

    fn shell(&mut self, command: &FoundCommand, tool: &str, args: &[String]) {
        let is_powershell = matches!(program_name(tool).as_str(), "powershell" | "pwsh");
        if is_powershell {
            if let Some(start) = powershell_start(args) {
                shell::read(start, self.folder, self.around, &mut self.launch);
            }
            return;
        }
        // The path stands alone or among the words of a line.
        let mut words = args.iter().flat_map(|arg| std::iter::once(arg.as_str()).chain(arg.split(' ')));
        let is_script = |word: &&str| is_shell_script(word.trim_matches('"'));
        let script = words.find(is_script).and_then(|word| existing(self.folder, word.trim_matches('"')));
        if let Some(file) = script.filter(|file| !is_installed(file)) {
            let loaded = Loaded::by_names(file);
            let files = Files { entry: loaded.entry.as_deref().map(file_key), files: keys(&loaded.files), ..Files::default() };
            self.push(command, Code::Files(files));
        }
    }

    fn run(&mut self, command: &FoundCommand, tool: &str, args: &[String]) {
        let name = program_name(tool);
        self.launch.follows_changes = follows_changes(tool, args);
        if let Some(code) = deployed(&name, args, self.folder) {
            return self.push(command, code);
        }
        if let Some(script) = served_script(&name, args) {
            let loaded = Loaded::by(script, self.folder);
            if !loaded.files.is_empty() {
                return self.files(command, &loaded, true);
            }
        }
        if let Some(server) = app_server(tool, args) {
            return self.push(command, Code::Project(project(server, &name, args, self.folder)));
        }
        if is_launcher(tool) && !BUILD_AND_RUN.contains(&name.as_str()) && !name.starts_with("cargo") {
            return;
        }
        if let Some(file) = program_file(tool, &name, args, self.folder) {
            if BUILD_SCRIPTS.iter().any(|start| name.starts_with(start)) {
                return;
            }
            if is_installed(&file) {
                return self.installed(command, args);
            }
            return self.push(command, Code::Program(Program::at(file)));
        }
        if let Some(script) = started_script(command) {
            return self.script(command, script);
        }
        // Without its text, code from the standard input is code on the command line.
        let command = &FoundCommand { input: None, ..command.clone() };
        if let Some(script) = started_script(command) {
            return self.script(command, script);
        }
        if starter(tool) == Some(Starter::Interpreter) {
            return self.push(command, interpreted(args, self.folder).unwrap_or(Code::Unknown));
        }
        if name.starts_with("cargo") {
            let is_run = matches!(cargo_subcommand_index(args), Ok(Some(at)) if matches!(args[at].as_str(), "run" | "r"));
            self.launch.build = is_run.then(|| Build::by(command, self.folder, self.packages(command)));
            return;
        }
        if BUILD_AND_RUN.contains(&name.as_str()) {
            let build = Build::by(command, self.folder, None);
            let is_built_now = !args.iter().any(|arg| arg == "--no-build");
            self.launch.build = is_built_now.then(|| build.clone());
            return self.push(command, Code::Built { build, is_built_now });
        }
        self.push(command, Code::Unknown);
    }

    /// An installed tool can have used the project only through what it was given of it.
    fn installed(&mut self, command: &FoundCommand, args: &[String]) {
        let is_given_some = args.iter().any(|arg| names_own_path(arg, self.folder));
        self.push(command, if is_given_some { Code::Unknown } else { Code::Installed });
    }

    fn script(&mut self, command: &FoundCommand, script: Script<'_>) {
        let language = script.language;
        let loaded = Loaded::by(script, self.folder);
        if loaded.entry.as_deref().is_some_and(is_installed) {
            return self.installed(command, &command.argv[1..]);
        }
        let text = format!("{}\n{}", command.argv[1..].join(" "), loaded.text);
        // This package parses pages and runs their code only on demand.
        let runs_pages = loaded.browser && (!text.contains("jsdom") || text.contains("runScripts"));
        if runs_pages || loaded.requests {
            let by = if runs_pages { Visitor::Browser } else { Visitor::Client };
            self.launch.visits.push(Visit::read(by, &text, self.folder));
        }
        if loaded.tool == Some(CommandClass::Build) || loaded.is_named_like_a_build() {
            self.launch.build = Some(Build::by_script(self.folder));
        }
        if loaded.tool.is_some_and(CommandClass::is_check) {
            self.launch.visits.clear();
            self.launch.checks = true;
            return;
        }
        self.files(command, &loaded, loaded.serves);
        // What a linter, compiler or bundler is given, it only reads. A browser runs what it is given.
        // A browser's pages are attributed after the response, never by a filename in the client source.
        if loaded.loads_unnamed && !runs_pages && loaded.tool.is_none() && !loaded.is_only_loaded {
            let endings = language_endings(language);
            let own = loaded.entry.as_deref().and_then(Path::parent).unwrap_or(self.folder);
            let given = command.argv[1..].iter().map(|arg| self.folder.join(arg)).filter(|path| path.is_dir());
            let folders = [self.folder.to_path_buf(), own.to_path_buf()].into_iter().chain(given).collect::<Vec<_>>();
            let named = names::files(&text, &folders).into_iter();
            let files = named.flat_map(|file| Loaded::from_file(file).files).filter(|file| names::has_ending(file, endings));
            let files = files.map(|file| file_key(&file)).collect();
            self.push(command, Code::Open { files, words: Words::of(&text), endings });
        }
    }

    fn files(&mut self, command: &FoundCommand, loaded: &Loaded, serves: bool) {
        let only_entry = loaded.is_only_loaded || loaded.tool == Some(CommandClass::Tests);
        let entry = loaded.entry.as_deref().map(file_key);
        let mut files = if only_entry { entry.iter().cloned().collect() } else { keys(&loaded.files) };
        // Its functions exist now, and nobody has called them.
        if !serves && loaded.only_defines && let Some(entry) = &entry {
            files.remove(entry);
        }
        let mut folders = if only_entry { BTreeSet::new() } else { keys(&loaded.folders) };
        if loaded.is_partial {
            folders.insert(file_key(self.folder));
        }
        let built = if only_entry { Vec::new() } else { built_parts(&loaded.files) };
        let missing = if only_entry { BTreeSet::new() } else { keys(&loaded.missing) };
        self.push(command, Code::Files(Files { entry, files, folders, missing, built, serves, browser_page: false }));
    }
}

/// The endings of the files that a script can load as its own language.
fn language_endings(language: ScriptLanguage) -> &'static [&'static str] {
    match language {
        ScriptLanguage::JavaScript => &["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"],
        ScriptLanguage::Python => &["py", "pyw"],
    }
}

fn is_part_of_windows(image: &Path) -> bool {
    std::env::var_os("SystemRoot").is_some_and(|windows| image.starts_with(windows))
}

/// One short line, with the names in the folder of the command as somebody would write them.
pub(super) fn text(argv: &[String], folder: &Path) -> String {
    let Some((program, args)) = argv.split_first() else { return String::new() };
    let folder = folder.to_string_lossy().trim_end_matches('\\').to_owned() + "\\";
    let args = args.iter().map(|arg| arg.replace(&folder, ""));
    let line = std::iter::once(program_name(program)).chain(args).collect::<Vec<_>>().join(" ");
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line,
    }
}
