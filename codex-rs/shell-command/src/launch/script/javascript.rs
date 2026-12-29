//! Reads what a JavaScript or TypeScript program loads, connects to and starts.

use super::Reading;
use super::ScriptLanguage;
use super::bindings::Binding;
use super::bindings::Names;
use super::bindings::Use;
use super::bindings::bindings;
use super::bindings::inspects;
use super::bindings::is_word;
use super::definitions;
use super::expression::Text;
use super::local_address::asks_this_machine;
use super::packages::read_package;
use super::starts::Starters;
use crate::launch::source::mask_javascript;
use crate::launch::source::pattern;
use std::ops::Range;

/// Modules of Node that run code from elsewhere.
const OPEN: &[&str] = &["cluster", "worker_threads"];
const CONNECTS: &[&str] = &["dgram", "http", "http2", "https", "net", "tls"];
const HARMLESS: &[&str] = &[
    "assert", "async_hooks", "buffer", "console", "constants", "crypto", "diagnostics_channel", "dns", "domain",
    "events", "fs", "inspector", "module", "os", "path", "perf_hooks", "process", "punycode", "querystring",
    "readline", "repl", "stream", "string_decoder", "sys", "timers", "trace_events", "tty", "url", "util", "v8", "vm",
    "wasi", "zlib",
];

/// The words of code that prints and ends.
const PRINTS: &[&str] = &["async", "await", "catch", "console", "e", "err", "error", "process", "try", "void"];

struct Reader<'a> {
    text: Text<'a>,
    names: Names<'a>,
    reading: Reading,
    starters: Starters,
    /// Where the loads for their effect stand.
    effects: Vec<Range<usize>>,
}

pub(super) fn read(source: &str) -> Reading {
    let code = mask_javascript(source);
    let text = Text { language: ScriptLanguage::JavaScript, source, code: &code };
    let mut reader = Reader {
        text,
        names: Names::of(&code),
        reading: Reading::default(),
        starters: Starters::default(),
        effects: Vec::new(),
    };
    reader.reading.loads.only_defines = definitions::javascript(text);
    reader.read_statements();
    reader.read_calls();
    reader.read_other_loads();
    reader.read_globals();
    reader.starters.read(text, &reader.names, &mut reader.reading.loads);
    reader.read_code_from_strings();
    reader.reading.asks_this_machine = asks_this_machine(text);
    // A global that such a module defines looks like any other name.
    let is_effect = |at: &usize| reader.effects.iter().any(|effect| effect.contains(at));
    let mut words = reader.names.all().filter(|(_, at)| !reader.effects.is_empty() && !is_effect(at)).peekable();
    reader.reading.only_effects = reader.reading.loads.only_defines || words.peek().is_none();
    reader.reading.only_prints = words.peek().is_some() && words.all(|(word, _)| PRINTS.contains(&word));
    reader.reading
}

impl Reader<'_> {
    fn read_statements(&mut self) {
        let Text { source, code, .. } = self.text;
        let statements = pattern!(
            r#"\b(?:(?P<clause>(?:import|export)\b[\w$\s{},*]*?)\bfrom|import)\s*(?P<quote>["'])"#
        );
        for found in statements.iter().flat_map(|statements| statements.captures_iter(code)) {
            let Some((module, rest)) = found.name("quote").and_then(|quote| literal(source, code, quote.start())) else {
                continue;
            };
            let Some(clause) = found.name("clause") else {
                let place = found.get_match().start()..code.len() - rest.len();
                self.add_module(module, Some(Vec::new()), place, Use::ForEffect);
                continue;
            };
            let names = clause.as_str().trim_start_matches("import").trim();
            if names_only_types(clause.as_str()) {
                continue;
            }
            // What `export` passes on is used elsewhere.
            let exported = clause.as_str().starts_with("export");
            let names = if exported { None } else { bindings(names) };
            let used = if exported { Use::Used } else { self.use_of(names.as_deref(), clause.range()) };
            self.add_module(module, names, clause.range(), used);
        }
    }

    fn read_calls(&mut self) {
        let Text { source, code, .. } = self.text;
        let calls = pattern!(r"(?P<name>\btypeof\s+import|\b(?:import|require))\s*\(\s*");
        for found in calls.iter().flat_map(|calls| calls.captures_iter(code)) {
            let (call, name) = (found.get_match(), found.name("name").map_or("", |name| name.as_str()));
            let before = &code[..call.start()];
            let is_member = before.ends_with(['.', '$']) && !["...", "module."].iter().any(|own| before.ends_with(own));
            if is_member || name.starts_with("typeof") {
                continue;
            }
            match literal(source, code, call.end()) {
                // TypeScript: `trace?: import("./trace").Trace`
                Some((_, rest)) if name == "import" && matches(rest, pattern!(r"^\s*\)\s*\.\s*[A-Z]")) => {}
                Some((module, rest)) if rest.trim_start().starts_with([')', ',']) => {
                    let (_, end) = self.text.list(call.end());
                    self.add_call(module, call.start()..(end + 1).min(code.len()));
                }
                _ => {
                    self.reading.loads.open = true;
                    self.computed(call.end());
                }
            }
        }
    }

    fn computed(&mut self, start: usize) {
        if let Some(first) = self.text.list(start).0.into_iter().next() {
            self.reading.loads.computed_load(&self.text.value(first));
        }
    }

    /// A loader returned by createRequire can be called immediately or saved under a local name.
    fn read_other_loads(&mut self) {
        let Text { source, code, .. } = self.text;
        let makers = pattern!(r"\bcreateRequire\s*\(");
        for maker in makers.into_iter().flat_map(|pattern| pattern.find_iter(code)) {
            let end = self.text.list(maker.end()).1;
            let mut calls = vec![(maker.start(), (end + 1).min(code.len()))];
            let assigned = pattern!(r"([\w$]+)\s*=\s*(?:[\w$]+\s*\.\s*)?$");
            if let Some(binding) = assigned.and_then(|pattern| pattern.captures(&code[..maker.start()])) {
                let name = &binding[1];
                // Calls under the usual name were read already.
                if name != "require" {
                    calls.extend(self.names.uses(name, &[]).filter(|at| *at > end).map(|at| (at, at + name.len())));
                }
            }
            for (start, end) in calls {
                let Some(rest) = code[end..].trim_start().strip_prefix('(') else { continue };
                let at = code.len() - rest.trim_start().len();
                if let Some((module, rest)) = literal(source, code, at)
                    && rest.trim_start().starts_with([')', ','])
                {
                    let end = self.text.list(at).1;
                    self.add_call(module, start..(end + 1).min(code.len()));
                } else {
                    self.computed(at);
                }
            }
        }
        let workers = pattern!(r"\bnew\s+(?:[\w$]+\s*\.\s*)?Worker\s*\(\s*(?:new\s+URL\s*\(\s*)?");
        for worker in workers.into_iter().flat_map(|pattern| pattern.find_iter(code)) {
            let at = worker.end();
            if let Some((path, rest)) = literal(source, code, at)
                && rest.trim_start().starts_with([')', ','])
            {
                let path = path.replace(r"\\", r"\");
                if !self.reading.loads.paths.contains(&path) {
                    self.reading.loads.paths.push(path);
                }
            } else {
                self.computed(at);
            }
        }
    }

    /// `const names = require('module')` and its other forms.
    fn add_call(&mut self, module: &str, call: Range<usize>) {
        let code = self.text.code;
        let after = code[call.end..].trim_start();
        let before = code[..call.start].trim_end();
        let before = before.strip_suffix("await").unwrap_or(before).trim_end();
        if starts_programs(module) && after.starts_with('.') {
            return self.starters.add_member(call.end);
        }
        if let Some(names) = before.strip_suffix('=').map(str::trim_end).filter(|_| !after.starts_with(['.', '(', '['])) {
            let start = if names.ends_with('}') { names.rfind('{') } else { Some(names.trim_end_matches(is_word).len()) };
            let place = start.unwrap_or(names.len())..names.len();
            let names = bindings(&names[place.clone()]).filter(|names| !names.is_empty());
            let used = self.use_of(names.as_deref(), place.clone());
            return self.add_module(module, names, place, used);
        }
        let is_statement = before.is_empty() || before.ends_with([';', '{', '}']) || code[before.len()..call.start].contains('\n');
        let ignores_module = self.ignores_then(after);
        // `import('./server.js').catch(report)`
        let end = match after.strip_prefix(".catch").and_then(|rest| rest.trim_start().strip_prefix('(')) {
            Some(report) => (self.text.list(code.len() - report.len()).1 + 1).min(code.len()),
            None => call.end,
        };
        let after = code[end..].trim_start();
        let used = match () {
            _ if ignores_module || inspects(self.text, call.clone()) => Use::Unused,
            _ if is_statement && !after.starts_with(['.', '(', '[']) => Use::ForEffect,
            _ => Use::Used,
        };
        let place = before.len()..end;
        self.add_module(module, None, place, used);
    }

    /// The callback parameter belongs only to this .then(), not the surrounding script.
    fn ignores_then(&self, after: &str) -> bool {
        let Some(open) = pattern!(r"^\.\s*then\s*\(").and_then(|pattern| pattern.find(after)) else { return false };
        let start = self.text.code.len() - after.len() + open.end();
        let (args, _) = self.text.list(start);
        let Some(callback) = args.first() else { return false };
        let parameter = pattern!(r"^\s*(?:async\s+)?(?:(?:function\s*)?\(\s*([\w$]*)\s*\)\s*(?:=>|\{)|([\w$]+)\s*=>)");
        let Some(found) = parameter.and_then(|pattern| pattern.captures(&self.text.code[callback.clone()])) else { return false };
        let Some(name) = found.get(1).or_else(|| found.get(2)) else { return false };
        let body = callback.start + found.get_match().end();
        !self.names.uses_import(self.text, name.as_str(), &[0..body, callback.end..self.text.code.len()])
    }

    fn use_of(&self, names: Option<&[Binding]>, place: Range<usize>) -> Use {
        let Some(names) = names else { return Use::Used };
        let place = [place];
        let is_used = names.iter().any(|name| self.names.uses_import(self.text, &name.local, &place));
        if is_used { Use::Used } else { Use::Unused }
    }

    fn add_module(&mut self, module: &str, names: Option<Vec<Binding>>, place: Range<usize>, used: Use) {
        let module = module.replace(r"\\", r"\");
        let has_drive = module.as_bytes().get(1..3).is_some_and(|rest| matches!(rest, br":\" | b":/"));
        let is_path = has_drive || module.starts_with(['.', '/', '\\']) || module.starts_with("file:");
        let name = module.strip_prefix("node:").or_else(|| module.strip_prefix("bun:")).unwrap_or(&module);
        let own = name.len() < module.len();
        let package = name.split('/').next().unwrap_or(name);
        let loads = &mut self.reading.loads;
        match () {
            _ if module.starts_with("data:") => {
                loads.open = true;
                loads.loads_unnamed = true;
            }
            _ if starts_programs(&module) => match names {
                Some(names) => self.starters.bind(names, place),
                None => loads.open = true,
            },
            _ if !is_path && OPEN.contains(&package) => loads.open = true,
            _ if !is_path && CONNECTS.contains(&package) => loads.connects = true,
            _ if own && package == "test" => read_package(&module, |_| true, loads),
            _ if !is_path && (own || HARMLESS.contains(&package)) => {}
            _ => {
                let takes = |part: &str| names.iter().flatten().any(|name| name.part.as_deref() == Some(part));
                if !module.ends_with(".json") {
                    read_package(&module, takes, loads);
                }
                self.reading.uses.push(used);
                if used == Use::ForEffect {
                    self.effects.push(place);
                }
                let found = if is_path { &mut loads.paths } else { &mut loads.names };
                if !found.contains(&module) {
                    found.push(module);
                }
            }
        }
    }

    fn read_globals(&mut self) {
        let code = self.text.code;
        // `node -e` has the modules as globals.
        if matches(code, pattern!(r"(?:^|[^.\w$])child_process\s*\.")) {
            self.starters.bind([Binding { local: "child_process".to_owned(), part: None }], 0..0);
        }
        // `const run = promisify(execFile)`
        let promised = pattern!(r"([\w$]+)\s*=\s*(?:[\w$]+\s*\.\s*)?promisify\s*\(\s*(?:[\w$]+\s*\.\s*)?(exec|execFile)\s*\)");
        for found in promised.iter().flat_map(|promised| promised.captures_iter(code)) {
            let name = Binding { local: found[1].to_owned(), part: Some(found[2].to_owned()) };
            self.starters.bind([name], found.get_match().range());
        }
        self.reading.loads.connects |= matches(code, pattern!(concat!(
            r"(?:^|[^.\w$]|\b(?:global|globalThis|self|window)\s*\.\s*)(?:fetch|WebSocket)\s*\(",
            r"|\bhttps?\s*\.\s*(?:createServer|get|request)\s*\(",
            r"|\b(?:Bun|Deno)\s*\.\s*(?:connect|listen|serve)\w*\s*\(",
        )));
        let loads_code = matches(code, pattern!(r"\bprocess\s*\.\s*dlopen\b|\.\s*(?:_compile|_load|runMain)\s*\("));
        self.reading.loads.loads_unnamed |= loads_code;
        self.reading.loads.open |= loads_code || matches(code, pattern!(concat!(
            r"\bprocess\s*\.\s*getBuiltinModule\b|\bBun\s*\.\s*(?:spawn|\$)|\bDeno\s*\.\s*(?:Command|run)\b",
        )));
        // A `require` of its own is read by its name.
        let made = pattern!(r"(\brequire\s*=\s*(?:[\w$]+\s*\.\s*)?)?\bcreateRequire\s*\(");
        self.reading.loads.open |= made.iter().flat_map(|made| made.captures_iter(code)).any(|made| made.get(1).is_none());
    }

    /// Code that nothing calls is only parsed.
    fn read_code_from_strings(&mut self) {
        let code = self.text.code;
        let loads_code = matches(code, pattern!(concat!(
            r"(?:^|[^.\w$])eval\s*\(|\.\s*constructor\s*\(",
            r"|\brunIn\w*Context\b|\bcompileFunction\b|\bSourceTextModule\b",
        )));
        self.reading.loads.open |= loads_code;
        self.reading.loads.loads_unnamed |= loads_code || matches(code, pattern!(r"\.\s*runInThisContext\s*\("));
        self.reading.parses |= matches(code, pattern!(r"\bnew\s+(?:[\w$]+\s*\.\s*)?Script\s*\("));
        let functions = pattern!(r"(?:^|[^.\w$])((?:new\s+)?Function\s*\()");
        for found in functions.iter().flat_map(|functions| functions.captures_iter(code)) {
            let Some(call) = found.get(1) else { continue };
            let (_, end) = self.text.list(call.end());
            let after = code.get(end + 1..).unwrap_or_default().trim_start();
            let before = code[..call.start()].trim_end();
            let assigned = before.strip_suffix('=').map(str::trim_end);
            let is_called = after.starts_with(['(', '.', '[', '`']) || match assigned {
                Some(names) => {
                    let place = names.trim_end_matches(is_word).len()..names.len();
                    self.use_of(bindings(&names[place.clone()]).as_deref(), place) == Use::Used
                }
                None => {
                    let line_starts = code[before.len()..call.start()].contains('\n');
                    !(before.is_empty() || before.ends_with([';', '{', '}']) || line_starts)
                }
            };
            self.reading.loads.open |= is_called;
            self.reading.loads.loads_unnamed |= is_called;
            self.reading.parses |= !is_called;
        }
    }
}

fn starts_programs(module: &str) -> bool {
    module.strip_prefix("node:").unwrap_or(module) == "child_process"
}

fn matches(text: &str, pattern: Option<&regex::Regex>) -> bool {
    pattern.is_some_and(|pattern| pattern.is_match(text))
}

/// The text of the string that opens at `start`, and the code after it. Nothing when no string
/// opens there or when a part of it is computed.
fn literal<'a>(source: &'a str, masked: &'a str, start: usize) -> Option<(&'a str, &'a str)> {
    let quote = masked.get(start..)?.chars().next().filter(|quote| matches!(quote, '"' | '\'' | '`'))?;
    let end = start + 1 + masked[start + 1..].find(quote)?;
    let text = &source[start + 1..end];
    (quote != '`' || !text.contains("${")).then(|| (text, &masked[end + 1..]))
}

/// `import type { A } from`, or `import { type A, type B } from`.
fn names_only_types(clause: &str) -> bool {
    let names = clause.trim_start_matches("import").trim_start_matches("export").trim();
    let is_type = |name: &str| {
        name.trim().strip_prefix("type").is_some_and(|rest| rest.starts_with(|next: char| next.is_whitespace() || next == '{'))
    };
    let listed = names.strip_prefix('{').and_then(|names| names.strip_suffix('}'));
    is_type(names)
        || listed.is_some_and(|names| {
            let mut names = names.split(',').filter(|name| !name.trim().is_empty()).peekable();
            names.peek().is_some() && names.all(is_type)
        })
}
