//! What the script that an interpreter starts can load, connect to or start, by its text.

mod bindings;
mod definitions;
mod expression;
mod javascript;
mod local_address;
mod packages;
mod python;
mod starts;

use super::CommandClass;
use super::Declarations;
use super::FoundCommand;
use super::arguments::node_reads_input;
use super::arguments::node_script;
use super::arguments::python_reads_input;
use super::arguments::python_script;
use super::arguments::runtime_script;
use super::is_python_launcher;
use super::option_words;
use super::program_name;
use super::test_source::is_test_path;
use super::tools::is_known_module;
use super::tools::known_package_tool;
use super::walk::argv_contents;
use bindings::Use;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptLanguage {
    /// TypeScript as well.
    JavaScript,
    Python,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptCode<'a> {
    /// Given on the command line.
    Inline(&'a str),
    /// The entry file, as the command names it.
    File(&'a str),
    /// What `python -m` starts, if it is no known tool: `pkg.mod`.
    Module(&'a str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Script<'a> {
    pub language: ScriptLanguage,
    pub code: ScriptCode<'a>,
}

impl Script<'_> {
    pub(super) fn class(&self) -> CommandClass {
        match self.code {
            ScriptCode::File(path) if is_test_path(path) => CommandClass::Tests,
            ScriptCode::Module(module) if is_test_path(&format!("{}.py", module.replace('.', "/"))) => CommandClass::Tests,
            ScriptCode::Inline(source) => inline_class(self.language, source),
            _ => CommandClass::Run,
        }
    }
}

/// The script that an interpreter starts, also when the launch pipes its text into it. `None`
/// for any other program, and for code whose text the launch does not show.
pub fn started_script(command: &FoundCommand) -> Option<Script<'_>> {
    let (program, args) = command.argv.split_first()?;
    match &command.input {
        Some(text) => Some(Script { language: reads_code(program, args)?, code: ScriptCode::Inline(text) }),
        None => named_script(program, args),
    }
}

/// The language of an interpreter that takes its program from standard input.
pub(super) fn reads_code(program: &str, args: &[String]) -> Option<ScriptLanguage> {
    let binary = program_name(program);
    match binary.as_str() {
        "node" => node_reads_input(args).then_some(ScriptLanguage::JavaScript),
        _ if is_python_launcher(&binary) => python_reads_input(args).then_some(ScriptLanguage::Python),
        _ => None,
    }
}

/// The script that a command line names or holds.
pub(super) fn named_script<'a>(program: &str, args: &'a [String]) -> Option<Script<'a>> {
    let binary = program_name(program);
    // The entry file that Node starts is the tool itself.
    if binary == "node" && let Some((tool, tail)) = known_package_tool(args) {
        let tail = &args[args.len() - tail.len()..];
        return named_script(&tool, tail);
    }
    let (language, code) = match binary.as_str() {
        "nodemon" | "ts-node-dev" => return watched_script(args),
        "node" => (ScriptLanguage::JavaScript, node_script(args)?),
        "bun" | "deno" | "ts-node" | "tsx" => (ScriptLanguage::JavaScript, runtime_script(args)?),
        _ if is_python_launcher(&binary) => match python_script(args)? {
            ScriptCode::Module(module) if is_known_module(module) || python::comes_with_python(module) => return None,
            code => (ScriptLanguage::Python, code),
        },
        _ => return None,
    };
    Some(Script { language, code })
}

/// What a watcher starts again after each change: a script, or with `--exec` a command and a script.
fn watched_script(args: &[String]) -> Option<Script<'_>> {
    let mut words = option_words(args, |option| {
        matches!(option, "--config" | "--delay" | "--exec" | "--ext" | "--ignore" | "--signal" | "--watch" | "-P" | "-d" | "-e" | "-i"
            | "-r" | "-s" | "-w" | "-x")
    });
    let (file, _) = words.find(|(word, _)| !word.starts_with('-'))?;
    let language = if file.ends_with(".py") { ScriptLanguage::Python } else { ScriptLanguage::JavaScript };
    Some(Script { language, code: ScriptCode::File(file) })
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScriptLoads {
    /// Modules named by a path, as written: `./math.js`, `C:/x/y.mjs`, `file:///C:/x/y.mjs`.
    pub paths: Vec<String>,
    /// Modules named without a path that do not come with the language: `yaml`, `@app/core`,
    /// `tools.parse`. A relative Python import keeps its dots: `.parse`. `from tools import parse`
    /// gives `tools` and `tools.parse`, because only the files tell which of them it loads.
    pub names: Vec<String>,
    /// Literal folders of computed loads, relative to the source that names them.
    pub folders: Vec<String>,
    /// It can load code into this process that no path, name or folder identifies.
    pub loads_unnamed: bool,
    /// Starting the entry file only declares things, without using them.
    pub only_defines: bool,
    /// All its imports are unused or for side effects, with nothing else to use them.
    pub only_imports: bool,
    /// It connects to other programs over the network.
    pub connects: bool,
    /// Commands that it starts, as far as their program is literal. A computed argument stands in
    /// its source form. A shell line gives one for each command.
    pub starts: Vec<Vec<String>>,
    /// It opens pages in a browser, a desktop window or a document model.
    pub browser: bool,
    /// The class of a tool that it uses as a package.
    pub tool: Option<CommandClass>,
    /// It loads modules and uses nothing of them, as in `import calc; print('ok')`. Something
    /// that it connects to or starts afterwards can use them, so then this is not set.
    pub only_loads: bool,
    /// The same without the modules that are loaded for what they do by themselves, as in
    /// `import './server.js'`.
    pub uses_none: bool,
    /// It can also run something that its text does not name: a computed program or module,
    /// code from a string that it calls.
    pub open: bool,
}

impl ScriptLoads {
    /// A computed load may still identify the folder of the module.
    fn computed_load(&mut self, value: &expression::Value) {
        match value.folder() {
            Some(folder) => {
                if !self.folders.iter().any(|known| known == folder) {
                    self.folders.push(folder.to_owned());
                }
            }
            None => self.loads_unnamed = true,
        }
    }
}

/// What the text shows, before it is judged.
#[derive(Default)]
struct Reading {
    loads: ScriptLoads,
    /// One for each module that it loads and that does not come with the language.
    uses: Vec<Use>,
    /// Beside loading modules for their effect it prints, and does nothing that could use them.
    only_prints: bool,
    /// Nothing else can use the globals of a module loaded for its side effects.
    only_effects: bool,
    /// Python's dynamic imports keep the command open even when the module is known.
    dynamic_import: bool,
    asks_this_machine: bool,
    /// It parses code that nothing calls.
    parses: bool,
}

fn read(language: ScriptLanguage, source: &str) -> Reading {
    let mut reading = match language {
        ScriptLanguage::JavaScript => javascript::read(source),
        ScriptLanguage::Python => python::read(source),
    };
    let Reading { loads, uses, only_prints, only_effects, asks_this_machine, dynamic_import, .. } = &mut reading;
    // Something has to send the request.
    loads.connects |= *asks_this_machine && !(uses.is_empty() && loads.starts.is_empty());
    let does_no_more = !uses.is_empty() && !(loads.connects || loads.open || loads.browser) && loads.starts.is_empty();
    loads.uses_none = does_no_more && uses.iter().all(|used| *used == Use::Unused);
    loads.only_loads = does_no_more
        && uses.iter().all(|used| *used == Use::Unused || *used == Use::ForEffect && *only_prints);
    loads.only_imports = loads.only_loads || does_no_more && *only_effects && !uses.contains(&Use::Used);
    loads.open |= *dynamic_import;
    reading
}

pub fn script_loads(language: ScriptLanguage, source: &str) -> ScriptLoads {
    read(language, source).loads
}

fn inline_class(language: ScriptLanguage, source: &str) -> CommandClass {
    let Reading { loads, parses, .. } = read(language, source);
    let starts = loads.starts.iter().flat_map(|command| argv_contents(command, &Declarations::default).commands);
    let started = starts.map(|command| command.class).max().unwrap_or(CommandClass::Utility);
    let loads_only_data = loads.paths.iter().chain(&loads.names).all(|module| module.ends_with(".json"));
    let own = match loads.tool {
        Some(tool) => tool,
        None if loads.open || loads.connects || loads.browser => CommandClass::Run,
        None if loads.only_loads && !loads_only_data => CommandClass::Compilation,
        None if !loads_only_data => CommandClass::Run,
        None if parses => CommandClass::Compilation,
        None => CommandClass::Utility,
    };
    own.max(started)
}
