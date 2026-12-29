//! Owns what a PowerShell process runs inside of itself: scripts, functions of modules and requests.
//! Every other program that it starts is a process of its own.

use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::Place;
use codex_shell_command::launch::PowershellStart;
use codex_shell_command::launch::Starter;
use codex_shell_command::launch::is_shell_script;
use codex_shell_command::launch::powershell_commands;
use codex_shell_command::launch::program_name;
use codex_shell_command::launch::starter;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::launch::Code;
use super::launch::Ends;
use super::launch::Files;
use super::launch::Launch;
use super::launch::Run;
use super::launch::Surroundings;
use super::names::Words;
use super::names::file_key;
use super::names::keys;
use super::powershell_module::Module;
use super::powershell_module::only_defines;
use super::powershell_module::read as read_script;
use super::reader::text;
use super::starts::existing;
use super::variables::Variables;
use super::variables::is_computed;
use super::visit::Visit;
use super::visit::Visitor;

/// Scripts that run scripts. What lies deeper is not followed.
const MAX_DEPTH: usize = 4;
const REQUESTS: &[&str] = &["invoke-restmethod", "invoke-webrequest", "irm", "iwr"];
/// They run a text or a file whose name is computed.
const EVALUATORS: &[&str] = &["iex", "invoke-expression"];
const ENDINGS: &[&str] = &["ps1", "psm1"];
/// Utilities that print nothing.
const SILENT: &[&str] = &[
    "clear-variable", "copy-item", "move-item", "new-variable", "remove-item", "remove-variable", "set-content",
    "set-item", "set-variable", "sleep", "start-sleep", "stop-process",
];

/// What the text of a shell says about its commands.
#[derive(Default)]
pub(super) struct Shell {
    /// Something prints before the first program that it starts.
    pub(super) prints_first: bool,
    /// It lets a program go on alone.
    pub(super) detaches: bool,
    /// The files that such programs write their output to, by their names.
    pub(super) logs: BTreeSet<String>,
    /// The literal texts that it writes into programs, by the names of these.
    piped: Vec<(String, String)>,
}

impl Shell {
    pub(super) fn piped_into(&self, program: &str) -> Option<String> {
        let name = program_name(program);
        let texts = self.piped.iter().filter(|(program, _)| *program == name).map(|(_, text)| text.as_str());
        let text = texts.collect::<Vec<_>>().join("\n");
        (!text.is_empty()).then_some(text)
    }
}

struct Reader<'a> {
    around: &'a Surroundings,
    launch: &'a mut Launch,
    shell: Shell,
    modules: Vec<Module>,
    /// The text that sets the variables, and the folder of the script if it is one.
    text: Arc<str>,
    home: Option<PathBuf>,
    depth: usize,
}

pub(super) fn read(start: PowershellStart, folder: &Path, around: &Surroundings, launch: &mut Launch) {
    let mut reader = Reader {
        around,
        launch,
        shell: Shell::default(),
        modules: Vec::new(),
        text: "".into(),
        home: None,
        depth: 0,
    };
    match start {
        PowershellStart::Text(text) => {
            reader.text = text.as_str().into();
            let commands = powershell_commands(&text);
            let is_silent = |command: &&FoundCommand| {
                command.argv.first().is_some_and(|program| SILENT.contains(&program_name(program).as_str()))
            };
            let first = commands.iter().find(|command| !is_silent(command));
            reader.shell.prints_first = first.is_some_and(|command| command.class == CommandClass::Utility);
            reader.all(&commands, folder, true);
        }
        PowershellStart::File { file, args } => {
            let file = [vec![file], args].concat();
            let command =
                FoundCommand { argv: file, class: CommandClass::Run, place: Place::default(), decides_exit: true, input: None };
            reader.command(&command, folder, true);
        }
    }
    let shell = std::mem::take(&mut reader.shell);
    launch.shell = Some(shell);
}

impl Reader<'_> {
    fn all(&mut self, commands: &[FoundCommand], folder: &Path, decides_exit: bool) {
        for command in commands {
            self.command(command, folder, decides_exit && command.decides_exit);
        }
    }

    fn command(&mut self, command: &FoundCommand, folder: &Path, decides_exit: bool) {
        let folder = &self.folder_of(&command.place, folder);
        let argv = self.with_values(&command.argv, folder);
        let Some((program, args)) = argv.split_first() else { return };
        let name = program_name(program);
        // A function of a module can have any name, also that of a cmdlet.
        let defined = keys(self.modules.iter().filter(|module| module.defines(program)).map(|module| &module.file));
        if !defined.is_empty() {
            return self.push(&argv, folder, decides_exit, only_files(defined));
        }
        if let Some(text) = &command.input {
            self.shell.piped.push((name.clone(), text.clone()));
        }
        match starter(program) {
            Some(Starter::Module) => {
                let folders = self.variables(folder).value("$env:PSModulePath").unwrap_or_default();
                return self.modules.extend(Module::imported(args, folder, &folders));
            }
            Some(Starter::Detached) => {
                self.shell.detaches = true;
                self.shell.logs.extend(logs(args));
                return;
            }
            _ => {}
        }
        if REQUESTS.contains(&name.as_str()) {
            return self.launch.visits.push(Visit::read(Visitor::Client, &args.join(" "), folder));
        }
        if is_shell_script(program) {
            if let Some(file) = existing(folder, program).filter(|_| ENDINGS.iter().any(|ending| name.ends_with(ending))) {
                self.script(&argv, &file, folder, decides_exit);
            }
            return;
        }
        if is_computed(program) || EVALUATORS.contains(&name.as_str()) {
            let code = Code::Open { files: BTreeSet::new(), words: Words::of(&self.text), endings: ENDINGS };
            self.push(&argv, folder, decides_exit, code);
        }
    }

    /// The commands of a script file, in the folder that the script was started in.
    fn script(&mut self, argv: &[String], file: &Path, folder: &Path, decides_exit: bool) {
        let source = read_script(file).unwrap_or_default();
        if only_defines(&source) {
            return self.modules.push(Module::of(file.to_path_buf(), &source));
        }
        self.push(argv, folder, decides_exit, only_files(BTreeSet::from([file_key(file)])));
        if self.depth == MAX_DEPTH {
            return;
        }
        // What the script is given comes last, so it goes before the defaults of its parameters.
        let given = argv.windows(2).filter(|pair| pair[0].starts_with('-') && !pair[1].starts_with('-'));
        let given = given.map(|pair| format!("\n${} = '{}'", &pair[0][1..], pair[1])).collect::<String>();
        let home = file.parent().unwrap_or(folder).to_path_buf();
        let outer = (std::mem::replace(&mut self.text, format!("{source}{given}").into()), self.home.replace(home));
        self.depth += 1;
        self.all(&powershell_commands(&source), folder, decides_exit);
        self.depth -= 1;
        (self.text, self.home) = outer;
    }

    fn push(&mut self, argv: &[String], folder: &Path, decides_exit: bool, code: Code) {
        let ends = if decides_exit { Ends::WithShell } else { Ends::Unseen };
        self.launch.runs.push(Run { text: text(argv, folder), place: file_key(folder), code, ends });
    }

    /// The folder that a command runs in, also where a variable names it.
    fn folder_of(&self, place: &Place, folder: &Path) -> PathBuf {
        let mut folder = folder.to_path_buf();
        for step in &place.folders {
            let value = is_computed(step).then(|| self.variables(&folder).value(step)).flatten();
            folder.push(value.as_ref().unwrap_or(step));
        }
        std::path::absolute(&folder).unwrap_or(folder)
    }

    /// The words with the values of their variables, where the text around them says these.
    fn with_values(&self, argv: &[String], folder: &Path) -> Vec<String> {
        let variables = self.variables(folder);
        let value = |word: &String| is_computed(word).then(|| variables.value(word)).flatten();
        argv.iter().map(|word| value(word).unwrap_or_else(|| word.clone())).collect()
    }

    fn variables<'b>(&'b self, folder: &'b Path) -> Variables<'b> {
        let environment = &self.around.environment;
        Variables { text: &self.text, folder, home: self.home.as_deref(), environment, open: Default::default() }
    }
}

fn only_files(files: BTreeSet<String>) -> Code {
    Code::Files(Files { files, ..Files::default() })
}

/// The files behind `-RedirectStandardOutput`, by their names.
fn logs(args: &[String]) -> impl Iterator<Item = String> {
    const OPTIONS: &[&str] = &["-redirectstandardoutput", "-rso", "-redirectstandarderror", "-rse"];
    let files = args.windows(2).filter(|pair| OPTIONS.contains(&pair[0].to_ascii_lowercase().as_str()));
    let name = |file: &str| file.trim_matches(['"', '\'', ')']).rsplit(['/', '\\']).next().map(str::to_lowercase);
    files.filter_map(move |pair| name(&pair[1])).collect::<Vec<_>>().into_iter()
}
