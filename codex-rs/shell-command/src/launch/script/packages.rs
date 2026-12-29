//! Owns what a package does that a script loads by name.

use super::ScriptLoads;
use crate::launch::tools::package_class;

const BROWSERS: &[&str] = &[
    "@playwright/test", "electron", "happy-dom", "jsdom", "playwright", "playwright-core", "puppeteer",
    "puppeteer-core", "pyppeteer", "selenium", "selenium-webdriver", "webdriverio",
];
/// They load other code by themselves.
const LOADERS: &[&str] = &[
    "@babel/register", "@swc-node/register", "@swc/register", "bundle-require", "esbuild-register", "esm",
    "import-fresh", "jiti", "ts-node", "tsx", "vm2",
];

/// `parts` are the names that the script takes from it.
pub(super) fn read_package(module: &str, takes: impl Fn(&str) -> bool, loads: &mut ScriptLoads) {
    let package = package_name(module);
    if package == "@playwright/test" && takes("test") {
        loads.tool = loads.tool.max(package_class(package));
    } else if BROWSERS.contains(&package) {
        loads.browser = true;
    } else if LOADERS.contains(&package) {
        loads.open = true;
        loads.loads_unnamed = true;
    } else {
        loads.tool = loads.tool.max(package_class(package));
    }
}

/// `@scope/name` or `name`, also from a path into `node_modules`. Python writes a dot.
fn package_name(module: &str) -> &str {
    let module = module.rfind("node_modules").map_or(module, |at| module[at + "node_modules".len()..].trim_start_matches(['/', '\\']));
    let mut ends = module.char_indices().filter(|(_, next)| matches!(next, '/' | '\\')).map(|(at, _)| at);
    let end = if module.starts_with('@') { ends.nth(1) } else { ends.next() };
    let package = &module[..end.unwrap_or(module.len())];
    if module.starts_with('.') || end.is_some() { package } else { package.split('.').next().unwrap_or(package) }
}
