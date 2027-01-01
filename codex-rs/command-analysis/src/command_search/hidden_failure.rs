//! Names the programs of a script whose failure the script's own exit code does not show.

use std::path::Path;

/// Windows starts it beside a console program.
const CONSOLE_HOST: &str = "conhost.exe";
const SEARCH_IMAGE: &str = "rg.exe";
/// Images that run a command line. What another program starts is that program's own business.
const SHELLS: [&str; 5] = ["pwsh.exe", "powershell.exe", "cmd.exe", "bash.exe", "sh.exe"];
const NOT_SHOWN: &str = "The exit code of the whole command does not show it:";

/// A program that ran inside of a command, in the order of its start.
pub struct RanProgram<'a> {
    pub id: u32,
    pub parent: u32,
    pub image: &'a Path,
    pub exit: Option<i32>,
}

fn image_name(image: &Path) -> std::borrow::Cow<'_, str> {
    image.file_name().unwrap_or_default().to_string_lossy()
}

pub fn hidden_failures(programs: &[RanProgram<'_>], exit: i32) -> Option<String> {
    let (shell, others) = programs.split_first()?;
    if !SHELLS.iter().any(|name| image_name(shell.image).eq_ignore_ascii_case(name)) {
        return None;
    }
    let own = others.iter()
        .filter(|program| program.parent == shell.id && !image_name(program.image).eq_ignore_ascii_case(CONSOLE_HOST))
        .collect::<Vec<_>>();
    let failed = own.iter().enumerate().filter_map(|(index, program)| {
        let code = program.exit?;
        let name = image_name(program.image);
        // PowerShell stops a program with -1 once its reader has enough lines, and exit 1 of a search
        // means that it found nothing. The last program's failure is the exit code itself.
        let is_answer = matches!(code, 0 | -1) || (code == 1 && name.eq_ignore_ascii_case(SEARCH_IMAGE));
        let is_shown = index + 1 == own.len() && code == exit;
        (!is_answer && !is_shown).then(|| {
            let name = name.strip_suffix(".exe").unwrap_or(&name);
            format!("program {} of {} ({name}) ended with exit code {code}", index + 1, own.len())
        })
    }).collect::<Vec<_>>();
    (own.len() > 1 && !failed.is_empty()).then(|| format!("{NOT_SHOWN} {}.", failed.join(", ")))
}