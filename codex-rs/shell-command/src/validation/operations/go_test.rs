//! Owns the options of a Go test run.

use super::super::ValidationExecutionMode;

#[derive(Default)]
pub(in crate::validation) struct GoTestOptions<'a> {
    run: Option<&'a str>,
    bench: Option<&'a str>,
    fuzz: Option<&'a str>,
    list: Option<&'a str>,
    custom_executor: bool,
    uncertain: bool,
    pub(in crate::validation) help: bool,
    dry_run: bool,
    compile_only: bool,
}

impl GoTestOptions<'_> {
    pub(super) fn has_known_execution_envelope(&self) -> bool {
        !self.uncertain && !self.custom_executor
    }

    fn has_fuzz_request(&self) -> bool {
        self.fuzz.is_some_and(|value| !value.is_empty())
    }

    pub(in crate::validation) fn is_benchmark_only(&self) -> bool {
        self.run == Some("^$")
            && self.bench.is_some_and(|value| !value.is_empty())
            && !self.has_fuzz_request()
    }

    pub(in crate::validation) fn mode(&self) -> ValidationExecutionMode {
        use ValidationExecutionMode as Mode;
        if !self.has_known_execution_envelope() {
            Mode::Unknown
        } else if self.help || self.list.is_some_and(|value| !value.is_empty()) {
            Mode::Listing
        } else if self.dry_run {
            Mode::DryRun
        } else if self.compile_only {
            Mode::CompilationOnly
        } else {
            Mode::Execution
        }
    }
}

pub(in crate::validation) fn go_test_options(args: &[String]) -> GoTestOptions<'_> {
    let mut options = GoTestOptions::default();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if !arg.starts_with('-') {
            // Packages can precede or follow known Go test flags.
            continue;
        }
        let raw = arg.strip_prefix("--").unwrap_or(&arg[1..]);
        let (raw, inline) = raw
            .split_once('=')
            .map_or((raw, None), |(flag, value)| (flag, Some(value)));
        let (flag, test_alias) = raw
            .strip_prefix("test.")
            .map_or((raw, false), |name| (name, true));
        match flag {
            // Go's test.* aliases update the same effective flag values.
            "run" | "bench" | "fuzz" | "list" | "benchtime" | "blockprofile"
            | "blockprofilerate" | "count" | "coverprofile" | "cpu" | "cpuprofile"
            | "fuzzminimizetime" | "fuzztime" | "memprofile" | "memprofilerate"
            | "mutexprofile" | "mutexprofilefraction" | "outputdir" | "parallel"
            | "shuffle" | "skip" | "timeout" | "trace" => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    options.uncertain = true;
                    break;
                };
                match flag {
                    "run" => options.run = Some(value),
                    "bench" => options.bench = Some(value),
                    "fuzz" => options.fuzz = Some(value),
                    "list" => options.list = Some(value),
                    _ => {}
                }
            }
            "exec" | "o" | "asmflags" | "buildmode" | "compiler" | "covermode" | "coverpkg"
            | "gcflags" | "gccgoflags" | "installsuffix" | "ldflags" | "mod" | "modfile"
            | "overlay" | "p" | "pgo" | "tags" | "toolexec" if !test_alias => {
                options.custom_executor |= matches!(flag, "exec" | "toolexec");
                if inline.or_else(|| args.next()).is_none() {
                    options.uncertain = true;
                    break;
                }
            }
            "h" | "help" if !test_alias && inline.is_none() => {
                options.help = true;
                break;
            }
            "benchmem" | "failfast" | "fullpath" | "short" | "v" => {}
            "a" | "asan" | "c" | "cover" | "json" | "msan" | "n" | "race" | "trimpath"
            | "work" | "x" if !test_alias => {
                let enabled = match inline {
                    None | Some("1" | "t" | "T" | "TRUE" | "true" | "True") => true,
                    Some("0" | "f" | "F" | "FALSE" | "false" | "False") => false,
                    _ => {
                        options.uncertain = true;
                        break;
                    }
                };
                match flag {
                    "n" => options.dry_run = enabled,
                    "c" => options.compile_only = enabled,
                    _ => {}
                }
            }
            _ => {
                // --, -args and unmodeled flags can forward arguments directly
                // to the test binary. They cannot prove benchmark-only work.
                options.uncertain = true;
                break;
            }
        }
    }
    options
}
