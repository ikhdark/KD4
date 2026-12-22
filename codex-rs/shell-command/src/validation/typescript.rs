//! TypeScript accepts one or two dashes and case-insensitive option names.
//! Keep argv intact for admission; only consume known values for source tracking.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TypeScriptArgument<'a> {
    Source(&'a str),
    NoEmit(bool),
    CompilerOption,
    Project,
    NonCheck,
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
            "project" | "p" => {
                args.next();
                Project
            }
            // String, number and enum options consume even a dash-prefixed value.
            // Knowing their arity does not establish named source inputs.
            "outdir" | "outfile" | "out" | "rootdir" | "tsbuildinfofile" | "declarationdir"
            | "baseurl" | "sourceroot" | "maproot" | "generatetrace" | "generatecpuprofile"
            | "jsx" | "jsxfactory" | "jsxfragmentfactory" | "jsximportsource" | "reactnamespace"
            | "moduleresolution" | "moduledetection" | "importsnotusedasvalues" | "newline"
            | "maxnodemodulejsdepth" | "charset" | "locale" | "ignoredeprecations"
            | "watchfile" | "watchdirectory" | "fallbackpolling" => {
                args.next();
                Unknown
            }
            "noemit" | "strict" | "skiplibcheck" | "allowjs" | "checkjs" | "ignoreconfig"
            | "pretty" | "watch" | "w" | "all" | "clean" | "dry" | "d"
            | "help" | "h" | "?" | "version" | "v" | "init" | "showconfig" | "listfilesonly" => {
                let value = args.next_if(|v| matches!(*v, "true" | "false" | "null"));
                let enabled = value.is_none_or(|v| v == "true");
                match name.as_str() {
                    "noemit" => NoEmit(enabled),
                    "watch" | "w" | "all" | "help" | "h" | "?" | "version" | "v"
                    | "init" | "showconfig" | "listfilesonly" if enabled => NonCheck,
                    "clean" | "dry" | "d" if build && enabled => NonCheck,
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

pub(super) fn is_check(args: &[String]) -> bool {
    let mut check = false;
    for arg in typescript_arguments(args) {
        match arg {
            TypeScriptArgument::NoEmit(true) => check = true,
            TypeScriptArgument::NoEmit(false) | TypeScriptArgument::NonCheck => return false,
            TypeScriptArgument::Source(_)
            | TypeScriptArgument::CompilerOption
            | TypeScriptArgument::Project
            | TypeScriptArgument::Unknown => {}
        }
    }
    check
}
