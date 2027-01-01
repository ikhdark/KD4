//! Owns the role of each ripgrep argument.

use std::path::Path;
use std::path::PathBuf;

use crate::command_syntax::is_rg_program;
use crate::command_syntax::rg_option_consumes_next;

pub fn rg_search_path_operands(commands: &[Vec<String>]) -> Option<Vec<String>> {
    let mut saw_search = false;
    let mut operands = Vec::new();
    for argv in commands {
        if !argv.first().is_some_and(|program| is_rg_program(program)) {
            continue;
        }
        let roles = RgArgumentRoles::parse(argv);
        if !roles.searches {
            continue;
        }
        saw_search = true;
        operands.extend(
            roles
                .path_indices
                .into_iter()
                .filter_map(|index| argv.get(index).cloned()),
        );
    }
    saw_search.then_some(operands)
}

pub fn rg_search_path_indices(argv: &[String]) -> Option<Vec<usize>> {
    let roles = RgArgumentRoles::parse(argv);
    roles.searches.then_some(roles.path_indices)
}

/// The `--` that ended a search's options, and the path operands after it.
/// The pattern and a stdin `-` are not path operands.
pub fn rg_search_paths_after_separator(argv: &[String]) -> Option<(usize, Vec<usize>)> {
    let roles = RgArgumentRoles::parse(argv);
    let separator = roles.separator_index.filter(|_| roles.searches)?;
    let paths = roles
        .path_indices
        .into_iter()
        .filter(|&index| index > separator)
        .collect();
    Some((separator, paths))
}

pub(super) struct RgArgumentRoles<'a> {
    pub(super) hidden: bool,
    unrestricted: usize,
    pub(super) path_indices: Vec<usize>,
    pub(super) input_files: Vec<&'a str>,
    pub(super) searches: bool,
    follows_links: bool,
    pub(super) max_depth: Option<usize>,
    pub(super) hidden_advice_has_unmodeled_filters: bool,
    pub(super) no_ignore_global: bool,
    pub(super) no_ignore_parent: bool,
    pub(super) no_ignore_dot: bool,
    pub(super) no_ignore_vcs: bool,
    pub(super) no_ignore_exclude: bool,
    pub(super) no_require_git: bool,
    pub(super) no_config: bool,
    pub(super) files_mode: bool,
    type_list: bool,
    explicit_pattern: bool,
    pub(super) uses_stdin: bool,
    pub(super) has_path_list: bool,
    pub(super) numbered: bool,
    pub(super) matching_paths: bool,
    pub(super) unmodeled_output: bool,
    /// A path that cannot be read leaves no message.
    pub(super) hides_errors: bool,
    /// The `--` that ended option parsing; a later `--` is an operand.
    separator_index: Option<usize>,
}

impl<'a> RgArgumentRoles<'a> {
    pub(super) fn can_resolve_module(&self) -> bool {
        self.searches && !self.files_mode && !self.uses_stdin
            && !self.unmodeled_output && !self.follows_links
    }

    pub(super) fn search_roots(&self, argv: &[String], cwd: &Path) -> Vec<PathBuf> {
        if self.path_indices.is_empty() {
            vec![cwd.to_path_buf()]
        } else {
            self.path_indices.iter().map(|index| cwd.join(&argv[*index])).collect()
        }
    }

    pub(super) fn unresolved_file_inputs(&self, argv: &[String]) -> Vec<&'static str> {
        let mut unresolved = Vec::new();
        for (present, reason) in [
            (self.uses_stdin, "stdin"),
            (self.has_path_list, "ripgrep_path_list"),
            (self.follows_links, "symlink_targets"),
            (!self.no_ignore_global, "global_ignore_configuration"),
            (!self.no_ignore_parent, "parent_ignore_files"),
            (
                !codex_shell_command::is_safe_command::is_known_safe_direct_argv(argv),
                "unsupported_transform_or_options",
            ),
        ] {
            if present {
                unresolved.push(reason);
            }
        }
        unresolved
    }

    fn input_file_or_stdin(&mut self, value: Option<&'a str>) {
        if value == Some("-") {
            self.uses_stdin = true;
        } else {
            self.input_files.extend(value);
        }
    }

    pub(super) fn option(&mut self, flag: &str, value: Option<&'a str>) {
        // Classify only options seen by the argument parser, never option
        // values, patterns or paths after --. Unknown formats fail closed for
        // mixed-result diagnostics without changing any other search policy.
        // In particular, context rows can contain ":number:" in arbitrary
        // nonmatching text, so exclude -A/-B/-C and their long forms.
        match flag {
            "-n" | "--line-number" => self.numbered = true,
            "-N" | "--no-line-number" => self.numbered = false,
            "-l" | "--files-with-matches" => self.matching_paths = true,
            "--color" if value == Some("never") => {}
            "--files" | "--no-config" | "-e" | "--regexp" | "-g" | "--glob" | "--iglob" | "-G" | "--glob-not"
            | "-i" | "--ignore-case" | "-s" | "--case-sensitive" | "-S" | "--smart-case"
            | "-F" | "--fixed-strings" | "-w" | "--word-regexp" | "-x" | "--line-regexp"
            | "-H" | "--with-filename" | "--no-heading" | "--hidden" | "-." | "--no-hidden"
            | "-u" | "--unrestricted" | "--no-ignore" | "--no-ignore-vcs" | "--no-ignore-parent"
            | "--no-ignore-global" | "--no-ignore-dot" | "--no-ignore-exclude" | "--no-require-git"
            | "-t" | "--type" | "-T" | "--type-not" | "-d" | "--max-depth" | "--maxdepth"
            | "-m" | "--max-count" | "-j" | "--threads" | "--max-filesize" | "--sort" | "--sortr"
            | "-M" | "--max-columns" | "--max-columns-preview"
            | "-P" | "--pcre2" | "--engine" | "-L" | "--follow" | "--no-follow" | "--no-stats"
            | "-v" | "--invert-match" | "-o" | "--only-matching" | "--column" | "--no-column"
            | "-a" | "--text" | "--no-messages" | "--no-unicode" | "--crlf" => {}
            _ => self.unmodeled_output = true,
        }
        match flag {
            // `-.` is rg's short spelling of --hidden.
            "--hidden" | "-." => self.hidden = true,
            "--no-hidden" => self.hidden = false,
            "-u" | "--unrestricted" => {
                self.unrestricted += 1;
                self.option("--no-ignore", None);
                if self.unrestricted >= 2 {
                    self.hidden = true;
                }
            }
            "--no-ignore" | "--ignore" => {
                let disabled = flag == "--no-ignore";
                self.no_ignore_global = disabled;
                self.no_ignore_parent = disabled;
                self.no_ignore_dot = disabled;
                self.no_ignore_vcs = disabled;
                self.no_ignore_exclude = disabled;
            }
            "--no-ignore-dot" => self.no_ignore_dot = true,
            "--ignore-dot" => self.no_ignore_dot = false,
            "--no-ignore-vcs" => self.no_ignore_vcs = true,
            "--ignore-vcs" => self.no_ignore_vcs = false,
            "--no-ignore-exclude" => self.no_ignore_exclude = true,
            "--ignore-exclude" => self.no_ignore_exclude = false,
            "--no-require-git" => self.no_require_git = true,
            "--require-git" => self.no_require_git = false,
            "--no-ignore-global" => self.no_ignore_global = true,
            "--ignore-global" => self.no_ignore_global = false,
            "--no-ignore-parent" => self.no_ignore_parent = true,
            "--no-config" => self.no_config = true,
            "--ignore-parent" => self.no_ignore_parent = false,
            "--files" => self.files_mode = true,
            "--type-list" => self.type_list = true,
            "-e" | "--regexp" => self.explicit_pattern = true,
            "-f" | "--file" => {
                self.explicit_pattern = true;
                self.input_file_or_stdin(value);
            }
            "--in" | "--in0" => {
                // The list itself is an input; its entries are additional
                // operands, not covered by the literal argv dependency set.
                self.has_path_list = true;
                self.hidden_advice_has_unmodeled_filters = true;
                self.input_file_or_stdin(value);
            }
            "--ignore-file" => {
                self.input_files.extend(value);
                self.hidden_advice_has_unmodeled_filters = true;
            }
            "-d" | "--max-depth" | "--maxdepth" => {
                self.max_depth = value.and_then(|value| value.parse().ok());
                self.hidden_advice_has_unmodeled_filters |= self.max_depth.is_none();
            }
            // The diagnostic walk does not reconstruct rg's ordered glob,
            // type or other explicit path filters. A candidate would not be
            // attributable to --hidden alone, so do not run the walk.
            "-g" | "--glob" | "--iglob" | "-G" | "--glob-not" | "-t" | "--type" | "-T" | "--type-not"
            | "--max-filesize" | "--one-file-system" => {
                self.hidden_advice_has_unmodeled_filters = true;
            }
            "--no-messages" | "--messages" => self.hides_errors = flag == "--no-messages",
            "-L" | "--follow" => self.follows_links = true,
            "--no-follow" => self.follows_links = false,
            "-h" | "--help" | "-V" | "--version" | "--pcre2-version"
            | "--generate" => self.searches = false,
            _ => {}
        }
    }

    pub(super) fn parse(argv: &'a [String]) -> Self {
        Self::parse_with_input(argv, true)
    }

    pub(super) fn parse_with_input(argv: &'a [String], stdin_may_be_readable: bool) -> Self {
        let mut roles = Self {
            hidden: false,
            unrestricted: 0,
            path_indices: Vec::new(),
            input_files: Vec::new(),
            searches: true,
            follows_links: false,
            max_depth: None,
            hidden_advice_has_unmodeled_filters: false,
            no_ignore_global: false,
            no_ignore_parent: false,
            no_ignore_dot: false,
            no_ignore_vcs: false,
            no_ignore_exclude: false,
            no_require_git: false,
            no_config: false,
            files_mode: false,
            type_list: false,
            explicit_pattern: false,
            uses_stdin: false,
            has_path_list: false,
            numbered: false,
            matching_paths: false,
            unmodeled_output: false,
            hides_errors: false,
            separator_index: None,
        };
        let mut options_finished = false;
        let mut index = 1;
        while let Some(arg) = argv.get(index) {
            if options_finished || !arg.starts_with('-') || arg == "-" {
                roles.path_indices.push(index);
            } else if arg == "--" {
                options_finished = true;
                roles.separator_index = Some(index);
            } else if arg.starts_with("--") {
                let (flag, mut value) = arg
                    .split_once('=')
                    .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
                if value.is_none() && rg_option_consumes_next(flag) {
                    index += 1;
                    value = argv.get(index).map(String::as_str);
                }
                roles.option(flag, value);
            } else {
                // A value-taking short option consumes the rest of its cluster
                // or the next argument. Neither is another option.
                for (offset, flag) in arg.char_indices().skip(1) {
                    let flag_name = format!("-{flag}");
                    if rg_option_consumes_next(&flag_name) {
                        let remainder = &arg[offset + flag.len_utf8()..];
                        let value = if remainder.is_empty() {
                            index += 1;
                            argv.get(index).map(String::as_str)
                        } else {
                            Some(remainder)
                        };
                        roles.option(&flag_name, value);
                        break;
                    }
                    roles.option(&flag_name, None);
                }
            }
            index += 1;
        }
        roles.searches &= !roles.type_list || roles.files_mode;
        if !roles.files_mode && !roles.explicit_pattern && !roles.path_indices.is_empty() {
            roles.path_indices.remove(0);
        }
        // With no explicit path, rg may select a readable stdin stream.
        roles.uses_stdin |= stdin_may_be_readable && !roles.files_mode
            && roles.path_indices.is_empty() && !roles.has_path_list;
        roles.path_indices.retain(|&index| {
            if argv[index] == "-" {
                roles.uses_stdin = true;
                false
            } else {
                true
            }
        });
        roles
    }
}
