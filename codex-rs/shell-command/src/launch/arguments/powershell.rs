//! Owns decoding of a PowerShell invocation.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// What PowerShell runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PowershellStart {
    Text(String),
    File { file: String, args: Vec<String> },
}

/// What stands behind an option of PowerShell.
#[derive(Clone, Copy)]
enum Follows {
    Nothing,
    Value,
    /// All words to the end.
    Text,
    /// One word, and arguments for it.
    TextWithArguments,
    Encoded,
    File,
    /// It prints about itself, or serves another program, and runs nothing of these arguments.
    NoStart,
}

/// Each option with the shortest form that PowerShell takes for it.
const OPTIONS: &[(&str, &str, Follows)] = &[
    ("command", "c", Follows::Text),
    ("commandwithargs", "commandw", Follows::TextWithArguments),
    ("cwa", "cwa", Follows::TextWithArguments),
    ("encodedcommand", "e", Follows::Encoded),
    ("ec", "ec", Follows::Encoded),
    ("file", "f", Follows::File),
    ("configurationfile", "configurationfile", Follows::Value),
    ("configurationname", "config", Follows::Value),
    ("custompipename", "cus", Follows::Value),
    ("encodedarguments", "encodeda", Follows::Value),
    ("ea", "ea", Follows::Value),
    ("executionpolicy", "ex", Follows::Value),
    ("ep", "ep", Follows::Value),
    ("inputformat", "inp", Follows::Value),
    ("if", "if", Follows::Value),
    ("outputformat", "o", Follows::Value),
    ("of", "of", Follows::Value),
    ("settingsfile", "settings", Follows::Value),
    ("windowstyle", "w", Follows::Value),
    ("workingdirectory", "wo", Follows::Value),
    ("wd", "wd", Follows::Value),
    ("interactive", "i", Follows::Nothing),
    ("login", "l", Follows::Nothing),
    ("mta", "mta", Follows::Nothing),
    ("noexit", "noe", Follows::Nothing),
    ("nologo", "nol", Follows::Nothing),
    ("noninteractive", "noni", Follows::Nothing),
    ("noprofile", "nop", Follows::Nothing),
    ("noprofileloadtime", "noprofileloadtime", Follows::Nothing),
    ("sta", "sta", Follows::Nothing),
    ("help", "h", Follows::NoStart),
    ("version", "v", Follows::NoStart),
    ("servermode", "s", Follows::NoStart),
];

/// What `pwsh` or `powershell` runs with these arguments. Nothing for a prompt, for standard input
/// and for options that nobody knows.
pub fn powershell_start(args: &[String]) -> Option<PowershellStart> {
    let mut index = 0;
    loop {
        let first = args.get(index)?;
        index += 1;
        let rest = &args[index..];
        let Some(option) = first.strip_prefix("--").or_else(|| first.strip_prefix(['-', '/'])) else {
            return start_file(&args[index - 1..]);
        };
        let option = option.to_ascii_lowercase();
        let known = OPTIONS.iter().find(|(name, shortest, _)| name.starts_with(&option) && option.starts_with(shortest));
        match known?.2 {
            Follows::Nothing => {}
            Follows::Value => index += 1,
            Follows::Text => return start_text(rest.join(" ")),
            Follows::TextWithArguments => return start_text(rest.first()?.clone()),
            Follows::Encoded => return start_text(decoded(rest.first()?)?),
            Follows::File => return start_file(rest),
            Follows::NoStart => return None,
        }
    }
}

/// A lone dash stands for standard input.
fn start_text(text: String) -> Option<PowershellStart> {
    (!text.is_empty() && text != "-").then_some(PowershellStart::Text(text))
}

fn start_file(words: &[String]) -> Option<PowershellStart> {
    let (file, args) = words.split_first().filter(|(file, _)| !file.is_empty() && *file != "-")?;
    Some(PowershellStart::File { file: file.clone(), args: args.to_vec() })
}

fn decoded(text: &str) -> Option<String> {
    let bytes = STANDARD.decode(text).ok().filter(|bytes| bytes.len().is_multiple_of(2))?;
    let units = bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect::<Vec<_>>();
    String::from_utf16(&units).ok()
}
