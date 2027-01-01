//! Owns which code a server of a whole project shows, whether it shows what a build left of it, and
//! which commands put a project on another machine.

use codex_shell_command::launch::AppServer;
use codex_shell_command::launch::is_built;
use codex_shell_command::launch::is_python_launcher;
use std::path::Path;
use std::path::PathBuf;

use super::edit::WEB;
use super::launch::Code;
use super::launch::Project;
use super::names::keys;
use super::packages::built_neighbors;
use super::packages::built_part;
use super::packages::home;
use super::packages::newest_below;
use super::packages::output_written;
use super::packages::workspace;

/// A tool and one of the words that make it deploy. No word: whatever its arguments are.
const DEPLOYERS: &[(&str, &[&str])] = &[
    ("cdk", &["deploy"]), ("firebase", &["deploy"]), ("fly", &["deploy"]), ("flyctl", &["deploy"]), ("gh-pages", &[]),
    ("netlify", &["deploy"]), ("railway", &["up"]), ("serverless", &["deploy"]), ("sls", &["deploy"]), ("sst", &["deploy"]),
    ("surge", &[]), ("vercel", &["deploy", "--prod"]), ("wrangler", &["deploy", "publish"]),
];
/// Where a project says under which name others reach it.
const SETTINGS: &[&str] = &[
    ".firebaserc", "CNAME", "firebase.json", "fly.toml", "netlify.toml", "package.json", "vercel.json", "wrangler.json",
    "wrangler.jsonc", "wrangler.toml",
];
const MAX_SETTINGS_BYTES: u64 = 256 * 1024;

pub(super) fn deployed(tool: &str, args: &[String], folder: &Path) -> Option<Code> {
    let (_, words) = DEPLOYERS.iter().find(|(name, _)| *name == tool)?;
    let deploys = words.is_empty() || args.iter().any(|arg| words.contains(&arg.as_str()));
    let tries = args.iter().any(|arg| arg == "--dry-run" || arg == "--help");
    if !deploys || tries {
        return None;
    }
    let home = home(folder).unwrap_or_else(|| folder.to_path_buf());
    let files = [folder, home.as_path()].into_iter().flat_map(|folder| SETTINGS.iter().map(move |name| folder.join(name)));
    let files = files.filter(|file| file.metadata().is_ok_and(|metadata| metadata.len() <= MAX_SETTINGS_BYTES));
    let settings = files.filter_map(|file| std::fs::read_to_string(file).ok()).collect::<Vec<_>>().join("\n");
    Some(Code::Deployed { folders: keys(&workspace(folder)), settings: settings.to_lowercase() })
}

pub(super) fn project(server: AppServer, tool: &str, args: &[String], folder: &Path) -> Project {
    let words = || args.iter().filter(|arg| !arg.starts_with('-'));
    // A folder among its arguments is the one that it serves.
    let served = args.iter().find_map(|arg| arg.strip_prefix("--directory=").map(|dir| folder.join(dir)))
        .or_else(|| words().map(|arg| folder.join(arg)).find(|path| path.is_dir()));
    let is_output = |path: &PathBuf| is_built(&path.strip_prefix(folder).unwrap_or(path).join("file").to_string_lossy());
    let serves_output = words().any(|word| word == "preview")
        || matches!(tool, "next" | "nuxt" | "remix-serve") && !words().any(|word| word == "dev")
        || served.as_ref().is_some_and(is_output);
    let root = served.clone().unwrap_or_else(|| folder.to_path_buf());
    let mut built = built_neighbors(&root);
    if serves_output {
        let package = home(&root).unwrap_or_else(|| root.clone());
        let own = output_written(&package);
        built.push(built_part(&package, served.filter(is_output).and_then(|place| newest_below(&place)).max(own)));
    }
    let static_only = is_python_launcher(tool) || matches!(tool, "http-server" | "serve" | "live-server");
    Project { server, languages: languages(tool), folders: keys(&workspace(&root)), root, static_only, built }
}

fn languages(tool: &str) -> &'static [&'static str] {
    match tool {
        "daphne" | "fastapi" | "flask" | "gunicorn" | "hypercorn" | "streamlit" | "uvicorn" => &["py", "pyw"],
        "php" => &["php"],
        "rails" => &["rb"],
        _ if is_python_launcher(tool) => &["py", "pyw"],
        _ => WEB,
    }
}
