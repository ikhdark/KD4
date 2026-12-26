//! TypeScript accepts one or two dashes and case-insensitive option names.
//! Keep argv intact for admission; only consume known values for source tracking.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TypeScriptArgument<'a> {
    Source(&'a str),
    NoEmit(bool),
    CompilerOption,
    Project(&'a str),
    AllowJs(bool),
    CheckJs(bool),
    NoResolve(bool),
    IgnoreConfig(bool),
    NonCheck,
    /// An informational, setup or dry-run mode that does not compile.
    NonExecuting,
    Unknown,
}

fn option_name(arg: &str) -> Option<&str> {
    arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))
}

pub fn typescript_arguments(args: &[String]) -> impl Iterator<Item = TypeScriptArgument<'_>> {
    // -d means declaration normally, but dry-run in the build CLI.
    let build = args.first().and_then(|arg| option_name(arg))
        .is_some_and(|name| name.eq_ignore_ascii_case("build") || name.eq_ignore_ascii_case("b"));
    let mut args = args.iter().map(String::as_str).peekable();
    std::iter::from_fn(move || {
        use TypeScriptArgument::*;
        let arg = args.next()?;
        let Some(name) = option_name(arg) else {
            // A response file can supply or override any compiler option.
            return Some(if arg.starts_with('@') { NonCheck } else { Source(arg) });
        };
        let name = name.to_ascii_lowercase();
        Some(match name.as_str() {
            "" => NonCheck,
            "target" | "t" | "module" | "m" => match args.next() {
                Some(value) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric()) => CompilerOption,
                _ => Unknown,
            },
            "project" | "p" => match args.next() {
                Some(path) if !path.is_empty() && !path.starts_with('-') => Project(path),
                _ => Unknown,
            },
            // String, number and enum options consume even a dash-prefixed value.
            // Never interpret that value as another switch or a source operand.
            "outdir" | "outfile" | "out" | "rootdir" | "tsbuildinfofile" | "declarationdir"
            | "baseurl" | "sourceroot" | "maproot" | "generatetrace" | "generatecpuprofile"
            | "jsx" | "jsxfactory" | "jsxfragmentfactory" | "jsximportsource" | "reactnamespace"
            | "moduleresolution" | "moduledetection" | "importsnotusedasvalues" | "newline"
            | "maxnodemodulejsdepth" | "charset" | "locale" | "ignoredeprecations"
            | "watchfile" | "watchdirectory" | "fallbackpolling" | "lib" | "types" | "typeroots" => {
                match args.next() {
                    Some(value) if !value.is_empty() && !value.starts_with('-') => CompilerOption,
                    _ => Unknown,
                }
            }
            "noresolve" | "esmoduleinterop" | "allowimportingtsextensions" | "resolvejsonmodule"
            | "isolatedmodules" | "verbatimmodulesyntax" | "strictnullchecks" | "noimplicitany"
            | "incremental" | "declaration" | "allowsyntheticdefaultimports" | "skipdefaultlibcheck"
            | "noerrortruncation" | "noemitonerror" | "forceconsistentcasinginfilenames"
            | "noemit" | "strict" | "skiplibcheck" | "allowjs" | "checkjs" | "ignoreconfig"
            | "pretty" | "watch" | "w" | "all" | "clean" | "dry" | "d"
            | "help" | "h" | "?" | "version" | "v" | "init" | "showconfig" | "listfilesonly" => {
                let value = args.next_if(|v| matches!(*v, "true" | "false" | "null"));
                let enabled = value.is_none_or(|v| v == "true");
                match name.as_str() {
                    "noemit" => NoEmit(enabled),
                    "allowjs" => AllowJs(enabled),
                    "checkjs" => CheckJs(enabled),
                    "noresolve" => NoResolve(enabled),
                    "ignoreconfig" => IgnoreConfig(enabled),
                    "watch" | "w" if enabled => NonCheck,
                    "all" | "help" | "h" | "?" | "version" | "v"
                    | "init" | "showconfig" | "listfilesonly" if enabled => NonExecuting,
                    "clean" | "dry" | "d" if build && enabled => NonExecuting,
                    "d" | "clean" if !build => Unknown,
                    "dry" if !build => NonCheck,
                    _ => CompilerOption,
                }
            }
            "check=false" | "list-different=false" | "noemit=false" | "noemit=null" => NonCheck,
            _ => {
                let flag = name.split_once('=').map_or(name.as_str(), |(flag, _)| flag);
                if matches!(flag, "w" | "?" | "all") || super::static_checks::NON_CHECK_FLAGS.iter()
                    .any(|other| other.trim_start_matches('-').eq_ignore_ascii_case(flag))
                {
                    NonCheck
                } else {
                    Unknown
                }
            }
        })
    })
}

/// Admission only: watch and other receipt-ineligible options do not
/// neutralize an explicit no-emit check. The last no-emit flag wins.
pub(super) fn runs_type_check_only(args: &[String]) -> bool {
    let mut check = false;
    for arg in typescript_arguments(args) {
        match arg {
            TypeScriptArgument::NoEmit(value) => check = value,
            TypeScriptArgument::NonExecuting => return false,
            _ => {}
        }
    }
    check
}

pub(super) fn is_check(args: &[String]) -> bool {
    let mut check = false;
    for arg in typescript_arguments(args) {
        match arg {
            TypeScriptArgument::NoEmit(true) => check = true,
            TypeScriptArgument::NoEmit(false) | TypeScriptArgument::NonCheck | TypeScriptArgument::NonExecuting => return false,
            TypeScriptArgument::Source(_)
            | TypeScriptArgument::CompilerOption
            | TypeScriptArgument::Project(_)
            | TypeScriptArgument::AllowJs(_)
            | TypeScriptArgument::CheckJs(_)
            | TypeScriptArgument::IgnoreConfig(_)
            | TypeScriptArgument::NoResolve(_)
            | TypeScriptArgument::Unknown => {}
        }
    }
    check
}

/// Only leading comment trivia can contain TypeScript path directives.
/// Unlike module specifiers these paths need no "./" prefix.
pub fn typescript_references(mut source: &str) -> Vec<&str> {
    use std::sync::LazyLock;
    static DIRECTIVE: LazyLock<Result<regex::Regex, regex::Error>> = LazyLock::new(||
        regex::Regex::new(r#"^///\s*<reference\s+path\s*=\s*(?:"([^"]+)"|'([^']+)')[^>]*?/>"#));
    let Ok(pattern) = &*DIRECTIVE else { return Vec::new(); };
    let mut paths = Vec::new();
    source = source.trim_start_matches('\u{feff}');
    loop {
        source = source.trim_start();
        if source.starts_with("//") || source.starts_with("#!") {
            let (line, rest) = source.split_once(['\n', '\r']).unwrap_or((source, ""));
            if let Some(captures) = pattern.captures(line)
                && let Some(path) = captures.get(1).or_else(|| captures.get(2))
            {
                paths.push(path.as_str());
            }
            source = rest;
        } else if let Some(comment) = source.strip_prefix("/*")
            && let Some((_, rest)) = comment.split_once("*/")
        {
            source = rest;
        } else {
            return paths;
        }
    }
}

/// Static imports, export-from, side-effect imports, import() and require().
/// Recover literal spelling from the source, not the masked code or a comment.
pub fn typescript_imports(source: &str) -> Vec<&str> {
    use super::source::{Syntax, mask};
    use regex::Regex;
    use std::sync::LazyLock;

    static IMPORT: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(||
        Regex::new(r#"\b(?:from|import|(?:import|require)\s*\()\s*["']\s*["']"#));
    let Ok(pattern) = &*IMPORT else { return Vec::new(); };
    let code = mask(source, Syntax::JavaScript);
    pattern.find_iter(&code).filter_map(|item| {
        let quote = item.start() + item.as_str().find(['"', '\''])?;
        let path = &source[quote + 1..item.end() - 1];
        (!path.is_empty() && !path.contains(['\\', '\n', '\r'])).then_some(path)
    }).collect()
}

/// tsconfig accepts a BOM, comments and trailing commas. Preserve strings.
pub fn typescript_config(text: &str) -> Option<serde_json::Value> {
    use super::source::{Syntax, mask};

    let text = text.trim_start_matches('\u{feff}');
    if let Ok(value) = serde_json::from_str(text) { return Some(value); }
    let mut json = mask(text, Syntax::Json).into_bytes();
    let code = mask(text, Syntax::JavaScript);
    for (index, _) in code.match_indices(',') {
        if code[index + 1..].trim_start().starts_with(['}', ']']) { json[index] = b' '; }
    }
    serde_json::from_slice(&json).ok()
}
