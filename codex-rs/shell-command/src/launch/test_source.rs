//! Recognizes test source by the declarations that test runners collect. Ordinary code that only
//! has "test" in its names is not test source.
use super::source::{Syntax, mask, pattern};
use regex::Regex;

/// How a language declares tests.
struct Rule {
    syntax: Syntax,
    /// The group `support` matches what holds or serves tests without being one. The group
    /// `collected` matches what is a test only in a file that a runner collects.
    declarations: Option<&'static Regex>,
    /// What makes a file one of those: its name, or a framework that its text names.
    collected_name: Option<&'static Regex>,
    framework: Option<&'static Regex>,
}

macro_rules! rule {
    ($syntax:ident, $declarations:expr) => {
        Rule {
            syntax: Syntax::$syntax,
            declarations: pattern!($declarations),
            collected_name: None,
            framework: None,
        }
    };
    ($syntax:ident, $declarations:expr, $collected_name:expr $(, $framework:expr)?) => {
        Rule {
            syntax: Syntax::$syntax,
            declarations: pattern!($declarations),
            collected_name: pattern!($collected_name),
            framework: [$(pattern!($framework),)? None][0],
        }
    };
}

/// A title and what follows it, as `test` and `describe` take them.
macro_rules! title_argument {
    () => { r#"\(\s*["'`]\s*["'`]\s*(?:\+[^,;]*)?,"# };
}

/// A function literal among the arguments after the title, also inside a wrapper such as
/// `fakeAsync(`. Dart writes one without an arrow.
macro_rules! function_argument {
    () => {
        concat!(
            r"\s*(?:[^;()]*,\s*)?(?:[\w.]+\s*\(\s*(?:[^;()]*,\s*)?)*(?:async\b\s*)?",
            r"(?:function\b|\w+\s*=>|\([^()]*\)\s*(?:(?::[^;(){}=]*)?=>|(?:async\b\*?\s*)?\{))",
        )
    };
}

/// Modifiers between a JavaScript test function and its arguments.
macro_rules! modifiers {
    () => {
        r"(?:\s*\.\s*(?:only|skip|todo|fixme|fails?|failing|concurrent|sequential|serial|parallel|(?:skipIf|runIf|if)\s*\([^()]*\)))*"
    };
}

fn rule_for(path: &str) -> Option<Rule> {
    Some(match path.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
        "rs" => rule!(Rust,
            r"#\s*\[\s*(?:(?P<support>cfg\s*\(\s*test\s*\))|(?:\w+\s*::\s*)*(?:test|rstest|test_case|wasm_bindgen_test)\b)",
            r"(?:^|[/\\])tests\.rs$|_tests?\.rs$"),
        "py" | "pyw" => rule!(Python,
            concat!(
                r"(?m)^[ \t]*(?:",
                r"(?P<support>@(?:pytest\s*\.|unittest\s*\.\s*skip\b|(?:unittest\s*\.\s*)?(?:skipIf|skipUnless|expectedFailure)\b)|class\s+\w+\s*\([^()]*\b(?:IsolatedAsyncio)?TestCase\b)",
                r"|(?P<collected>(?:async\s+)?def\s+test\w*))",
            ),
            r"(?:^|[/\\])(?:tests?(?:_[^/\\]*)?[/\\][^/\\]*|test_[^/\\]*|tests|[^/\\]*_test|conftest)\.pyw?$",
            r"(?m)^[ \t]*(?:import|from)\s+(?:pytest|unittest|hypothesis)\b"),
        "go" => rule!(CFamily,
            concat!(
                r"\bfunc\s*(?:(?:Test|Fuzz)\w*\s*\(\s*\w+\s+\*\s*testing\s*\.\s*[TFM]\b",
                r"|(?P<collected>(?:\([^()]*\)\s*Test|Example)\w*\s*\(\s*\)))",
            ),
            r"_test\.go$",
            r#""testing""#),
        "java" | "kt" | "kts" | "scala" | "groovy" => rule!(CFamily,
            r"@\s*(?:\w+\s*\.\s*)*(?:(?P<support>Testable)|Test|ParameterizedTest|RepeatedTest|TestFactory|TestTemplate|Theory)\b",
            r"Tests?\.\w+$"),
        "swift" => rule!(CFamily,
            r"@\s*(?:(?P<support>Suite)|Test)\b|(?P<collected>\bfunc\s+test\w*\s*\(\s*\))",
            r"Tests?\.swift$",
            r"\bimport\s+XCTest\b"),
        "cs" => rule!(CFamily,
            concat!(
                r"(?m)(?:^|[;{}\]])\s*\[\s*(?:[\w.]+(?:\s*\([^()]*\))?\s*,\s*)*(?:\w+\s*\.\s*)*",
                r"(?:(?P<support>TestClass|TestFixture)|Fact|Theory|Test|TestCase|TestCaseSource|TestMethod|DataTestMethod)(?:Attribute)?\s*[\](,]",
            ),
            r"Tests?\.cs$"),
        "fs" | "fsx" => rule!(CFamily,
            r"\[<\s*(?:\w+\s*\.\s*)*(?:(?P<support>TestClass|TestFixture)|Fact|Theory|Test|TestCase|TestCaseSource|TestMethod)(?:Attribute)?\s*[>(;]"),
        "vb" => rule!(VisualBasic,
            r"(?m)^[ \t]*<\s*(?:\w+\s*\.\s*)*(?:(?P<support>TestClass|TestFixture)|Fact|Theory|Test|TestCase|TestCaseSource|TestMethod|DataTestMethod)(?:Attribute)?\s*[>(,]"),
        "js" | "ts" | "jsx" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte" | "dart" => rule!(JavaScript,
            concat!(
                r"(?m)(?:^|[;{}():,=>])\s*(?:await\s+)?(?:",
                r"(?:Deno|Bun|QUnit)\s*\.\s*test\s*[.(]",
                r"|[fx]?(?:test|it)", modifiers!(), r"\s*\.\s*(?:each|for)\s*[(`<]",
                r"|(?:[fx]?(?:test|it)|specify|testWidgets)", modifiers!(), r"\s*(?:<[^;()]+>\s*)?", title_argument!(),
                function_argument!(),
                r"|(?P<support>[fx]?(?:test|it)\s*\.\s*(?:describe|step|use|extend|(?:before|after)\w*)\s*[.(]",
                r"|(?:[fx]?describe|suite)", modifiers!(), r"\s*(?:\.\s*each\s*[(`<]|", title_argument!(), function_argument!(), r"))",
                r"|(?P<collected>(?:[fx]?(?:test|it)|specify|testWidgets)", modifiers!(), r"\s*(?:<[^;()]+>\s*)?", title_argument!(),
                r"|(?:[fx]?(?:test|it|describe)|suite)", modifiers!(),
                r"\s*\([^;{}()]*,\s*(?:async\b\s*)?(?:function\b|\([^()]*\)\s*=>|\w+\s*=>)))",
            ),
            r"[/\\]__tests__[/\\]|(?:^|[/\\._-])(?:tests?|spec|e2e|cy)\.\w+$",
            r#"["'](?:vitest|@jest/globals|node:test|bun:test|@playwright/test|mocha|ava|uvu)["']"#),
        "cpp" | "cc" | "cxx" | "c" | "h" | "hpp" | "mm" | "m" => rule!(CFamily,
            r"(?m)^[ \t]*(?:TEST|TEST_F|TEST_P|TYPED_TEST|TYPED_TEST_P|TEST_CASE|TEST_CASE_METHOD|SCENARIO|BOOST_(?:AUTO_|FIXTURE_)?TEST_CASE|TEST_METHOD)\s*\([^;{}]*\)\s*\{"),
        "ps1" | "psm1" => rule!(PowerShell,
            r#"(?im)(?:^|[;{}])\s*(?:(?P<support>Describe|Context)|It)\s+['"$-]"#,
            r"(?i)\.tests\.ps1$"),
        "rb" => rule!(Ruby,
            concat!(
                r"(?m)^[ \t]*(?:(?P<support>(?:RSpec\s*\.\s*)?(?:describe|context)\b[^\n]*\bdo\b)",
                r#"|(?:it|specify|test)\s*\(?\s*['"][^\n]*(?:\bdo\b|\{)"#,
                r"|(?P<collected>def\s+test_))",
            ),
            r"(?:^|[/\\])(?:test_[^/\\]*|[^/\\]*_test)\.rb$",
            r"\b(?:Minitest|TestCase|Test::Unit)\b"),
        "php" => rule!(CFamily,
            concat!(
                r"(?m)#\[\s*(?:[\\\w]+\\)?Test\b",
                r#"|(?:^|[;{}])\s*(?:(?P<support>describe)|test|it)\s*\(\s*['"]\s*['"]\s*,\s*(?:static\s+)?(?:function|fn)\b"#,
                r"|(?P<collected>\bfunction\s+test\w*\s*\()",
            ),
            r"Test\.php$",
            r"\b(?:TestCase|PHPUnit)\b"),
        "ex" | "exs" => rule!(Elixir, r#"(?m)^[ \t]*(?:(?P<support>describe)|test)\s*(?:\(\s*)?""#),
        "bats" => rule!(Script, r"(?m)^[ \t]*@test\b"),
        _ => return None,
    })
}

/// Whether a source file is a test, by its name or by a folder in the path. In an absolute path
/// only the two nearest folders say so: the others can lie above the project.
pub fn is_test_path(path: &str) -> bool {
    const FOLDERS: &[&str] = &["test", "tests", "__tests__", "spec", "specs", "e2e"];
    let mut parts = path.rsplit(['/', '\\']);
    let name = parts.next().unwrap_or(path);
    let is_absolute = path.starts_with(['/', '\\']) || path.starts_with("file:") || path.get(1..2) == Some(":");
    let mut folders = parts.take(if is_absolute { 2 } else { usize::MAX });
    rule_for(name).and_then(|rule| rule.collected_name).is_some_and(|pattern| pattern.is_match(name))
        || folders.any(|folder| FOLDERS.contains(&folder.to_ascii_lowercase().as_str()) || names_test_project(folder))
}

/// `Parser.Tests`, as a folder or as the program that is built from it.
pub(super) fn names_test_project(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let name = [".dll", ".exe"].iter().find_map(|end| name.strip_suffix(end)).unwrap_or(&name);
    name.ends_with(".tests") || name.ends_with(".test")
}

/// How much test source a file, or a whole change, holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TestMarkers {
    tests: usize,
    /// Groups, fixtures and test-only modules.
    support: usize,
}

impl TestMarkers {
    pub fn in_source(path: &str, source: &str) -> Self {
        let mut markers = Self::default();
        let Some(rule) = rule_for(path) else { return markers; };
        let Some(declarations) = rule.declarations else { return markers; };
        let is_collected = rule.collected_name.is_some_and(|name| name.is_match(path))
            || rule.framework.is_some_and(|framework| framework.is_match(source));
        for found in declarations.captures_iter(&mask(source, rule.syntax)) {
            if found.name("support").is_some() {
                markers.support += 1;
            } else if is_collected || found.name("collected").is_none() {
                markers.tests += 1;
            }
        }
        markers
    }

    /// Whether a change from `before` to these adds tests. Moving or splitting tests can need
    /// another group around them, so support counts only where there is no test beside it.
    pub fn add_tests_to(self, before: Self) -> bool {
        if self.tests == 0 { self.support > before.support } else { self.tests > before.tests }
    }
}

impl std::ops::AddAssign for TestMarkers {
    fn add_assign(&mut self, other: Self) {
        self.tests += other.tests;
        self.support += other.support;
    }
}

/// Test source that a command saves literally.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TestSourceWrite {
    pub path: String,
    pub source: String,
    /// The text joins what the file holds instead of replacing it.
    pub appends: bool,
}

/// The test source that a PowerShell file cmdlet saves, wherever its options stand. The text can
/// come from `before`, the command in front of it. A computed path cannot be judged.
pub(super) fn written_test_source(
    command: &[String],
    before: Option<&[String]>,
) -> Option<TestSourceWrite> {
    let (program, args) = command.split_first()?;
    let mut appends = match program.to_ascii_lowercase().as_str() {
        "set-content" | "sc" | "out-file" | "new-item" | "ni" => false,
        "add-content" | "ac" => true,
        _ => return None,
    };
    let (mut path, mut name, mut lines, mut positional) = (None, None, Vec::new(), Vec::new());
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let option = arg.strip_prefix('-')
            .filter(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphabetic()));
        match option.map(str::to_ascii_lowercase).as_deref() {
            Some("path" | "literalpath" | "filepath") => path = args.next(),
            Some("name") => name = args.next(),
            Some("value" | "inputobject") => lines.extend(args.next()),
            Some("append") => appends = true,
            Some("force" | "nonewline" | "passthru" | "asbytestream" | "noclobber") => {}
            Some(_) => { args.next(); }
            None => positional.push(arg),
        }
    }
    let mut positional = positional.into_iter();
    let path = match (path.or_else(|| positional.next()), name) {
        (Some(folder), Some(name)) => format!("{folder}/{name}"),
        (path, name) => path.or(name)?.to_owned(),
    };
    // The parser lists the elements of an array one by one.
    lines.extend(positional);
    if lines.is_empty()
        && let Some([program, text @ ..]) = before
        && matches!(program.to_ascii_lowercase().as_str(), "write-output" | "write" | "echo")
    {
        lines.extend(text.iter().map(String::as_str));
    }
    let source = lines.join("\n");
    (!path.contains('$')
        && !path.starts_with('(')
        && TestMarkers::in_source(&path, &source).add_tests_to(TestMarkers::default()))
    .then_some(TestSourceWrite { path, source, appends })
}
