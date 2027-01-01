//! What a shell script starts, statement by statement. For recognition only: it proves neither the
//! arguments nor that a command runs.

use serde::Deserialize;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ScriptCommands {
    /// In the order in which they stand. A word that the shell would compute stands in its
    /// source form.
    pub commands: Vec<Vec<String>>,
    /// Those that can decide the exit code of the script.
    pub statements: Vec<Statement>,
    pub last_pipeline: LastPipeline,
}

/// The commands of the last pipeline of a PowerShell script, with `None` for a computed word. Empty
/// unless the script always reaches it, they alone decide the exit code, and none hides its errors.
pub(crate) type LastPipeline = Vec<Vec<Option<String>>>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct Statement {
    /// How many of the commands stand before its end.
    pub commands: usize,
    pub leaves: Leaves,
    /// It may do nothing, and then the exit code is that of what stands before it.
    pub keeps_exit: bool,
}

/// Whether a statement can end the script with `exit` or `throw`, and what that reports.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Leaves {
    No,
    /// The exit code of the last program before it.
    LastCode,
    /// A code of the script's choice, after what any command before it did.
    Chosen,
}

impl ScriptCommands {
    /// For a script whose parts are not told apart.
    pub(crate) fn one_statement(commands: Vec<Vec<String>>) -> Self {
        let statements = vec![Statement { commands: commands.len(), leaves: Leaves::No, keeps_exit: false }];
        Self { commands, statements, last_pipeline: LastPipeline::new() }
    }
}
