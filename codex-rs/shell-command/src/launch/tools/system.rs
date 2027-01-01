//! Owns the commands of the shells and the operating system, and what starts a program.

use super::CommandClass as Class;
use crate::launch::is_test_path;
use crate::launch::program_name;
use crate::launch::named_script;

const SHELLS: &[&str] = &["bash", "cmd", "powershell", "pwsh", "sh", "zsh"];
const SHELL_SCRIPTS: &[&str] = &[".bat", ".cmd", ".ps1", ".psm1", ".sh"];
/// These run JavaScript, whose modules are followed.
const JAVASCRIPT_RUNTIMES: &[&str] = &["ts-node", "tsx"];
/// Interpreters that run the file or code they get. Nobody follows what it loads.
const INTERPRETERS: &[&str] = &[
    "cscript", "elixir", "groovy", "julia", "kotlin", "lua", "luajit", "perl", "php", "rscript", "ruby", "scala",
    "wscript",
];

/// They return before the program that they start has done anything.
const DETACHED: &[&str] = &["ii", "invoke-item", "saps", "start", "start-process"];
const EVALUATORS: &[&str] = &["iex", "invoke-expression"];
const MODULE_IMPORTS: &[&str] = &["import-module", "ipmo"];
/// These start a file. A script block beside them is listed with its own commands.
const JOBS: &[&str] = &["sajb", "start-job", "start-threadjob"];
const BLOCK_STARTERS: &[&str] = &["icm", "invoke-command"];

/// How a command starts what its arguments name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Starter {
    /// A shell script.
    Shell,
    /// The script of another language, whose modules nobody follows.
    Interpreter,
    /// A program, and it returns before that has done anything.
    Detached,
    /// A PowerShell module, whose functions can run later in the launch.
    Module,
}

/// `None` for every other program, and where the script itself can be followed.
pub fn starter(program: &str) -> Option<Starter> {
    let binary = program_name(program);
    let is_in = |names: &[&str]| names.contains(&binary.as_str());
    match () {
        _ if is_in(SHELLS) => Some(Starter::Shell),
        _ if is_in(INTERPRETERS) => Some(Starter::Interpreter),
        _ if is_in(DETACHED) || is_in(JOBS) => Some(Starter::Detached),
        _ if is_in(MODULE_IMPORTS) => Some(Starter::Module),
        _ => None,
    }
}

pub fn is_shell_script(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SHELL_SCRIPTS.iter().any(|end| name.ends_with(end))
}

pub fn is_shell(program: &str) -> bool {
    SHELLS.contains(&program_name(program).as_str())
}

/// The verbs of PowerShell's own commands that work on data and files.
const VERBS: &[&str] = &[
    "add", "clear", "compare", "compress", "convert", "convertfrom", "convertto", "copy", "disable", "enable",
    "expand", "export", "foreach", "format", "get", "group", "import", "join", "measure", "move", "new", "out", "pop",
    "push", "read", "receive", "register", "remove", "rename", "reset", "resolve", "restart", "resume", "save",
    "select", "set", "show", "sort", "split", "start", "stop", "suspend", "tee", "test", "trace", "unblock",
    "unregister",
    "update", "wait", "where", "write",
];

const UTILITIES: &[&str] = &[
    "%", "7z", "?", "ack", "ag", "attrib", "awk", "base64", "break", "cat", "certutil", "clc", "clear", "cls",
    "cmp", "comm", "compare", "copy", "cp", "cpi", "cut", "date", "del", "df", "diff", "dir", "du",
    "dumpbin", "echo", "egrep", "endlocal", "epcsv", "erase", "exit", "export", "false", "fd", "fgrep",
    "ffprobe", "file", "find", "findstr", "fl", "foreach", "ft", "fw", "gal", "gawk", "gc", "gci", "gcm", "gh",
    "gi", "gin", "gjb", "gl", "glab", "gm", "gp", "gps", "grep", "group", "gsv", "gu", "gunzip", "gv", "gzip",
    "head", "history", "hostname", "icacls", "ipcsv", "ipconfig", "jq", "kill", "less", "ls", "man", "md", "measure",
    "mi", "mkdir", "more", "mount", "move", "mv", "netstat", "ni", "nm", "nslookup", "nv", "objdump", "od",
    "oh", "openssl", "pause", "pdfinfo",
    "pdftoppm", "pdftotext", "ping", "printenv", "printf", "ps", "pwd", "rd", "reg", "rem", "ren", "rg", "ri",
    "rm", "rmdir", "rni", "robocopy", "rp", "rsync", "rv", "rvpa", "sal", "sc", "scp", "sed", "select", "set",
    "setlocal", "si", "sleep", "sls", "sort", "sp", "spps", "sqlite3", "stat", "strings", "sv",
    "systeminfo", "tail", "tar", "taskkill", "tasklist", "tee", "test", "timeout", "title", "touch", "tr", "tree",
    "true", "type", "uname", "uniq", "unset", "unzip", "ver", "wait", "wc", "where", "which", "whoami",
    "write", "xcopy", "xxd", "xz", "yq", "zip",
];

const NETWORK_CLIENTS: &[&str] = &["curl", "invoke-restmethod", "invoke-webrequest", "irm", "iwr", "wget"];

/// A browser can execute a page that it opens from either a server or the disk.
pub fn is_browser(program: &str) -> bool {
    const BROWSERS: &[&str] = &[
        "brave", "chrome", "chrome-headless-shell", "chromium", "firefox", "headless_shell", "msedge", "opera", "vivaldi",
    ];
    BROWSERS.contains(&program_name(program).as_str())
}

/// Whether a program asks a server, which may be one of the project's own.
pub fn is_network_client(program: &str) -> bool {
    NETWORK_CLIENTS.contains(&program_name(program).as_str())
}

pub(super) fn interprets(binary: &str) -> bool {
    binary != "cmd" && [SHELLS, JAVASCRIPT_RUNTIMES, INTERPRETERS].iter().any(|names| names.contains(&binary))
}

/// Where Windows keeps programs that belong to no project.
const INSTALLED: &[&str] =
    &["\\windows\\", "\\program files", "\\scoop\\", "\\chocolatey\\", "\\winget\\", "\\.cargo\\bin\\"];

const SCRIPTS: &[&str] = &[
    ".bat", ".cjs", ".cmd", ".js", ".lua", ".mjs", ".php", ".pl", ".ps1", ".psm1", ".py", ".rb", ".sh", ".ts",
];

pub(super) fn is_script(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SCRIPTS.iter().any(|end| name.ends_with(end))
}

/// Whether code on the command line only works on data. Nothing for a command that brings none.
fn inline_code_class(binary: &str, args: &[String]) -> Option<Class> {
    const STARTS: &[&str] = &[
        "dofile", "exec", "fork", "include", "include_once", "lib", "load", "passthru", "popen", "proc_open", "qx",
        "require", "require_once", "require_relative", "shell_exec", "socket", "spawn", "system",
    ];
    let flag = match binary {
        "lua" | "perl" | "ruby" => 'e',
        "php" => 'r',
        _ => return None,
    };
    let is_flag = |arg: &String| {
        arg.strip_prefix('-').is_some_and(|flags| {
            flags.to_ascii_lowercase().ends_with(flag) && flags.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
    };
    let at = args.iter().position(is_flag)?;
    let code = args.get(at + 1)?.to_ascii_lowercase();
    // `-rjson`, `-MModule` or `-Ilib` load something before the code. For Lua that is `-l`.
    let loads = args[..at].iter().any(|arg| {
        ["-I", "-M", "-m", "-r"].iter().any(|load| arg.starts_with(load)) || binary == "lua" && arg.starts_with("-l")
    });
    let starts = code.contains('`')
        || code.split(|next: char| !next.is_alphanumeric() && next != '_').any(|word| STARTS.contains(&word));
    Some(if loads || starts { Class::Run } else { Class::Utility })
}

pub(super) fn class(program: &str, binary: &str, args: &[String]) -> Option<Class> {
    let checks_syntax = match binary {
        "bash" | "sh" | "zsh" => args.iter().any(|arg| arg == "-n"),
        "php" => args.iter().any(|arg| arg == "-l"),
        "perl" | "ruby" => args.iter().any(|arg| arg == "-c"),
        _ => false,
    };
    if checks_syntax {
        return Some(Class::Compilation);
    }
    if let Some(class) = inline_code_class(binary, args) {
        return Some(class);
    }
    if let Some(script) = named_script(program, args) {
        return Some(script.class());
    }
    let interprets = interprets(binary);
    if interprets || is_script(program) {
        let entry = if interprets { args.iter().find(|arg| is_script(arg)).map(String::as_str) } else { Some(program) };
        return Some(if entry.is_some_and(is_test_path) { Class::Tests } else { Class::Run });
    }
    if DETACHED.contains(&binary) || EVALUATORS.contains(&binary) {
        return Some(Class::Run);
    }
    if [MODULE_IMPORTS, JOBS, BLOCK_STARTERS].iter().any(|names| names.contains(&binary)) {
        let starts = args.iter().any(|arg| is_script(arg) || arg.ends_with(".psd1") || arg.contains(['/', '\\']));
        return Some(if starts { Class::Run } else { Class::Utility });
    }
    let is_utility = UTILITIES.contains(&binary) || is_network_client(binary);
    if program.contains(['/', '\\']) {
        // A program of the project can have the name of a utility.
        let path = program.to_ascii_lowercase().replace('/', "\\");
        let is_installed = INSTALLED.iter().any(|folder| path.contains(folder));
        return Some(if is_installed && is_utility { Class::Utility } else { Class::Run });
    }
    let is_cmdlet = binary.split_once('-').is_some_and(|(verb, noun)| {
        VERBS.contains(&verb) && !noun.is_empty() && noun.bytes().all(|byte| byte.is_ascii_alphanumeric())
    });
    (is_cmdlet || is_utility).then_some(Class::Utility)
}
