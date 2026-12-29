//! Owns what a package manager or an environment tool starts through `run`, `exec` and their kind.

use super::node_project_option_takes_value;

/// Options that change nothing about the command.
const NEUTRAL: &[&str] = &["-y", "--yes", "-q", "--quiet", "-s", "--silent", "--no-install", "--offline"];

fn takes_value(binary: &str, option: &str) -> bool {
    node_project_option_takes_value(binary, option)
        || matches!(
            (binary, option),
            ("uv" | "uvx", "--directory" | "--project" | "--python" | "-p" | "--with" | "--with-editable"
                | "--with-requirements" | "--env-file" | "--group" | "--extra" | "--from")
                | ("poetry", "--directory" | "-C" | "--project" | "-P")
                | ("dotenv", "-e" | "-c" | "-v")
                | ("env-cmd", "-e" | "-f" | "-r")
                | ("conda", "--name" | "-n" | "--prefix" | "-p" | "--cwd")
        )
}

/// What the wrapper selects for its command, and that command. The command is empty where the
/// options hide it, and there is no result for a tool or a call that starts none.
pub(in crate::launch) fn wrapped_command(
    binary: &str,
    args: &[String],
) -> Option<(Vec<String>, Vec<String>)> {
    let verbs: &[&str] = match binary {
        "npx" | "bunx" | "pnpx" | "uvx" | "cross-env" | "cross-env-shell" | "dotenv" | "env-cmd" => &[],
        "npm" | "pnpm" | "yarn" | "bun" => &["exec", "x", "dlx"],
        "uv" | "poetry" | "pipenv" | "conda" => &["run"],
        "bundle" => &["exec"],
        _ => return None,
    };
    let is_node = !matches!(binary, "uv" | "uvx" | "poetry" | "pipenv" | "conda" | "bundle");
    let mut starts = verbs.is_empty();
    let mut selected = Vec::new();
    let mut rest = args;
    while let Some((arg, tail)) = rest.split_first() {
        if arg == "--" && starts {
            return Some((selected, tail.to_vec()));
        }
        if is_node && matches!(arg.as_str(), "-c" | "--call") {
            break;
        }
        // `cross-env CI=1 npm test`
        if binary.starts_with("cross-env") && arg.contains('=') {
            rest = tail;
            continue;
        }
        if arg.starts_with('-') {
            let width = if takes_value(binary, arg) { 2.min(rest.len()) } else { 1 };
            if !NEUTRAL.contains(&arg.as_str()) {
                selected.extend_from_slice(&rest[..width]);
            }
            rest = &rest[width..];
        } else if starts {
            let mut child = rest.to_vec();
            // `npx vitest@3` names a version, `@scope/tool` does not.
            if is_node && let Some(at) = child[0].rfind('@').filter(|at| *at > 0) {
                child[0].truncate(at);
            }
            return Some((selected, child));
        } else if verbs.contains(&arg.as_str()) {
            starts = true;
            rest = tail;
        } else {
            return None;
        }
    }
    starts.then(|| (selected, Vec::new()))
}
