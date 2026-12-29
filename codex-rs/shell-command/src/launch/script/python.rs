//! Reads what a Python program loads, connects to and starts.

use super::Reading;
use super::ScriptLanguage;
use super::ScriptLoads;
use super::bindings::Binding;
use super::bindings::Names;
use super::bindings::Use;
use super::bindings::inspects;
use super::definitions;
use super::expression::Text;
use super::local_address::asks_this_machine;
use super::packages::read_package;
use super::starts;
use super::starts::Starters;
use crate::launch::source::Syntax;
use crate::launch::source::mask;
use crate::launch::source::pattern;

/// What starts programs or runs code from elsewhere, as a module or as a name in one.
const OPEN: &[&str] = &["ctypes", "multiprocessing", "os.exec", "os.posix_spawn", "os.spawn", "os.startfile", "runpy"];
const CONNECTS: &[&str] = &[
    "aiohttp", "ftplib", "http.client", "http.server", "httpx", "imaplib", "poplib", "requests", "smtplib", "socket",
    "socketserver", "urllib.request", "urllib3", "websocket", "websockets", "xmlrpc",
];
const LIBRARY: &[&str] = &[
    "__future__", "_thread", "_winapi", "abc", "argparse", "array", "ast", "asyncio", "atexit", "base64",
    "binascii", "bisect", "builtins", "bz2", "calendar", "cmath", "code", "codecs", "collections", "colorsys",
    "compileall", "concurrent", "configparser", "contextlib", "contextvars", "copy", "copyreg", "csv", "ctypes",
    "dataclasses", "datetime", "decimal", "difflib", "dis", "email", "encodings", "enum", "errno",
    "faulthandler", "fcntl", "filecmp", "fileinput", "fnmatch", "fractions", "ftplib", "functools", "gc",
    "getopt", "getpass", "gettext", "glob", "graphlib", "gzip", "hashlib", "heapq", "hmac", "html", "http",
    "imaplib", "importlib", "inspect", "io", "ipaddress", "itertools", "json", "keyword", "linecache", "locale",
    "logging", "lzma", "mailbox", "marshal", "math", "mimetypes", "mmap", "msvcrt", "multiprocessing", "ntpath",
    "numbers", "operator", "optparse", "os", "pathlib", "pdb", "pickle", "pkgutil", "platform", "plistlib",
    "poplib", "posixpath", "pprint", "profile", "pstats", "py_compile", "queue", "random", "re", "reprlib",
    "runpy", "sched", "secrets", "select", "selectors", "shelve", "shlex", "shutil", "signal", "site",
    "smtplib", "socket", "socketserver", "sqlite3", "ssl", "stat", "statistics", "string", "struct",
    "subprocess", "symtable", "sys", "sysconfig", "tabnanny", "tarfile", "tempfile", "termios", "textwrap",
    "threading", "time", "timeit", "tkinter", "token", "tokenize", "tomllib", "trace", "traceback",
    "tracemalloc", "types", "typing", "unicodedata", "unittest", "urllib", "uuid", "venv", "warnings", "wave",
    "weakref", "webbrowser", "winreg", "winsound", "xml", "xmlrpc", "zipfile", "zipimport", "zlib", "zoneinfo",
];

pub(super) fn read(source: &str) -> Reading {
    // A backslash continues the statement on the next line. The offsets stay.
    let code = mask(source, Syntax::Python).replace("\\\r\n", "   ").replace("\\\n", "  ");
    let text = Text { language: ScriptLanguage::Python, source, code: &code };
    let mut reading = Reading { asks_this_machine: asks_this_machine(text), ..Default::default() };
    reading.loads.only_defines = definitions::python(&code);
    let mut starters = Starters::default();
    let words = Names::of(&code);
    let imports = pattern!(concat!(
        r"(?m)(?:^|[;:])[ \t]*(?:from[ \t]*(?P<module>\.*[ \t]*[\w.]*)[ \t]+import\b[ \t]*(?P<items>\([^)]*\)|[^\n;]*)",
        r"|import[ \t]+(?P<modules>[^\n;]*))",
    ));
    for found in imports.iter().flat_map(|imports| imports.captures_iter(&code)) {
        let (module, listed) = match (found.name("module"), found.name("items").or(found.name("modules"))) {
            (module, Some(listed)) => (module.map(|module| module.as_str().trim()), listed.as_str()),
            _ => continue,
        };
        let place = [found.get_match().range()];
        // Each name, and what it is called here.
        let items = listed.trim_matches(['(', ')', ' ', '\t', '\r']).split(',').filter_map(|item| {
            let mut words = item.split_whitespace();
            Some((words.next()?, words.nth(1)))
        });
        for (item, alias) in items {
            let local = alias.unwrap_or(if module.is_some() { item } else { item.split('.').next().unwrap_or(item) });
            let part = module.map(|_| item.to_owned());
            if item == "subprocess" && module.is_none() || module == Some("subprocess") {
                reading.loads.open |= item == "*";
                starters.bind([Binding { local: local.to_owned(), part }], place[0].clone());
                continue;
            }
            let is_used = item == "*" || words.uses_import(text, local, &place);
            let names = match module {
                None => vec![item.to_owned()],
                // `from . import parse`
                Some(dots) if dots.ends_with('.') => vec![format!("{dots}{item}")],
                // Only the files tell whether the item is a module of its own.
                Some(module) if item != "*" => vec![module.to_owned(), format!("{module}.{item}")],
                Some(module) => vec![module.to_owned()],
            };
            if let Some(name) = names.last() {
                read_use(name, &mut reading.loads);
            }
            // Its mocks are no tests.
            if names[0] == "unittest" && item != "mock" || names[0] == "doctest" {
                read_package(&names[0], |_| false, &mut reading.loads);
            }
            if names[0].starts_with('.') || !comes_with_python(&names[0]) {
                read_package(&names[0], |_| false, &mut reading.loads);
                reading.uses.push(if is_used { Use::Used } else { Use::Unused });
                for name in names {
                    if !reading.loads.names.contains(&name) {
                        reading.loads.names.push(name);
                    }
                }
            }
        }
    }
    starters.read(text, &words, &mut reading.loads);
    let system = pattern!(r"\bos\s*\.\s*(\w+)");
    for found in system.iter().flat_map(|system| system.captures_iter(&code)) {
        match &found[1] {
            function @ ("popen" | "system") => {
                starts::read_call(text, function, found.get_match().end(), &mut reading.loads);
            }
            function => read_use(&format!("os.{function}"), &mut reading.loads),
        }
    }
    let matches = |pattern: Option<&regex::Regex>| pattern.is_some_and(|pattern| pattern.is_match(&code));
    reading.loads.connects |= matches(pattern!(
        r"\b(?:create_connection|create_datagram_endpoint|create_server|open_connection|start_server)\s*\("
    ));
    reading.loads.open |= matches(pattern!(
        r"(?:^|[^.\w])(?:eval|exec)\s*\(|\b(?:create_subprocess_\w+|exec_module|load_module)\s*\("
    ));
    reading.dynamic_import = matches(pattern!(r"(?:^|[^.\w])__import__\s*\(|\bimport_module\s*\("));
    reading.loads.loads_unnamed |= matches(pattern!(r"(?:^|[^.\w])(?:eval|exec)\s*\(|\b(?:exec_module|load_module)\s*\("));
    read_loads(text, &words, &mut reading);
    reading.parses = matches(pattern!(r"(?:^|[^.\w])compile\s*\(|\bpy_compile\s*\.|\bast\s*\.\s*parse\s*\("))
        && !matches(pattern!(r"\b(?:iter_child_nodes|NodeVisitor|unparse|walk)\b|\.\s*body\b"));
    reading
}

/// Dynamic imports and runpy execute inside this interpreter, not in a subprocess.
fn read_loads(text: Text<'_>, words: &Names<'_>, reading: &mut Reading) {
    let calls = pattern!(r"\b((?:[\w.]+\s*\.\s*)?)(__import__|import_module|run_module|run_path)\s*\(");
    let loads = &mut reading.loads;
    for call in calls.into_iter().flat_map(|calls| calls.captures_iter(text.code)) {
        let (args, end) = text.list(call.get_match().end());
        let Some(first) = args.into_iter().next() else { continue };
        let value = text.value(first);
        if !value.is_literal() {
            loads.computed_load(&value);
            loads.open = true;
            continue;
        }
        let name = value.plain();
        let list = if &call[2] == "run_path" {
            &mut loads.paths
        } else if comes_with_python(&name) {
            continue;
        } else {
            &mut loads.names
        };
        if matches!(&call[2], "__import__" | "import_module") {
            let start = call.get_match().start();
            let end = (end + 1).min(text.code.len());
            let before = &text.code[..start];
            let after = text.code[end..].trim_start_matches([' ', '\t', '\r']);
            let standalone = after.is_empty() || after.starts_with([';', '\n']);
            let assignment = pattern!(r"(?m)(?:\A|[;\n])\s*(\w+)\s*=\s*\z");
            let used = if inspects(text, start..end) {
                Use::Unused
            } else if standalone && let Some(bound) = assignment.and_then(|pattern| pattern.captures(before)) {
                let place = bound.get_match().start()..end;
                if words.uses_import(text, &bound[1], &[place]) { Use::Used } else { Use::Unused }
            } else if standalone && (before.trim().is_empty() || before.trim_end_matches([' ', '\t']).ends_with([';', '\n'])) {
                reading.only_effects = true;
                Use::ForEffect
            } else {
                Use::Used
            };
            reading.uses.push(used);
        }
        if !list.contains(&name) {
            list.push(name);
        }
    }
}

/// By the first name of a module.
pub(super) fn comes_with_python(module: &str) -> bool {
    LIBRARY.contains(&module.split('.').next().unwrap_or_default())
}

fn read_use(name: &str, loads: &mut ScriptLoads) {
    let is_in = |modules: &[&str]| {
        modules.iter().any(|module| {
            // `os.spawn` stands for `os.spawnv` and its kind.
            name.strip_prefix(module).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with('.') || module.starts_with("os.") && rest.len() <= 3
            })
        })
    };
    loads.open |= is_in(OPEN) || matches!(name, "os.popen" | "os.system");
    loads.connects |= is_in(CONNECTS);
}
