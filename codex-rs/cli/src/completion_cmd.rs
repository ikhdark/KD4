use clap::CommandFactory;
use clap::Parser;
use clap_complete::Shell;
use clap_complete::generate;

use crate::MultitoolCli;
use crate::write_stdout_with;

#[derive(Debug, Parser)]
pub(super) struct CompletionCommand {
    /// Shell to generate completions for
    #[clap(value_enum, default_value_t = Shell::PowerShell)]
    shell: Shell,
}

pub(super) fn print_completion(cmd: CompletionCommand) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut app = MultitoolCli::command();
    let name = "codex";
    // clap_complete's generators assume an infallible sink. Keep generation
    // separate from actual stdout I/O so a closed reader cannot panic.
    let mut script = Vec::new();
    generate(cmd.shell, &mut app, name, &mut script);
    write_stdout_with(|stdout| stdout.write_all(&script))
}
