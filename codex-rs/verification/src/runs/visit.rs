//! Owns where a request, a browser or a tool outside this session goes, as far as its text tells.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

/// Names of this machine in an address.
const THIS_MACHINE: &[&str] = &[
    "localhost", "127.0.0.1", "[::1]", "0.0.0.0", "$env:computername", "${env:computername}", "%computername%",
];
const WEB_SCHEMES: &[&str] = &["http", "https", "ws", "wss"];
/// A tool with one of these in its name shows a page or a window and runs what is in it.
const BROWSERS: &[&str] = &[
    "browser", "chrome", "chromium", "firefox", "webkit", "edge", "playwright", "puppeteer", "selenium", "navigate",
    "click", "screenshot", "electron",
];
/// With one of these a browser shows its caller what it has loaded.
const REPORTS: &[&str] = &["--dump-dom", "--headless", "--print-to-pdf", "--remote-debugging", "--repl", "--screenshot"];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Visitor {
    /// It reads what a server answers.
    Client,
    /// It also runs the code of the page.
    Browser,
}

#[derive(Clone, Debug)]
pub struct Visit {
    pub(super) by: Visitor,
    /// Of this machine. Empty when the text does not say it.
    pub(super) ports: BTreeSet<u16>,
    /// Pages of the disk need no server.
    pub(super) pages: BTreeSet<PathBuf>,
    /// Other machines. One of them can serve what was deployed.
    pub(super) hosts: BTreeSet<String>,
}

impl Visit {
    /// The relative names of pages start from the folder.
    pub(super) fn read(by: Visitor, text: &str, folder: &Path) -> Self {
        let lower = text.to_lowercase();
        let own = std::env::var("COMPUTERNAME").unwrap_or_default().to_lowercase();
        let names = THIS_MACHINE.iter().copied().chain((!own.is_empty()).then_some(own.as_str())).collect::<Vec<_>>();
        let mut visit = Self { by, ports: BTreeSet::new(), pages: BTreeSet::new(), hosts: hosts(text) };
        // Without a scheme, as in `curl localhost:3000`.
        for (at, name) in THIS_MACHINE.iter().flat_map(|name| lower.match_indices(name)) {
            visit.ports.extend(port(&lower[at + name.len()..]));
        }
        for (scheme, address) in addresses(&lower).filter(|(scheme, _)| WEB_SCHEMES.contains(scheme)) {
            let rest = names.iter().find_map(|name| address.strip_prefix(name));
            if rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#'])) {
                visit.ports.insert(if scheme.ends_with('s') { 443 } else { 80 });
            }
        }
        if by == Visitor::Browser {
            visit.pages = pages(text, folder);
        }
        visit
    }

    /// For a browser that a command starts. One that only opens a window for the user shows the
    /// model nothing.
    pub(super) fn by_browser(args: &[String]) -> Option<Self> {
        let reports = args.iter().any(|arg| REPORTS.iter().any(|option| arg.starts_with(option)));
        // Other processes of a browser name no page.
        reports.then(|| Self::read(Visitor::Browser, &args.join(" "), Path::new(""))).filter(Self::says_where)
    }

    /// For a tool outside this session, by its name and its arguments. `None` when nothing says that
    /// it goes anywhere.
    pub fn by_tool(name: &str, arguments: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        let is_browser = BROWSERS.iter().any(|word| name.contains(word));
        let arguments = arguments.replace(r"\\", r"\");
        let visit = Self::read(if is_browser { Visitor::Browser } else { Visitor::Client }, &arguments, Path::new(""));
        Some(visit).filter(|visit| is_browser || visit.says_where())
    }

    fn says_where(&self) -> bool {
        !(self.ports.is_empty() && self.pages.is_empty() && self.hosts.is_empty())
    }
}

/// `file:///C:/site/index.html`, `C:\site\index.html` or the name of a page in the folder.
fn pages(text: &str, folder: &Path) -> BTreeSet<PathBuf> {
    let words = text.split(|char: char| char.is_whitespace() || "\"'`<>|(),;".contains(char));
    let is_page = |word: &&str| [".html", ".htm"].iter().any(|ending| word.to_ascii_lowercase().ends_with(ending));
    let words = words.map(|word| word.split(['?', '#']).next().unwrap_or(word)).filter(is_page);
    let files = words.filter(|word| !word.contains("://") || word.starts_with("file:")).map(|word| {
        let name = word.trim_start_matches("file:").trim_start_matches('/').replace("%20", " ");
        folder.join(if word.starts_with("file:") { name.as_str() } else { word })
    });
    files.filter(|file| file.is_absolute() && file.is_file()).collect()
}

/// `:3000/path`
fn port(rest: &str) -> Option<u16> {
    let rest = rest.strip_prefix(':')?;
    rest[..rest.find(|char: char| !char.is_ascii_digit()).unwrap_or(rest.len())].parse().ok()
}

/// The names of other machines in the addresses of a text.
pub(super) fn hosts(text: &str) -> BTreeSet<String> {
    let text = text.to_lowercase();
    let addresses = addresses(&text).filter(|(scheme, _)| WEB_SCHEMES.contains(scheme));
    let hosts = addresses.filter_map(|(_, address)| address.split(['/', ':', '?', '#']).next());
    hosts.filter(|host| host.contains('.') && !THIS_MACHINE.contains(host)).map(str::to_owned).collect()
}

/// The scheme and what follows it, for each address in the text.
fn addresses(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.match_indices("://").map(|(at, separator)| {
        let start = text[..at].rfind(|char: char| !char.is_ascii_alphanumeric()).map_or(0, |before| before + 1);
        let start = (start..=at).find(|start| text.is_char_boundary(*start)).unwrap_or(at);
        let rest = &text[at + separator.len()..];
        let end = rest.find(|char: char| char.is_whitespace() || "\"'`<>),;\\".contains(char)).unwrap_or(rest.len());
        (&text[start..at], &rest[..end])
    })
}
