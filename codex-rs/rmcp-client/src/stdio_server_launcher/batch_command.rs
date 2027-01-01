//! Owns running a batch file (`npx.cmd`) as an MCP stdio server.
//!
//! Windows cannot start a batch file itself, and cmd.exe has its own quoting rules. Every
//! argument must reach the batch file as text and never as a part of the command line.

use std::path::Path;

use crate::stdio_process_error::StdioProcessError;

/// Expands to nothing. Between a `%` and the text behind it, it keeps cmd.exe from
/// reading a variable name.
const EMPTY_EXPANSION: &str = "%cd:~,%";
/// Characters that need no quotes. Everything else in ASCII is quoted.
const PLAIN: &str = r"#$*+-./:?@\_";

pub(super) fn is_batch_file(program: &str) -> bool {
    Path::new(program).extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
    })
}

/// cmd.exe and its arguments. The last one is the complete script, which the pipe
/// launcher passes on with its own pair of outer quotes.
pub(super) fn through_cmd(
    program: &str,
    args: &[String],
) -> Result<(String, Vec<String>), StdioProcessError> {
    let windows = std::env::var("SystemRoot").map_err(|_| {
        StdioProcessError::Failed("process not started: SystemRoot is not set".to_owned())
    })?;
    if program.contains('"') {
        return Err(not_passable("the program path"));
    }
    let mut script = format!("\"{}\"", program.replace('%', &format!("%{EMPTY_EXPANSION}")));
    for (index, arg) in args.iter().enumerate() {
        if arg.contains(['\0', '\r', '\n']) {
            return Err(not_passable(&format!("argument {}", index + 1)));
        }
        script.push(' ');
        push_argument(&mut script, arg);
    }
    // `/v:OFF` keeps `!` plain, and `/e:ON` makes the empty expansion work.
    let switches = ["/e:ON", "/v:OFF", "/d", "/s", "/c"].map(str::to_owned);
    Ok((
        format!(r"{windows}\System32\cmd.exe"),
        switches.into_iter().chain([script]).collect(),
    ))
}

fn push_argument(script: &mut String, arg: &str) {
    let is_quoted = arg.is_empty()
        || arg.ends_with('\\')
        || arg.chars().any(|ch| {
            ch.is_control() || ch.is_ascii() && !ch.is_ascii_alphanumeric() && !PLAIN.contains(ch)
        });
    if is_quoted {
        script.push('"');
    }
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Twice the backslashes before a quote, and the quote twice.
                script.extend(std::iter::repeat_n('\\', backslashes));
                script.push('"');
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        script.push(ch);
        if ch == '%' {
            script.push_str(EMPTY_EXPANSION);
        }
    }
    if is_quoted {
        script.extend(std::iter::repeat_n('\\', backslashes));
        script.push('"');
    }
}

fn not_passable(what: &str) -> StdioProcessError {
    StdioProcessError::Failed(format!(
        "process not started: {what} holds a character that cannot be passed to a batch file"
    ))
}
