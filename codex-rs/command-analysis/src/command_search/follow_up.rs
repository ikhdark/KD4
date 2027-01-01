//! Owns the read-only ripgrep search that covers what a finished search left out.

use std::path::Path;
use std::path::PathBuf;

use super::rg_arguments::RgArgumentRoles;
use super::suggestions::RgPathErrors;
use crate::command_syntax::is_rg_program;

const MAX_FOLLOW_UPS: usize = 3;

/// What the finished search did not look at, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeftOut {
    /// A path that does not exist, and the only existing one like it.
    Moved { requested: String, found: String },
    /// A path with a wildcard, which ripgrep takes literally.
    Wildcard(String),
    /// Hidden directories below the searched paths.
    Hidden(Vec<String>),
}

pub struct FollowUp {
    pub left_out: LeftOut,
    /// Arguments of `rg`, proven to be read-only.
    pub args: Vec<String>,
}

/// One search for each path that an rg command of the launch names and could not open.
/// `commands` are the argument lists of the launch as written.
pub fn for_path_errors(commands: &[Vec<String>], errors: &RgPathErrors, cwd: &Path) -> Vec<FollowUp> {
    let mut found = Vec::new();
    for argv in commands.iter().filter(|argv| argv.first().is_some_and(|program| is_rg_program(program))) {
        let roles = RgArgumentRoles::parse_with_input(argv, /*stdin_may_be_readable*/ false);
        if !roles.searches {
            continue;
        }
        for operand in roles.path_indices.iter().map(|&index| &argv[index]) {
            let (left_out, roots, globs) = if codex_utils_absolute_path::has_path_wildcards(operand) {
                let Some((root, globs)) = wildcard_search(operand, cwd) else { continue };
                (LeftOut::Wildcard(operand.clone()), vec![root], globs)
            } else if let Some(only) = errors.only_suggestion(operand) {
                if !cwd.join(only).starts_with(cwd) || Path::new(only).is_absolute() {
                    continue;
                }
                let left_out = LeftOut::Moved { requested: operand.clone(), found: only.to_owned() };
                (left_out, vec![only.to_owned()], Vec::new())
            } else {
                continue;
            };
            // The caller's own globs would decide together with these which files count.
            if !globs.is_empty() && argv.iter().any(|arg| {
                arg.starts_with("-g") || ["--glob", "--iglob", "-G"].iter().any(|flag| arg.starts_with(flag))
            }) {
                continue;
            }
            if found.iter().any(|known: &FollowUp| known.left_out == left_out) {
                continue;
            }
            if let Some(args) = search_args(argv, &roles, &globs, false, &roots) {
                found.push(FollowUp { left_out, args });
            }
            if found.len() == MAX_FOLLOW_UPS {
                return found;
            }
        }
    }
    found
}

/// The same search in the hidden directories that it skipped.
pub fn for_hidden_directories(argv: &[String], directories: &[PathBuf], cwd: &Path) -> Option<FollowUp> {
    let roles = RgArgumentRoles::parse_with_input(argv, /*stdin_may_be_readable*/ false);
    let roots = directories.iter()
        .map(|path| path.strip_prefix(cwd).unwrap_or(path).to_str().map(|path| path.replace('\\', "/")))
        .collect::<Option<Vec<_>>>()?;
    let args = search_args(argv, &roles, &[], true, &roots)?;
    Some(FollowUp { left_out: LeftOut::Hidden(roots), args })
}

/// The directory before the first wildcard, and globs for the matching files and the files in
/// matching directories. Globs count from the working directory.
fn wildcard_search(operand: &str, cwd: &Path) -> Option<(String, Vec<String>)> {
    let operand = operand.replace('\\', "/");
    let operand = operand.trim_start_matches("./").trim_end_matches('/');
    let fixed = operand.split('/').take_while(|part| !codex_utils_absolute_path::has_path_wildcards(part))
        .collect::<Vec<_>>();
    if Path::new(operand).is_absolute() || fixed.contains(&"..") || operand.contains(['[', ']', '{', '}', '!']) {
        return None;
    }
    let root = if fixed.is_empty() { ".".to_owned() } else { fixed.join("/") };
    cwd.join(&root).is_dir().then(|| (root, vec![format!("/{operand}"), format!("/{operand}/**")]))
}

/// The options and the pattern of `argv` with `roots` in place of its own paths.
fn search_args(
    argv: &[String],
    roles: &RgArgumentRoles<'_>,
    globs: &[String],
    hidden: bool,
    roots: &[String],
) -> Option<Vec<String>> {
    if roles.uses_stdin || roles.has_path_list || roots.is_empty() || roots.iter().any(|root| root.starts_with('-')) {
        return None;
    }
    let mut args = vec!["--no-config".to_owned()];
    args.extend(globs.iter().flat_map(|glob| ["-g".to_owned(), glob.clone()]));
    args.extend(hidden.then(|| "--hidden".to_owned()));
    args.extend(argv.iter().enumerate().skip(1)
        .filter(|(index, _)| !roles.path_indices.contains(index))
        .map(|(_, arg)| arg.clone()));
    args.extend_from_slice(roots);
    let mut whole = vec!["rg".to_owned()];
    whole.extend_from_slice(&args);
    codex_shell_command::is_safe_command::is_known_safe_direct_argv(&whole).then_some(args)
}
