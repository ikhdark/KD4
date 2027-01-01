//! Owns what the attributes of an item say about it: when it exists, and whether a macro can change it.

/// Attributes of the compiler and its tools.
const INERT: &[&str] = &[
    "allow", "automatically_derived", "clippy", "cold", "debugger_visualizer", "default", "deny", "deprecated",
    "diagnostic", "doc", "expect", "export_name", "feature", "forbid", "global_allocator", "ignore", "inline", "link",
    "link_name", "link_section", "macro_use", "miri", "must_use", "naked", "no_link", "no_mangle", "no_std",
    "non_exhaustive", "panic_handler", "proc_macro", "proc_macro_attribute", "proc_macro_derive", "recursion_limit",
    "repr", "rustfmt", "should_panic", "target_feature", "test", "track_caller", "type_length_limit", "unsafe", "used",
    "warn", "windows_subsystem",
];
/// Attributes that one of these derives reads. Without it, they are macros of the same name.
const READ_BY_DERIVES: &[(&[&str], &[&str])] = &[
    (&["arg", "clap", "command", "group", "value"], &["Args", "Parser", "Subcommand", "ValueEnum"]),
    (&["backtrace", "error", "from", "source"], &["Error"]),
    (&["serde"], &["Deserialize", "Serialize", "JsonSchema", "TS"]),
    (&["schemars"], &["JsonSchema"]),
    (&["ts"], &["TS"]),
    (&["strum"], &["AsRefStr", "Display", "EnumString", "FromRepr", "IntoStaticStr", "VariantArray", "VariantNames"]),
    (&["sqlx"], &["FromRow"]),
    (&["zeroize"], &["Zeroize", "ZeroizeOnDrop"]),
];
/// Attribute macros that keep the item and declare nothing beside it.
const KEEPING: &[&str] = &[
    "async_trait", "async_trait::async_trait", "instrument", "tokio::main", "tokio::test", "tracing::instrument",
];
/// Derives that only write implementations, and none of `Deref`, with the crates that they come from. Those of the
/// language need no import.
const PLAIN_DERIVES: &[(&[&str], &[&str])] = &[
    (&["Clone", "Copy", "Debug", "Default", "Eq", "Hash", "Ord", "PartialEq", "PartialOrd"], &[]),
    (&["Deserialize", "Serialize"], &["serde", "serde_derive"]),
    (&["JsonSchema"], &["schemars"]),
    (&["TS"], &["ts_rs"]),
    (&["Error"], &["thiserror", "derive_more"]),
    (&["Args", "Parser", "Subcommand", "ValueEnum"], &["clap", "clap_derive"]),
    (&["AsRefStr", "Display", "EnumString", "FromRepr", "IntoStaticStr", "VariantArray", "VariantNames"],
        &["strum", "strum_macros", "derive_more"]),
    (&["FromRow"], &["sqlx"]),
    (&["Zeroize", "ZeroizeOnDrop"], &["zeroize"]),
];
/// Derives that only write implementations, one of which can be `Deref`.
const DEREFERENCING_DERIVES: &[&str] = &["Deref", "DerefMut"];
/// Conditions that hold where the code around is compiled for this machine.
const WINDOWS: &[&str] = &["cfg(windows)", "cfg(target_os=\"windows\")", "cfg(target_family=\"windows\")"];
const TEST: &[&str] = &["cfg(test)", "cfg(all(test,windows))", "cfg(all(windows,test))"];

#[derive(Default)]
pub(crate) struct Attributes<'a> {
    /// The item exists in some builds only.
    pub(crate) is_conditional: bool,
    /// It exists in test builds only. Code around it that is for tests too can count on it.
    pub(crate) is_test: bool,
    /// An attribute is a macro, which can replace the item with anything.
    has_macro: bool,
    /// Attributes that are macros unless a derive reads them.
    read: Vec<&'a str>,
    /// The derives, as they are written.
    pub(crate) derives: Vec<&'a str>,
    pub(crate) is_exported: bool,
    pub(crate) file: Option<&'a str>,
}

/// What a derive can add to the item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Derived {
    Implementations,
    /// One of them can hand out the fields of another type.
    Dereference,
    /// Names beside it.
    Anything,
}

/// Judge a derive. `crates` are those that the file imports its name from.
pub(crate) fn derived(derive: &str, crates: &[&str]) -> Derived {
    let (path, name) = derive.rsplit_once("::").map_or((None, derive), |(path, name)| (Some(path), name.trim()));
    if DEREFERENCING_DERIVES.contains(&name) {
        return Derived::Dereference;
    }
    let Some((_, homes)) = PLAIN_DERIVES.iter().find(|(names, _)| names.contains(&name)) else {
        return Derived::Anything;
    };
    let from = path.map(|path| path.trim_start_matches("::").split("::").next().unwrap_or(path).trim());
    let is_known = match from {
        Some(from) => homes.contains(&from) || homes.is_empty() && matches!(from, "std" | "core"),
        None => crates.iter().all(|from| homes.contains(from) || homes.is_empty() && matches!(*from, "std" | "core"))
            && (homes.is_empty() || !crates.is_empty()),
    };
    if is_known { Derived::Implementations } else { Derived::Anything }
}

impl<'a> Attributes<'a> {
    /// Whether a build can lack it.
    pub(crate) fn is_absent_somewhere(&self) -> bool {
        self.is_conditional || self.is_test
    }

    /// Whether an attribute macro can replace it with anything.
    pub(crate) fn is_rewritten(&self) -> bool {
        let is_read = |attribute: &&str| READ_BY_DERIVES.iter().any(|(attributes, derives)| {
            attributes.contains(attribute)
                && self.derives.iter().any(|derive| derives.contains(&derive.rsplit("::").next().unwrap_or(derive).trim()))
        });
        self.has_macro || !self.read.iter().all(|attribute| is_read(attribute))
    }

    /// Add one attribute, given as its whole text.
    pub(crate) fn add(&mut self, text: &'a str) {
        let body = text.trim_start_matches(['#', '!', ' ', '\t', '\r', '\n']);
        self.read(body.strip_prefix('[').and_then(|body| body.trim_end().strip_suffix(']')).unwrap_or(body));
    }

    fn read(&mut self, body: &'a str) {
        let body = body.trim();
        let end = body.find(['(', '[', '{', '=']).unwrap_or(body.len());
        let path = body[..end].split_whitespace().collect::<String>();
        let arguments = body[end..].trim();
        match &*path {
            "cfg" => {
                let condition = body.split_whitespace().collect::<String>();
                self.is_test |= TEST.contains(&&*condition);
                self.is_conditional |= !TEST.contains(&&*condition) && !WINDOWS.contains(&&*condition);
            }
            "cfg_attr" => {
                let inside = arguments.strip_prefix('(').and_then(|rest| rest.strip_suffix(')'));
                // Comments and such strings can hold what looks like the end of an attribute.
                let Some(inside) = inside.filter(|inside| !["\\", "#\"", "/*", "//"].iter().any(|mark| inside.contains(mark))) else {
                    (self.is_conditional, self.has_macro) = (true, true);
                    return;
                };
                let mut inner = Self::default();
                top_level(inside).into_iter().skip(1).for_each(|attribute| inner.read(attribute));
                // Which builds have the attribute is open, and with it what it does to the item.
                self.is_conditional |= inner.is_conditional || inner.is_test || inner.file.is_some();
                self.has_macro |= inner.has_macro;
                self.read.extend(inner.read);
                self.derives.extend(inner.derives);
                self.is_exported |= inner.is_exported;
            }
            "path" => self.file = body.split('"').nth(1),
            "macro_export" => self.is_exported = true,
            "derive" => {
                let list = arguments.trim_matches(['(', ')', '[', ']', '{', '}']);
                self.derives.extend(list.split(',').map(str::trim).filter(|derive| !derive.is_empty()));
            }
            path => {
                // `clippy::name` and `rustfmt::skip` belong to tools.
                let first = path.split("::").next().unwrap_or(path);
                let is_tool = matches!(first, "clippy" | "diagnostic" | "miri" | "rustfmt");
                if let Some(name) = READ_BY_DERIVES.iter().flat_map(|(names, _)| *names).find(|name| **name == path) {
                    self.read.push(name);
                } else {
                    self.has_macro |= !(KEEPING.contains(&path) || INERT.contains(&path) || is_tool);
                }
            }
        }
    }
}

/// The parts of a list between its commas, without looking into brackets or strings.
fn top_level(list: &str) -> Vec<&str> {
    let (mut parts, mut start, mut depth, mut is_text) = (Vec::new(), 0, 0_i32, false);
    for (at, char) in list.char_indices() {
        match char {
            '"' => is_text = !is_text,
            '(' | '[' | '{' if !is_text => depth += 1,
            ')' | ']' | '}' if !is_text => depth -= 1,
            ',' if !is_text && depth == 0 => {
                parts.push(&list[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&list[start..]);
    parts
}
