//! Walks a command line through its shells and wrappers down to the commands it starts.

use super::CommandClass;
use super::Declarations;
use super::FoundCommand;
use super::LaunchContents;
use super::Place;
use super::RepositoryRunner;
use super::Script;
use super::ScriptCode;
use super::arguments::cargo_subcommand_index;
use super::arguments::wrapped_command;
use super::package::lists_scripts;
use super::package::package_call;
use super::program_name;
use super::script::reads_code;
use super::script_loads;
use super::started_script;
use super::shell::ExecutionWrapper;
use super::shell::decode_execution_wrapper;
use super::shell::is_execution_wrapper;
use super::syntax_check::only_parses;
use super::test_source::written_test_source;
use super::tools::is_launcher;
use super::tools::kept_tool;
use super::tools::passed_command;
use super::tools::selected_recipes;
use super::tools::tool_class;
use std::path::Path;

use crate::PowershellAnalysisScope;
use crate::bash::extract_bash_command;
use crate::cmd_lexer;
use crate::command_safety::powershell_script_commands;
use crate::powershell::extract_powershell_command;
use crate::script_commands::Leaves;
use crate::script_commands::ScriptCommands;

/// Shells and wrappers inside each other. What lies deeper may be anything.
const MAX_DEPTH: usize = 6;

/// A text that no parser read, or one that runs something that it does not name.
fn hides_its_work(command: &FoundCommand) -> bool {
    let is_unread = matches!(command.argv.as_slice(), [_, option, _] if matches!(option.as_str(), "-Command" | "-c"))
        && command.class == CommandClass::Run;
    match started_script(command) {
        Some(Script { language, code: ScriptCode::Inline(source) }) => script_loads(language, source).open,
        _ => is_unread,
    }
}

/// Whether a word is the source of something that PowerShell would compute, and no text.
fn is_computed(word: &str) -> bool {
    let word = word.to_ascii_lowercase();
    word.starts_with(['$', '@']) || word.starts_with('[') && word.contains("]::")
        || word.starts_with('(') && ["(get-", "(cat ", "(gc ", "($", "(["].iter().any(|start| word.starts_with(start))
}

/// The text that a command writes for the next one.
fn written_text(command: &[String]) -> Option<String> {
    let (program, words) = command.split_first()?;
    let words = words.iter().map(String::as_str).filter(|word| !matches!(*word, "-InputObject" | "-NoEnumerate"));
    let words = words.collect::<Vec<_>>();
    let writes = matches!(program_name(program).as_str(), "write-output" | "write" | "echo");
    (writes && !words.is_empty() && !words.iter().any(|word| is_computed(word))).then(|| words.join("\n"))
}

/// `load_runners` reads what the repository of the launch folder declares about its own commands.
pub fn argv_contents(
    command: &[String],
    load_runners: &dyn Fn() -> Declarations,
) -> LaunchContents {
    let mut walk = Walk::new(load_runners);
    walk.command(command, 0);
    walk.found
}

/// The same for a script of the session's PowerShell.
pub fn powershell_contents(
    script: &str,
    load_runners: &dyn Fn() -> Declarations,
) -> LaunchContents {
    let mut walk = Walk::new(load_runners);
    walk.powershell(&PowershellAnalysisScope::selected_executable(), script, 0);
    walk.found
}

/// The commands of a PowerShell text as they stand in it, where what they start in turn is known by
/// other means. A shell, wrapper or recipe is one command. Empty for a text that cannot be parsed.
pub fn powershell_commands(script: &str) -> Vec<FoundCommand> {
    let mut walk = Walk { descends: false, ..Walk::new(&Declarations::default) };
    if let Some(read) = read_powershell(script) {
        walk.script(&read, 0);
    }
    walk.found.commands
}

fn read_powershell(script: &str) -> Option<ScriptCommands> {
    powershell_script_commands(&PowershellAnalysisScope::selected_executable(), script)
}

struct Walk<'a> {
    found: LaunchContents,
    /// Whether it follows a command to those that this one starts.
    descends: bool,
    place: Place,
    /// How many folders each open `Push-Location` found entered.
    returns: Vec<usize>,
    load_runners: &'a dyn Fn() -> Declarations,
    declared: Option<Declarations>,
    /// The literal text that the command before writes into the next one.
    piped: Option<String>,
}

impl<'a> Walk<'a> {
    fn new(load_runners: &'a dyn Fn() -> Declarations) -> Self {
        Self {
            found: LaunchContents::default(),
            descends: true,
            place: Place::default(),
            returns: Vec::new(),
            load_runners,
            declared: None,
            piped: None,
        }
    }

    fn push(&mut self, class: CommandClass, argv: &[String]) {
        self.found.commands.push(FoundCommand {
            argv: argv.to_vec(),
            class,
            place: self.place.clone(),
            decides_exit: true,
            input: None,
        });
    }

    /// The command itself, whatever it starts.
    fn push_itself(&mut self, command: &[String]) {
        let Some((program, args)) = command.split_first() else { return };
        if let Some(text) = &self.piped && let Some(language) = reads_code(program, args) {
            let input = Some(text.clone());
            self.push(Script { language, code: ScriptCode::Inline(text) }.class(), command);
            if let Some(found) = self.found.commands.last_mut() {
                found.input = input;
            }
            return;
        }
        self.push(tool_class(program, args).unwrap_or(CommandClass::Run), command);
    }

    /// The folder a script ends in is not the folder of what follows it.
    fn script(&mut self, script: &ScriptCommands, depth: usize) {
        let (place, returns) = (self.place.clone(), std::mem::take(&mut self.returns));
        let first = self.found.commands.len();
        // The statements with work whose failure no `exit` has reported yet, and those whose
        // failure the exit code of the script can be.
        let (mut open, mut deciding) = (Vec::new(), Vec::new());
        // Those that decide it when the script ends here.
        let mut last = Vec::new();
        let mut read = 0;
        for statement in &script.statements {
            let start = self.found.commands.len();
            for (index, command) in script.commands.iter().enumerate().take(statement.commands).skip(read) {
                let before = index.checked_sub(1).map(|index| script.commands[index].as_slice());
                if let Some(mut write) = written_test_source(command, before) {
                    write.path = self.place.directory(Path::new("")).join(&write.path).to_string_lossy().into_owned();
                    self.found.test_writes.push(write);
                }
                self.piped = before.and_then(written_text);
                self.command(command, depth);
                self.piped = None;
            }
            read = statement.commands;
            let found = start..self.found.commands.len();
            if !statement.keeps_exit {
                last.clear();
            }
            if self.found.commands[found.clone()].iter().any(|command| command.class != CommandClass::Utility) {
                last.push(found.clone());
                open.push(found);
            }
            match statement.leaves {
                Leaves::No => {}
                Leaves::LastCode => deciding.extend(open.drain(..).next_back()),
                Leaves::Chosen => deciding.append(&mut open),
            }
        }
        deciding.append(&mut last);
        self.keep_imports_that_are_used(first);
        for (index, command) in self.found.commands.iter_mut().enumerate().skip(first) {
            command.decides_exit &= deciding.iter().any(|found| found.contains(&index));
        }
        (self.place, self.returns) = (place, returns);
    }

    /// A command that nobody knows can be a function of a module that the script imports by its name.
    fn keep_imports_that_are_used(&mut self, first: usize) {
        let is_unknown = |command: &FoundCommand| {
            let name = command.argv.first().map_or("", String::as_str);
            !name.contains(['/', '\\', '$', '.']) && tool_class(name, &command.argv[1..]).is_none()
                && (self.descends || !is_launcher(name))
        };
        let Some(used) = self.found.commands[first..].iter().rposition(is_unknown) else { return };
        for command in &mut self.found.commands[first..first + used] {
            let name = command.argv.first().map(|program| program_name(program));
            if matches!(name.as_deref(), Some("import-module" | "ipmo")) {
                command.class = CommandClass::Run;
            }
        }
    }

    fn powershell(&mut self, shell: &str, script: &str, depth: usize) {
        let whole = [shell, "-Command", script].map(str::to_owned);
        // Only the newer PowerShell reads scripts for us. What it finds holds for the older one.
        let reader = if program_name(shell) == "powershell" {
            PowershellAnalysisScope::selected_executable()
        } else {
            shell.to_owned()
        };
        let Some(read) = powershell_script_commands(&reader, script) else {
            return self.push(CommandClass::Run, &whole);
        };
        let first = self.found.commands.len();
        self.script(&read, depth + 1);
        let only_utilities = self.found.commands[first..].iter().all(|command| command.class == CommandClass::Utility);
        if only_utilities && only_parses(script) {
            self.push(CommandClass::Compilation, &whole);
        }
    }

    fn posix(&mut self, command: &[String], script: &str, depth: usize) {
        match crate::bash::script_commands(script) {
            Some(read) => self.script(&read, depth + 1),
            None => self.push(CommandClass::Run, command),
        }
    }

    fn command(&mut self, command: &[String], depth: usize) {
        let Some((program, args)) = command.split_first() else { return };
        let binary = program_name(program);
        if self.enters_folder(&binary, args) {
            return;
        }
        if depth > MAX_DEPTH {
            return self.push(CommandClass::Run, command);
        }
        // A literal text that PowerShell runs as a script.
        if matches!(binary.as_str(), "iex" | "invoke-expression")
            && let [text] = args
            && !is_computed(text)
        {
            if self.descends {
                return self.powershell(&PowershellAnalysisScope::selected_executable(), text, depth);
            }
            return match read_powershell(text) {
                Some(read) => self.script(&read, depth + 1),
                None => self.push_itself(command),
            };
        }
        if is_execution_wrapper(&binary) {
            return match decode_execution_wrapper(&binary, args) {
                ExecutionWrapper::Child(index) if self.descends => {
                    let (selected, child) = args.split_at(index);
                    // `time`, `command` and `exec` change nothing about their child.
                    let selected = if matches!(binary.as_str(), "env" | "rustup") { selected } else { &[] };
                    self.wrapped(selected, child, depth);
                }
                ExecutionWrapper::NonExecution => self.push(CommandClass::Utility, command),
                ExecutionWrapper::Child(_) | ExecutionWrapper::Opaque => self.push(CommandClass::Run, command),
            };
        }
        if !self.descends {
            return self.push_itself(command);
        }
        if let Some((shell, script)) = extract_powershell_command(command) {
            return self.powershell(shell, script, depth);
        }
        if let Some((_, script)) = extract_bash_command(command) {
            return self.posix(command, script, depth);
        }
        if binary == "cmd"
            && let Some(commands) = cmd_lexer::inline_script(args).and_then(|script| cmd_lexer::possible_commands(&script))
        {
            return self.script(&ScriptCommands::one_statement(commands), depth + 1);
        }
        if let Some((selected, child)) = wrapped_command(&binary, args) {
            if child.is_empty() {
                return self.push(tool_class(program, args).unwrap_or(CommandClass::Run), command);
            }
            return self.wrapped(&selected, &child, depth);
        }
        if self.piped.is_some() && reads_code(program, args).is_some() {
            return self.push_itself(command);
        }
        let class = tool_class(program, args);
        if class != Some(CommandClass::Utility) && let Some((place, commands)) = self.project_script(&binary, args) {
            let outer = std::mem::replace(&mut self.place, place);
            self.script(&ScriptCommands::one_statement(commands), depth + 1);
            self.place = outer;
            return;
        }
        if let Some(command) = self.cargo_alias(program, args, class) {
            return self.command(&command, depth + 1);
        }
        if class != Some(CommandClass::Utility)
            && let Some(runner) = self.declared_runner(program, args)
        {
            self.place.managed = runner.is_rust_build_status();
            self.place.base.clone_from(&runner.directory);
            match (runner.child(args), runner.class()) {
                (Some(child), _) => self.command(&child, depth + 1),
                (None, declared) => {
                    self.push(declared.or(class).unwrap_or(CommandClass::Run), command);
                }
            }
            self.place = Place::default();
            return;
        }
        if let Some(child) = passed_command(program, args, class).or_else(|| kept_tool(&binary, args)) {
            return self.command(child, depth + 1);
        }
        if class != Some(CommandClass::Utility) && self.recipe(&binary, args, depth) {
            return;
        }
        self.push(class.unwrap_or(CommandClass::Run), command);
    }

    fn wrapped(&mut self, selected: &[String], child: &[String], depth: usize) {
        let outer = self.place.clone();
        self.place.selected.extend_from_slice(selected);
        self.command(child, depth + 1);
        self.place = outer;
    }

    fn declared(&mut self) -> &Declarations {
        let load = self.load_runners;
        self.declared.get_or_insert_with(load)
    }

    /// The commands of a script of `package.json`, and where they run.
    fn project_script(&mut self, binary: &str, args: &[String]) -> Option<(Place, Vec<Vec<String>>)> {
        let call = package_call(binary, args);
        if call.is_none() && !lists_scripts(binary) {
            return None;
        }
        let place = self.place.clone();
        let declared = self.declared();
        let folder = place.directory(&declared.folder).join(call.as_ref().and_then(|call| call.folder).unwrap_or_default());
        let package = (declared.package)(&folder)?;
        let commands = match &call {
            Some(call) => package.commands(call)?,
            None => package.listed_commands(binary, args)?,
        };
        Some((Place { base: Some(package.folder), folders: Vec::new(), ..place }, commands))
    }

    /// Finds what the recipes of a runner start. False where their text does not show it, so that only
    /// the name is left to judge by.
    fn recipe(&mut self, binary: &str, args: &[String], depth: usize) -> bool {
        let Some((folder, recipes)) = selected_recipes(binary, args) else { return false };
        let place = self.place.clone();
        let declared = self.declared();
        let folder = place.directory(&declared.folder).join(folder);
        let Some(commands) = (declared.recipe)(&folder, binary, recipes) else { return false };
        let first = self.found.commands.len();
        for command in commands {
            self.place = Place { base: Some(command.folder), folders: Vec::new(), ..place.clone() };
            self.command(&command.argv, depth + 1);
        }
        self.place = place;
        let is_shown = self.found.commands.len() > first && self.found.commands[first..].iter().all(|command| !hides_its_work(command));
        if !is_shown {
            self.found.commands.truncate(first);
        }
        is_shown
    }

    /// The command that an alias of the configuration stands for.
    fn cargo_alias(&mut self, program: &str, args: &[String], class: Option<CommandClass>) -> Option<Vec<String>> {
        let at = cargo_subcommand_index(args).ok()?.filter(|_| class == Some(CommandClass::Run))?;
        if !matches!(program_name(program).as_str(), "cargo" | "cargo-real") || matches!(args[at].as_str(), "run" | "r") {
            return None;
        }
        let place = self.place.clone();
        let declared = self.declared();
        let alias = (declared.cargo_alias)(&place.directory(&declared.folder), &args[at])?;
        Some([&[program.to_owned()], &args[..at], &alias, &args[at + 1..]].concat())
    }

    /// The declarations hold only for the folder they were read for.
    fn declared_runner(&mut self, program: &str, args: &[String]) -> Option<RepositoryRunner> {
        if self.place != Place::default() {
            return None;
        }
        self.declared().runners.iter().find(|runner| runner.matches(program, args)).cloned()
    }

    /// `cd` and its relatives do no work of their own; they move the commands after them.
    fn enters_folder(&mut self, binary: &str, args: &[String]) -> bool {
        let pushes = matches!(binary, "push-location" | "pushd");
        if pushes || matches!(binary, "cd" | "chdir" | "set-location" | "sl") {
            if pushes {
                self.returns.push(self.place.folders.len());
            }
            let folder = args.iter().find(|arg| !arg.starts_with('-') && !arg.eq_ignore_ascii_case("/d"));
            self.place.folders.extend(folder.cloned());
            return true;
        }
        let pops = matches!(binary, "pop-location" | "popd");
        if pops && let Some(folders) = self.returns.pop() {
            self.place.folders.truncate(folders);
        }
        pops
    }
}
