//! Owns what a check works on, read from its command line, and whether one covers another. An
//! option that nothing is known about has to be the same in both.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;

use codex_shell_command::launch::cargo_words;
use codex_shell_command::launch::is_python_launcher;
use codex_shell_command::launch::node_package_tool;
use codex_shell_command::launch::node_project_option_takes_value;
use codex_shell_command::launch::option_words;
use codex_shell_command::launch::program_name;
use codex_shell_command::launch::pytest_words;
use codex_shell_command::launch::python_module;
use serde::Deserialize;
use serde::Serialize;

/// Tools whose first word is what they do. The words after it are paths.
const WITH_ACTIONS: &[&str] = &[
    "biome", "buf", "composer", "dart", "deno", "dotnet", "dprint", "flutter", "forge", "nest", "ng", "nx",
    "playwright", "rails", "react-scripts", "ruff", "swift", "taplo", "terraform", "tofu", "turbo", "zig",
];

/// Tools whose words all are steps of their work. Without a word they do something else.
const WITH_STEPS: &[&str] = &[
    "gmake", "gradle", "gradlew", "just", "make", "mingw32-make", "mvn", "mvnw", "ninja", "rake", "task",
];

/// Their first word is a script of the package. The words after it go to that script.
const WITH_SCRIPTS: &[&str] = &["bun", "npm", "pnpm", "yarn"];

/// These change what a check prints, how fast it runs or when it stops, never what it finds.
const SHOWS: &[&str] = &[
    "--", "-q", "--quiet", "-s", "--silent", "-v", "-vv", "-vvv", "--verbose", "--no-color", "--no-header",
    "--no-cov", "--disable-warnings", "--cache", "--no-cache", "--nocapture", "--no-capture", "--show-output",
    "--keep-going", "--no-fail-fast", "-x", "--exitfirst", "--bail", "--ff", "--timings", "--locked", "--offline",
    "--frozen", "--no-restore", "--nologo", "--noEmit", "--ci", "-json", "--json", "--no-daemon", "--stacktrace",
    "--no-build", "--info", "--rerun-tasks", "--batch-mode", "-B", "-ntp", "--no-transfer-progress",
    "--no-progress", "--force", "--parallel", "--exit", "--run", "--runInBand", "-i", "--detectOpenHandles",
    "--forceExit", "--passWithNoTests", "--coverage", "--no-coverage", "--no-file-parallelism", "-cover",
    "-failfast", "-benchmem",
    // How a formatter or linter answers, and whether it corrects at once.
    "--check", "--check-only", "--diff", "--dry-run", "-n", "-l", "--list-different", "--verify-no-changes", "--fix",
    "--write", "-w", "--allow-dirty", "--allow-staged", "--allow-no-vcs", "--output-on-failure", "-V", "-VV",
    // It runs again what failed, which is all that such a check left open.
    "--lf", "--last-failed", "--rerun-failed", "--onlyFailures",
];
const SHOWS_WITH_VALUE: &[&str] = &[
    "--format", "--output-format", "--color", "--colors", "--pretty", "--message-format", "-j", "--jobs", "--target-dir", "--test-threads", "--tb",
    "--durations", "--maxfail", "--junitxml", "--junit-xml", "--reporter", "--reporters", "--timeout", "-timeout",
    "-count", "-parallel", "--logger", "--verbosity", "--maxWorkers", "--retries", "--status-level",
    "--final-status-level", "--success-output", "--failure-output", "-coverprofile", "-shuffle", "--console", "--test-reporter",
    "--test-concurrency", "--test-timeout",
];

/// These only add to the work.
const ADDS: &[&str] = &["-race"];

/// These leave work out.
const FILTERS: &[&str] = &["--changed", "--onlyChanged", "-short"];
const FILTERS_WITH_VALUE: &[&str] = &[
    "-k", "-m", "-t", "--testNamePattern", "--testPathPattern", "--filter", "-run", "-skip", "--skip", "-R", "-g",
    "--grep", "-e", "-E", "--filterset", "--tests", "--exclude", "--ignore", "--ignore-glob", "--ignore-path",
    "--deselect", "--partition", "--test-name-pattern", "--test-skip-pattern",
];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
enum Kind {
    Package,
    Target,
    /// Tests by a part of their name.
    Test,
    Path,
}

impl Kind {
    fn contains(self, whole: &str, part: &str) -> bool {
        match self {
            Self::Package | Self::Target => part == whole,
            Self::Test => part.contains(whole),
            Self::Path => {
                // Below a file are its tests, by name or line.
                let below = |rest: &str| rest.is_empty() || rest.starts_with(['/', ':']);
                whole == "." || part.strip_prefix(whole).is_some_and(below)
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Selection {
    /// What the command names. A kind that it does not name is not limited.
    named: BTreeMap<Kind, BTreeSet<String>>,
    /// Options that only add work.
    adds: BTreeSet<String>,
    /// Options that only leave work out.
    leaves_out: BTreeSet<String>,
    /// Any other option can change the result.
    others: BTreeSet<String>,
}

impl Selection {
    fn name(&mut self, kind: Kind, name: impl Into<String>) {
        self.named.entry(kind).or_default().insert(name.into());
    }

    fn covers(&self, earlier: &Self) -> bool {
        self.others == earlier.others
            && self.adds.is_superset(&earlier.adds)
            && self.leaves_out.is_subset(&earlier.leaves_out)
            && self.named.iter().all(|(kind, names)| {
                earlier.named.get(kind).is_some_and(|earlier| {
                    earlier.iter().all(|part| names.iter().any(|whole| kind.contains(whole, part)))
                })
            })
    }
}

/// What one command line asks its tool to do.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Work {
    tool: String,
    action: String,
    /// The code that it works on.
    code: Selection,
    /// What it does with that code, such as running a part of the tests.
    run: Selection,
}

impl Work {
    pub(super) fn of(program: &str, mut args: &[String]) -> Self {
        let mut tool = program_name(program);
        // The same tool, started through its interpreter.
        if is_python_launcher(&tool) && let Some((module, own)) = python_module(args) {
            (tool, args) = (module.to_owned(), own);
        } else if tool == "node" && let Some((name, own)) = node_package_tool(args) {
            (tool, args) = (name, own);
        }
        match tool.as_str() {
            "cargo" | "cargo-real" => Self::cargo(args),
            "go" => Self::go(args),
            "pytest" | "py.test" => Self::pytest(args),
            _ if WITH_SCRIPTS.contains(&tool.as_str()) => Self::script(&tool, args),
            _ => Self::plain(&tool, args),
        }
    }

    /// The words that can only be paths. A bare word can be the value of an option.
    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        let words = self.code.named.get(&Kind::Path).into_iter().flatten();
        words.filter(|word| word.contains(['/', '.']) && !word.contains('='))
            // A file with arguments.
            .map(|word| word.trim_start_matches('@'))
    }

    /// `only_compiled` is set when nothing of the earlier program ran.
    pub(super) fn covers(&self, earlier: &Self, only_compiled: bool) -> bool {
        if self.tool != earlier.tool || !self.code.covers(&earlier.code) {
            return false;
        }
        let same_action = self.action == earlier.action
            || self.tool == "cargo" && self.action == "test" && earlier.action == "nextest";
        same_action && self.run.covers(&earlier.run) || only_compiled && self.compiles_all_it_names()
    }

    fn compiles_all_it_names(&self) -> bool {
        match self.tool.as_str() {
            "cargo" => matches!(self.action.as_str(), "check" | "build" | "clippy" | "test" | "nextest" | "bench"),
            "go" => matches!(self.action.as_str(), "build" | "test" | "vet"),
            "dotnet" => matches!(self.action.as_str(), "build" | "test" | "pack" | "publish"),
            _ => false,
        }
    }

    fn cargo(args: &[String]) -> Self {
        let mut work = Self::new("cargo");
        let mut parts = args.splitn(2, |arg| arg == "--");
        for (word, value) in cargo_words(parts.next().unwrap_or_default()) {
            let code = &mut work.code;
            match (word, value) {
                ("-p" | "--package", Some(package)) => code.name(Kind::Package, package),
                ("--test" | "--bin" | "--example" | "--bench", Some(name)) => {
                    code.name(Kind::Target, format!("{word}={name}"));
                }
                ("--lib" | "--bins" | "--doc", _) => code.name(Kind::Target, word),
                ("--tests" | "--examples" | "--benches", _) => {
                    code.adds.insert(word.to_owned());
                }
                ("--all-targets", _) => {
                    code.adds.extend(["--tests", "--examples", "--benches"].map(str::to_owned));
                }
                ("--exclude", Some(package)) => {
                    code.leaves_out.insert(package.to_owned());
                }
                // The manifest is part of the place.
                ("--workspace" | "--all" | "--no-run" | "--manifest-path", _) => {}
                _ if word.starts_with(['-', '+']) => work.option(word, value),
                ("run", _) if work.action == "nextest" => {}
                ("c", _) if work.action.is_empty() => work.action.push_str("check"),
                ("b", _) if work.action.is_empty() => work.action.push_str("build"),
                ("t", _) if work.action.is_empty() => work.action.push_str("test"),
                _ if work.action.is_empty() => work.action.push_str(word),
                _ => work.run.name(Kind::Test, word),
            }
        }
        let is_test = matches!(work.action.as_str(), "test" | "nextest" | "bench");
        if is_test {
            // It builds these without being asked to.
            work.code.adds.extend(["--tests", "--examples"].map(str::to_owned));
        }
        for (word, value) in words(parts.next().unwrap_or_default()) {
            if is_test && !word.starts_with('-') {
                work.run.name(Kind::Test, word);
            } else {
                work.option_of_run(word, value);
            }
        }
        work
    }

    fn go(args: &[String]) -> Self {
        let mut work = Self::new("go");
        for (word, value) in option_words(args, |flag| takes_value(flag) || matches!(flag, "-tags" | "-o" | "-C")) {
            if word == "-C" {
                // The folder is part of the place.
            } else if word.starts_with('-') {
                work.option(word, value);
            } else if work.action.is_empty() {
                work.action.push_str(word);
            } else if let Some(folder) = word.strip_suffix("...") {
                work.code.name(Kind::Path, path(folder));
            } else {
                // Without the dots the packages below are left out.
                work.code.name(Kind::Path, format!("{}/.", path(word)));
            }
        }
        if work.code.named.is_empty() {
            work.code.name(Kind::Path, "./.");
        }
        work
    }

    fn pytest(args: &[String]) -> Self {
        let mut work = Self::new("pytest");
        for (word, value) in pytest_words(args) {
            // Plugins, workers, the final summary and coverage reports.
            let shows = matches!(word, "-p" | "-n") || word.starts_with("-r") || word.starts_with("--cov");
            if !word.starts_with('-') {
                work.code.name(Kind::Path, path(word));
            } else if !shows {
                work.option(word, value);
            }
        }
        work
    }

    /// `npm test`, `npm t` and `npm run test` are one script.
    fn script(tool: &str, args: &[String]) -> Self {
        let mut work = Self::new(tool);
        let own = args.iter().position(|arg| arg == "--").unwrap_or(args.len());
        let of_package = option_words(&args[..own], |flag| {
            folder_options(tool).contains(&flag) || node_project_option_takes_value(tool, flag) || takes_value(flag)
        });
        for (word, value) in of_package {
            // npm reads its options behind the script's name too.
            let is_own = work.action.is_empty() || tool == "npm";
            match (word, value) {
                (_, Some(_)) if is_own && folder_options(tool).contains(&word) => {}
                ("-w" | "--workspace" | "-F" | "--filter", Some(package)) if is_own => {
                    work.code.others.insert(format!("package={package}"));
                }
                _ if word.starts_with('-') => work.option(word, value),
                ("run" | "run-script", _) if work.action.is_empty() => {}
                ("t" | "tst", _) if work.action.is_empty() => work.action.push_str("test"),
                _ if work.action.is_empty() => work.action.push_str(word),
                _ => work.code.name(Kind::Path, path(word)),
            }
        }
        for (word, value) in words(&args[own..]) {
            if word.starts_with('-') {
                work.option(word, value);
            } else {
                work.code.name(Kind::Path, path(word));
            }
        }
        work
    }

    fn plain(tool: &str, args: &[String]) -> Self {
        let mut work = Self::new(tool);
        let has_steps = WITH_STEPS.contains(&tool);
        let is_typescript = matches!(tool, "tsc" | "vue-tsc");
        let mut names_action = WITH_ACTIONS.contains(&tool);
        let mut is_first = true;
        let names_folder = |flag: &str| folder_options(tool).contains(&flag);
        let names_project = |flag: &str| is_typescript && matches!(flag, "-p" | "--project");
        for (word, value) in option_words(args, |flag| names_folder(flag) || names_project(flag) || takes_value(flag)) {
            let is_default = |project: &str| matches!(path(project).as_str(), "." | "tsconfig.json");
            if names_folder(word) || names_project(word) && value.is_some_and(is_default) {
                // The folder is part of the place, and the compiler reads that project without being told.
                continue;
            }
            // Rust's tools name their toolchain with a plus.
            if word.starts_with(['-', '+']) {
                work.option(word, value);
                continue;
            }
            // `vitest run src` and `unittest discover` do what the tool does without it.
            let starts = std::mem::take(&mut is_first)
                && (matches!(word, "run" | "run-script") || tool == "unittest" && word == "discover");
            if starts {
                continue;
            }
            if has_steps || std::mem::take(&mut names_action) {
                work.action.push_str(word);
                work.action.push(' ');
            } else if tool == "unittest" && !word.ends_with(".py") {
                // It names packages, classes and methods with dots.
                work.code.name(Kind::Path, path(&word.replace('.', "/")));
            } else {
                work.code.name(Kind::Path, path(word));
            }
        }
        work.action.truncate(work.action.trim_end().len());
        work
    }

    fn new(tool: &str) -> Self {
        Self {
            tool: tool.to_owned(),
            action: String::new(),
            code: Selection::default(),
            run: Selection::default(),
        }
    }

    /// An option that can change how the code is built.
    fn option(&mut self, option: &str, value: Option<&str>) {
        self.option_in(option, value, |work| &mut work.code.others);
    }

    /// An option behind `--`, which cannot.
    fn option_of_run(&mut self, option: &str, value: Option<&str>) {
        self.option_in(option, value, |work| &mut work.run.others);
    }

    fn option_in(
        &mut self,
        option: &str,
        value: Option<&str>,
        others: fn(&mut Self) -> &mut BTreeSet<String>,
    ) {
        let written = value.map_or_else(|| option.to_owned(), |value| format!("{option}={value}"));
        if FILTERS.contains(&option) || FILTERS_WITH_VALUE.contains(&option) {
            self.run.leaves_out.insert(written);
        } else if ADDS.contains(&option) {
            self.code.adds.insert(written);
        } else if !SHOWS.contains(&option) && !SHOWS_WITH_VALUE.contains(&option) {
            others(self).insert(written);
        }
    }
}

/// The options with which a tool names the folder that it works in.
fn folder_options(tool: &str) -> &'static [&'static str] {
    match tool {
        "npm" => &["--prefix"],
        "pnpm" => &["--dir", "-C"],
        "yarn" | "bun" => &["--cwd"],
        "go" => &["-C"],
        "gmake" | "make" | "mingw32-make" | "ninja" => &["-C", "--directory"],
        _ => &[],
    }
}

/// The folder that a command line names for its work, instead of the one that it starts in.
pub(super) fn own_folder<'a>(program: &str, args: &'a [String]) -> Option<&'a Path> {
    let tool = program_name(program);
    let own = args.split(|arg| arg == "--").next().unwrap_or_default();
    if matches!(tool.as_str(), "cargo" | "cargo-real") {
        let manifest = cargo_words(own).find_map(|(word, value)| value.filter(|_| word == "--manifest-path"))?;
        return Path::new(manifest).parent();
    }
    let options = folder_options(&tool);
    let mut words = option_words(own, |flag| options.contains(&flag) || takes_value(flag));
    words.find_map(|(word, value)| value.filter(|_| options.contains(&word))).map(Path::new)
}

fn takes_value(option: &str) -> bool {
    SHOWS_WITH_VALUE.contains(&option) || FILTERS_WITH_VALUE.contains(&option)
}

fn words(args: &[String]) -> impl Iterator<Item = (&str, Option<&str>)> {
    option_words(args, takes_value)
}

/// One spelling for a path, whatever its slashes and case.
fn path(word: &str) -> String {
    let path = word.replace('\\', "/").to_lowercase();
    let path = path.trim_start_matches("./").trim_end_matches('/');
    if path.is_empty() { ".".to_owned() } else { path.to_owned() }
}
