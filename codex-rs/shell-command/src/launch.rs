//! What a command line starts, as far as its text tells. Recognition only: it never proves that
//! something ran and never grants a permission.

mod arguments;
mod declarations;
mod package;
mod runner;
mod script;
mod shell;
mod source;
mod syntax_check;
mod test_source;
mod tools;
mod typescript;
mod walk;

pub use arguments::PowershellStart;
pub use arguments::cargo_global_option_takes_value;
pub use arguments::cargo_option;
pub use arguments::cargo_option_args;
pub use arguments::cargo_subcommand_index;
pub use arguments::cargo_words;
pub use arguments::is_python_launcher;
pub use arguments::node_project_option_takes_value;
pub use arguments::option_words;
pub use arguments::powershell_start;
pub use arguments::pytest_words;
pub use arguments::python_module;
pub use declarations::Declarations;
pub use declarations::Package;
pub use declarations::RecipeCommand;
pub use runner::RepositoryRunner;
pub use script::Script;
pub use script::ScriptCode;
pub use script::ScriptLanguage;
pub use script::ScriptLoads;
pub use script::script_loads;
pub use script::started_script;
use script::named_script;
pub use shell::ExecutionWrapper;
pub use shell::decode_execution_wrapper;
pub use shell::is_execution_wrapper;
pub use shell::standalone_argv;
pub use test_source::TestMarkers;
pub use test_source::TestSourceWrite;
pub use test_source::is_test_path;
pub use tools::AppServer;
pub use tools::Starter;
pub use tools::app_server;
pub use tools::checks_without_touching_sources;
pub use tools::follows_changes;
pub use tools::is_browser;
pub use tools::is_built;
pub use tools::is_launcher;
pub use tools::is_network_client;
pub use tools::is_process_wrapper;
pub use tools::is_shell;
pub use tools::is_shell_script;
pub use tools::node_package_tool;
pub use tools::only_formats;
pub use tools::repairs_its_findings;
pub use tools::served_script;
pub use tools::started_tool;
pub use tools::starter;
pub use tools::starts_built_program;
pub use tools::tool_class;
pub use typescript::TypeScriptArgument;
pub use typescript::typescript_arguments;
pub use walk::argv_contents;
pub use walk::powershell_commands;
pub use walk::powershell_contents;

/// The work that a command does. In this order the last part names a command that does several.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum CommandClass {
    /// Reads, prints or moves files, or only shows help. It runs none of the project's code.
    Utility,
    /// Changes sources, fetches or installs.
    Tooling,
    /// Compiles, checks types or parses, and leaves nothing to start. This is feedback for the
    /// next edit, never evidence that the changed behavior works.
    Compilation,
    /// Leaves a program or bundle, and starts nothing of it. That is no evidence either.
    Build,
    /// Lints, checks a format or schema, or lists tests.
    Checks,
    /// Starts a program or script, or may do so because nothing is known about the command.
    Run,
    Tests,
}

impl CommandClass {
    /// Whether its failure, or its missing result, leaves a question about the work open.
    pub fn is_check(self) -> bool {
        self.only_compiles() || matches!(self, Self::Checks | Self::Tests)
    }

    /// Whether it does no more than compile, with or without a program that it leaves.
    pub fn only_compiles(self) -> bool {
        matches!(self, Self::Compilation | Self::Build)
    }
}

/// Where a command runs, as far as the launch says.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Place {
    /// The repository's managed Rust build starts it.
    pub managed: bool,
    /// Where a recipe of the repository runs it, instead of the folder of the launch.
    pub base: Option<std::path::PathBuf>,
    /// The folders that the launch enters before it, one after the other.
    pub folders: Vec<String>,
    /// What wrappers around it select, such as a toolchain or an environment.
    pub selected: Vec<String>,
}

impl Place {
    /// The folder a relative path of the command starts from, for a launch in `cwd`.
    pub fn directory(&self, cwd: &std::path::Path) -> std::path::PathBuf {
        let base = self.base.as_deref().unwrap_or(cwd);
        self.folders.iter().fold(base.to_path_buf(), |directory, folder| directory.join(folder))
    }
}

/// One command that a launch starts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FoundCommand {
    /// As written. A word that the shell would compute stands in its source form.
    pub argv: Vec<String>,
    pub class: CommandClass,
    pub place: Place,
    /// Whether a failing exit code of the launch can be this command's.
    pub decides_exit: bool,
    /// The text that the launch pipes into it as its program, where it is literal.
    pub input: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct LaunchContents {
    pub commands: Vec<FoundCommand>,
    /// Test source that the launch would save. Whether the project keeps such a file is decided
    /// where the folders are known.
    pub test_writes: Vec<TestSourceWrite>,
}

impl LaunchContents {
    /// The one command that does the work, beside utilities such as a filter for its output.
    pub fn single_work(&self) -> Option<&FoundCommand> {
        let mut work = self.commands.iter().filter(|command| command.class != CommandClass::Utility);
        work.next().filter(|_| work.next().is_none())
    }
}

/// The lowercase name of a program without its folder and Windows extension.
pub fn program_name(program: &str) -> String {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .trim_end_matches(['.', ' '])
        .to_ascii_lowercase();
    match name.rsplit_once('.') {
        Some((stem, "exe" | "cmd" | "bat" | "com")) if !stem.is_empty() => stem.to_owned(),
        _ => name,
    }
}
