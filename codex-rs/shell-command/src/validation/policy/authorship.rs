//! Authorship is a source change, not a line prefix or a filename. Compare
//! declaration bodies against the verified preimage, including multiplicity.
use super::super::source::{Syntax, mask};
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(Clone, Copy)]
enum Boundary {
    Braces,
    Invocation,
    Indentation,
    FSharp,
    VisualBasic,
    Ruby,
    Elixir,
}

fn rules(path: &str) -> Option<(Syntax, Boundary, &'static Result<Regex, regex::Error>)> {
    macro_rules! rule {
        ($syntax:ident, $end:ident, $pattern:literal) => {{
            static PATTERN: LazyLock<Result<Regex, regex::Error>> =
                LazyLock::new(|| Regex::new($pattern));
            (Syntax::$syntax, Boundary::$end, &*PATTERN)
        }};
    }
    Some(match path.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
        "rs" => rule!(Rust, Braces,
            r"#\s*\[\s*(?:(?:\w+\s*::\s*)*(?:test|rstest|test_case|wasm_bindgen_test)\b|cfg\s*\(\s*test\s*\))"),
        "py" | "pyw" => rule!(Python, Indentation,
            r"(?m)^[ \t]*(?:@(?:pytest\s*\.|(?:unittest\s*\.\s*)?(?:skip|skipIf|skipUnless|expectedFailure)\b)|(?:async\s+)?def\s+test\w*|class\s+\w+\s*\(\s*(?:\w+\s*\.\s*)*(?:IsolatedAsyncio)?TestCase\b)"),
        "go" => rule!(CFamily, Braces, r"\bfunc\s+(?:Test|Fuzz|Example)\w*"),
        "java" | "kt" | "kts" | "scala" | "groovy" | "swift" => rule!(CFamily, Braces,
            r"@\s*(?:\w+\s*\.\s*)*(?:Test|ParameterizedTest|RepeatedTest|TestFactory|TestTemplate|Theory|Testable)\b|\bfunc\s+test\w*\s*\("),
        extension @ ("cs" | "fs" | "vb") => {
            let (syntax, boundary) = match extension {
                "fs" => (Syntax::CFamily, Boundary::FSharp),
                "vb" => (Syntax::VisualBasic, Boundary::VisualBasic),
                _ => (Syntax::CFamily, Boundary::Braces),
            };
            static ATTRIBUTE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
                Regex::new(r"(?:\[|<)\s*(?:\w+\s*\.\s*)*(?:Fact|Theory|Test|TestCase|TestCaseSource|TestMethod|DataTestMethod|TestClass|TestFixture)(?:Attribute)?\b")
            });
            (syntax, boundary, &*ATTRIBUTE)
        }
        "js" | "ts" | "jsx" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte" | "dart" => rule!(JavaScript, Invocation,
            r"(?m)(?:^|[;{}(:,=>])\s*(?:await\s+)?(?:(?:Deno|Bun|QUnit|Jest|vitest|suite)\s*\.\s*)?(?:[fx]?(?:test|it|describe)|suite|specify|testWidgets)(?:\s*\.\s*\w+)*\s*(?:<[^;()]+>\s*)?\("),
        "cpp" | "cc" | "cxx" | "c" | "h" | "hpp" | "mm" | "m" => rule!(CFamily, Braces,
            r"\b(?:TEST|TEST_F|TEST_P|TYPED_TEST|TYPED_TEST_P|TEST_CASE|TEST_CASE_METHOD|SCENARIO|BOOST_(?:AUTO_|FIXTURE_)?TEST_CASE|TEST_METHOD)\s*\("),
        "ps1" | "psm1" => rule!(PowerShell, Braces,
            r#"(?im)(?:^|[;{}])\s*(?:Describe|Context|It)\s+['"$-]"#),
        "rb" => rule!(Ruby, Ruby,
            r#"(?m)^[ \t]*(?:(?:RSpec\s*\.\s*)?(?:describe|context|it|specify|test)\s*['"(]|def\s+test_)"#),
        "php" => rule!(CFamily, Braces,
            r"\bfunction\s+test\w*\s*\(|#\[\s*(?:[\\\w]+\\)?Test\b"),
        "ex" | "exs" => rule!(Elixir, Elixir, r#"(?m)^[ \t]*(?:test|describe)\s*(?:\(\s*)?""#),
        "bats" => rule!(Script, Braces, r"(?m)^[ \t]*@test\b"),
        _ => return None,
    })
}

fn end_of_declaration(code: &str, start: usize, boundary: Boundary) -> usize {
    let tail = &code[start..];
    match boundary {
        Boundary::Ruby | Boundary::Elixir => {
            // Strings and comments are masked at their original byte offsets.
            // Neither language requires indentation. Elixir "do:" and Ruby
            // postfix conditionals do not introduce an end-delimited scope.
            static TOKENS: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
                Regex::new(r"\b(?:def|do|fn|if|unless|case|begin|while|until|for|class|module|end)\b|[(){}\[\]]")
            });
            let Ok(tokens) = &*TOKENS else { return code.len(); };
            let ruby = matches!(boundary, Boundary::Ruby);
            let mut depth = 0usize;
            let mut arguments = 0usize;
            let mut braces = 0usize;
            let mut brace_body = false;
            let mut loop_header = false;
            let mut previous = 0;
            for token in tokens.find_iter(tail) {
                let gap = &tail[previous..token.start()];
                if gap.contains(['\n', ';']) {
                    let before_break = gap.split(['\n', ';']).next().unwrap_or_default().trim_end();
                    let continued = before_break.ends_with([',', '\\'])
                        || (token.as_str() == "do" && gap.rsplit_once('\n')
                            .is_some_and(|(_, after)| after.trim().is_empty()));
                    if depth == 0 && braces == 0 && arguments == 0 && !continued {
                        return end_of_declaration(code, start, Boundary::Indentation);
                    }
                    loop_header = false;
                }
                previous = token.end();
                let prefix = &tail[..token.start()];
                if token.as_str().as_bytes()[0].is_ascii_alphabetic()
                    && (prefix.ends_with(['.', ':', '/']) || tail[token.end()..].starts_with(':'))
                {
                    continue;
                }
                match token.as_str() {
                    "(" | "[" => arguments += 1,
                    ")" | "]" => arguments = arguments.saturating_sub(1),
                    "{" => {
                        // Metadata hashes in a registration's arguments are not blocks.
                        brace_body |= ruby && depth == 0 && braces == 0 && arguments == 0
                            && !prefix.trim_end().ends_with([',', ':', '=']);
                        braces += 1;
                    }
                    "}" if braces > 0 => {
                        braces -= 1;
                        if brace_body && braces == 0 && depth == 0 { return start + token.end(); }
                    }
                    "end" if depth > 0 => {
                        depth -= 1;
                        if depth == 0 && braces == 0 && arguments == 0 { return start + token.end(); }
                    }
                    "do" if !loop_header => depth += 1,
                    "fn" if !ruby => depth += 1,
                    "def" | "case" | "begin" | "class" | "module" if ruby => depth += 1,
                    "if" | "unless" | "while" | "until" | "for" if ruby => {
                        let line = prefix.rsplit(['\n', ';']).next().unwrap_or_default().trim();
                        if line.is_empty() || line.ends_with(['=', '(', ',']) {
                            depth += 1;
                            loop_header = matches!(token.as_str(), "while" | "until" | "for");
                        }
                    }
                    _ => {}
                }
            }
            if depth == 0 && braces == 0 {
                end_of_declaration(code, start, Boundary::Indentation)
            } else {
                code.len()
            }
        }
        Boundary::VisualBasic => {
            // A multiline lambda inside a method has its own End Sub/Function.
            // Single-line lambdas have an expression after their parameters.
            static BLOCK: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
                Regex::new(r"(?im)^[ \t]*End[ \t]+(Sub|Function|Class|Module|Structure)\b|\b(Sub|Function|Class|Module|Structure)[ \t]+(?:\w|\[)|\b(?:Sub|Function)[ \t]*\((?:[^()\r\n]|\([^()\r\n]*\))*\)[ \t]*(?:As[ \t]+[^\r\n]+)?\r?$")
            });
            let Ok(block) = &*BLOCK else { return code.len(); };
            let mut enclosing = None;
            let mut nested = 0usize;
            for token in block.captures_iter(tail) {
                if let Some(end) = token.get(1) {
                    if nested > 0 {
                        nested -= 1;
                    } else if enclosing.is_some_and(|name: &str| name.eq_ignore_ascii_case(end.as_str())) {
                        return start + end.end();
                    }
                } else if enclosing.is_none() {
                    enclosing = token.get(2).map(|name| name.as_str());
                } else if token.get(2).is_none() {
                    nested += 1;
                }
            }
            code.len()
        }
        Boundary::FSharp => {
            // The attributed binding can start at the same indentation as its attributes.
            let mut attributes = tail;
            let binding = loop {
                let Some((_, rest)) = attributes.split_once(">]") else { return code.len(); };
                attributes = rest.trim_start();
                if !attributes.starts_with("[<") { break code.len() - attributes.len(); }
            };
            let line = code[..binding].rfind('\n').map_or(0, |pos| pos + 1);
            end_of_declaration(code, line, Boundary::Indentation)
        }
        Boundary::Indentation => {
            let mut lines = tail.split_inclusive('\n');
            let first = lines.next().unwrap_or_default();
            let indent = first.len() - first.trim_start().len();
            let mut offset = start + first.len();
            let mut end = offset;
            let mut depth = first.matches('(').count().saturating_sub(first.matches(')').count());
            for line in lines {
                if !line.trim().is_empty() && depth == 0 && line.len() - line.trim_start().len() <= indent { break; }
                depth = (depth + line.matches('(').count()).saturating_sub(line.matches(')').count());
                offset += line.len();
                if !line.trim().is_empty() { end = offset; }
            }
            end
        }
        Boundary::Braces | Boundary::Invocation => {
            let (open, close) = if matches!(boundary, Boundary::Invocation) { (b'(', b')') } else { (b'{', b'}') };
            let mut depth = 0;
            let mut arguments = 0usize;
            for (offset, byte) in tail.bytes().enumerate() {
                // Attribute arrays and default arguments precede the declaration body.
                if depth == 0 && matches!(boundary, Boundary::Braces) {
                    match byte {
                        b'(' | b'[' => arguments += 1,
                        b')' | b']' => arguments = arguments.saturating_sub(1),
                        _ => {}
                    }
                    if arguments != 0 { continue; }
                }
                if byte == open {
                    depth += 1;
                } else if byte == close && depth != 0 {
                    depth -= 1;
                    if depth == 0 {
                        // Parameterized registrations can return another call
                        // whose arguments contain the actual test body.
                        if matches!(boundary, Boundary::Invocation)
                            && tail[offset + 1..].trim_start().starts_with('(') { continue; }
                        return start + offset + 1;
                    }
                } else if depth == 0 && byte == b';' {
                    return start + offset + 1;
                }
            }
            code.len()
        }
    }
}

fn declarations<'a>(path: &str, source: &'a str) -> Vec<&'a str> {
    let Some((syntax, boundary, pattern)) = rules(path) else { return Vec::new(); };
    let Ok(pattern) = pattern else { return vec![source]; };
    let code = mask(source, syntax);
    let mut declarations = Vec::new();
    let mut offset = 0;
    while let Some(found) = pattern.find_at(&code, offset) {
        let mut start = found.start();
        if matches!(syntax, Syntax::JavaScript | Syntax::PowerShell) {
            // The statement separator belongs to the preceding statement.
            let text = found.as_str().trim_start_matches([';', '{', '}', '(', ':', ',', '=', '>']).trim_start();
            start = found.end() - text.len();
        }
        offset = end_of_declaration(&code, start, boundary);
        declarations.push(source[start..offset].trim());
    }
    declarations
}

pub fn source_declares_test(path: &str, source: &str) -> bool {
    !declarations(path, source).is_empty()
}

pub fn source_authors_test(before_path: &str, before: &str, path: &str, source: &str) -> bool {
    let after = declarations(path, source);
    if after.is_empty() { return false; }
    let mut preserved = HashMap::<&str, usize>::new();
    for span in declarations(before_path, before) {
        *preserved.entry(span).or_default() += 1;
    }
    after.into_iter().any(|span| {
        let Some(count) = preserved.get_mut(span) else { return true; };
        if *count == 0 { return true; }
        *count -= 1;
        false
    })
}
