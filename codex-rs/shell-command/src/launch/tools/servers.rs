//! Owns which tools serve the project of their folder, and what a request to them runs.

use super::node;
use super::tool_class;
use crate::launch::CommandClass;
use crate::launch::Script;
use crate::launch::ScriptCode;
use crate::launch::ScriptLanguage;
use crate::launch::is_python_launcher;
use crate::launch::option_words;
use crate::launch::program_name;
use crate::launch::python_module;

/// How a tool that starts the project of its folder shows the project's code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppServer {
    /// A request to it already runs the project's code.
    Runs,
    /// It only delivers files. A browser has to run them.
    Delivers,
}

/// By the tool and the words that make it serve. No word: whatever its arguments are.
const SERVERS: &[(&str, &[&str], AppServer)] = &[
    ("astro", &["dev"], AppServer::Runs),
    ("daphne", &[], AppServer::Runs),
    ("fastapi", &["dev", "run"], AppServer::Runs),
    ("flask", &["run"], AppServer::Runs),
    ("gunicorn", &[], AppServer::Runs),
    ("hypercorn", &[], AppServer::Runs),
    ("nest", &["start"], AppServer::Runs),
    ("netlify", &["dev"], AppServer::Runs),
    ("next", &["dev", "start"], AppServer::Runs),
    ("nuxt", &["dev", "preview", "start"], AppServer::Runs),
    ("rails", &["s", "server"], AppServer::Runs),
    ("remix", &["dev", "vite:dev"], AppServer::Runs),
    ("remix-serve", &[], AppServer::Runs),
    ("streamlit", &["run"], AppServer::Runs),
    ("svelte-kit", &["dev"], AppServer::Runs),
    ("uvicorn", &[], AppServer::Runs),
    ("vercel", &["dev"], AppServer::Runs),
    ("wrangler", &["dev"], AppServer::Runs),
    ("astro", &["preview"], AppServer::Delivers),
    ("browser-sync", &[], AppServer::Delivers),
    ("craco", &["start"], AppServer::Delivers),
    ("expo", &["start"], AppServer::Delivers),
    ("http-server", &[], AppServer::Delivers),
    ("live-server", &[], AppServer::Delivers),
    ("ng", &["serve"], AppServer::Delivers),
    ("react-scripts", &["start"], AppServer::Delivers),
    ("serve", &[], AppServer::Delivers),
    ("vue-cli-service", &["serve"], AppServer::Delivers),
    ("webpack", &["serve"], AppServer::Delivers),
    ("webpack-dev-server", &[], AppServer::Delivers),
];

/// Which Python application the server loads, rather than the whole project around it.
pub fn served_script<'a>(tool: &str, args: &'a [String]) -> Option<Script<'a>> {
    let binary = program_name(tool);
    let mut words = option_words(args, |option| takes_value(&binary, option));
    let code = match binary.as_str() {
        "flask" => {
            let mut app = None;
            loop {
                let (word, value) = words.next()?;
                match word {
                    "-A" | "--app" => app = value,
                    "run" => break,
                    _ if !word.starts_with('-') => return None,
                    _ => {}
                }
            }
            application(app?)?
        }
        "fastapi" | "streamlit" => {
            let mut operands = words.filter_map(|(word, _)| (!word.starts_with('-')).then_some(word));
            match operands.next()? {
                "dev" if binary == "fastapi" => {}
                "run" => {}
                _ => return None,
            }
            let file = operands.next()?;
            if !file.ends_with(".py") {
                return None;
            }
            ScriptCode::File(file)
        }
        "uvicorn" | "hypercorn" | "gunicorn" | "daphne" => {
            let (app, _) = words.find(|(word, _)| !word.starts_with('-'))?;
            if !app.contains(':') && !matches!(binary.as_str(), "gunicorn" | "hypercorn") {
                return None;
            }
            application(app)?
        }
        _ => return None,
    };
    Some(Script { language: ScriptLanguage::Python, code })
}

/// The colon of a drive letter does not introduce an application name.
fn application(app: &str) -> Option<ScriptCode<'_>> {
    let name = app.rsplit_once(':').filter(|(name, rest)| name.len() != 1 || !rest.starts_with(['/', '\\']))
        .map_or(app, |(name, _)| name);
    if name.ends_with(".py") {
        return Some(ScriptCode::File(name));
    }
    let module = name.split('.').all(|part| {
        part.starts_with(|ch: char| ch == '_' || ch.is_alphabetic())
            && part.chars().all(|ch| ch == '_' || ch.is_alphanumeric())
    });
    module.then_some(ScriptCode::Module(name))
}

fn takes_value(binary: &str, option: &str) -> bool {
    const VALUES: &[&str] = &[
        "--access-log", "--access-logfile", "--app", "--app-dir", "--backlog", "--bind", "--certfile", "--chdir",
        "--config", "--env-file", "--error-logfile", "--fd", "--forwarded-allow-ips", "--graceful-timeout", "--host",
        "--http", "--interface", "--keep-alive", "--keyfile", "--lifespan", "--limit-concurrency", "--limit-max-requests",
        "--log-config", "--loop", "--log-level", "--loglevel", "--name", "--pid", "--port", "--pythonpath", "--reload-dir",
        "--reload-exclude", "--reload-include", "--root-path", "--server.address", "--server.port", "--ssl-certfile",
        "--ssl-keyfile", "--threads", "--timeout", "--timeout-keep-alive", "--uds", "--worker-class", "--workers", "--ws",
    ];
    VALUES.contains(&option) && !(binary == "uvicorn" && option == "--access-log")
        || matches!((binary, option),
            ("flask", "-A" | "-e") | ("gunicorn", "-b" | "-c" | "-k" | "-n" | "-p" | "-t" | "-w")
            | ("hypercorn", "-b" | "-c" | "-k" | "-w") | ("daphne", "-b" | "-e" | "-p" | "-u" | "-v"))
}

pub fn app_server(program: &str, args: &[String]) -> Option<AppServer> {
    if tool_class(program, args) == Some(CommandClass::Utility) {
        return None;
    }
    let binary = program_name(program);
    if binary == "node" {
        let (tool, tail) = node::known_package_tool(args)?;
        return app_server(&tool, tail);
    }
    let words = || args.iter().map(String::as_str).filter(|arg| !arg.starts_with('-'));
    let first = words().next();
    if is_python_launcher(&binary) {
        return match python_module(args) {
            Some(("http.server", _)) => Some(AppServer::Delivers),
            Some((module, tail)) => app_server(module, tail),
            None => words().any(|word| word == "runserver").then_some(AppServer::Runs)
                .filter(|_| words().any(|word| word.ends_with("manage.py"))),
        };
    }
    match binary.as_str() {
        // Alone they serve, but not with another command.
        "vite" => (!matches!(first, Some("build" | "optimize"))).then_some(AppServer::Delivers),
        "parcel" => (!matches!(first, Some("build" | "watch"))).then_some(AppServer::Delivers),
        "nuxt" | "astro" if first.is_none() => Some(AppServer::Runs),
        "electron" => first.map(|_| AppServer::Runs),
        "php" => (args.first().is_some_and(|arg| arg == "-S") || words().take(2).eq(["artisan", "serve"]))
            .then_some(AppServer::Runs),
        _ => SERVERS
            .iter()
            .find(|(tool, commands, _)| {
                // Flask takes options with values in front of its command.
                let named = |word: &str| commands.contains(&word);
                let is_named = if binary == "flask" { words().any(named) } else { first.is_some_and(named) };
                *tool == binary && (commands.is_empty() || is_named)
            })
            .map(|(_, _, server)| *server),
    }
}
