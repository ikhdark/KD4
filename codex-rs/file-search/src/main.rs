use std::io;
use std::io::IsTerminal;
use std::io::Write;
use std::num::NonZero;
use std::path::Path;
use std::path::PathBuf;

use clap::ArgAction;
use clap::Parser;
use codex_file_search::FileMatch;
use codex_file_search::FileSearchIncompletenessDetail;
use codex_file_search::FileSearchIncompletenessReason;
use codex_file_search::FileSearchOptions;
use codex_file_search::FileSearchResults;
use codex_file_search::run;
use serde_json::json;

const MAX_LISTING_BYTES: usize = 64 * 1024;

/// Fuzzy matches filenames under a directory.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Whether to output results in JSON format.
    #[clap(long, default_value = "false", requires = "pattern")]
    json: bool,

    /// Maximum number of results or, without a pattern, immediate directory entries.
    #[clap(long, short = 'l', default_value = "64")]
    limit: NonZero<usize>,

    /// Directory to search.
    #[clap(long, short = 'C')]
    cwd: Option<PathBuf>,

    /// Include matching file indices in the output.
    #[arg(long, default_value = "false", requires = "pattern")]
    compute_indices: bool,

    /// Number of fuzzy-matcher worker threads.
    #[clap(long, default_value = "2")]
    threads: NonZero<usize>,

    /// Exclude patterns.
    #[arg(short, long, action = ArgAction::Append, requires = "pattern")]
    exclude: Vec<String>,

    /// Search pattern.
    pattern: Option<String>,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let reporter = StdioReporter {
        write_output_as_json: cli.json,
        show_indices: cli.compute_indices && std::io::stdout().is_terminal(),
    };
    run_main(cli, &reporter)?;
    Ok(())
}

fn run_main(
    Cli {
        pattern,
        limit,
        cwd,
        compute_indices,
        json: _,
        exclude,
        threads,
    }: Cli,
    reporter: &StdioReporter,
) -> anyhow::Result<()> {
    let search_directory = match cwd {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    let pattern_text = match pattern {
        Some(pattern) => pattern,
        None => {
            reporter.warn_no_search_pattern(&search_directory);

            list_directory(&search_directory, limit.get(), reporter)?;
            return Ok(());
        }
    };

    let FileSearchResults {
        total_match_count,
        matches,
        walk_complete,
        incompleteness_reasons,
        incompleteness_details,
        ..
    } = run(
        &pattern_text,
        vec![search_directory],
        FileSearchOptions {
            limit,
            exclude,
            threads,
            compute_indices,
            respect_gitignore: true,
        },
        /*cancel_flag*/ None,
    )?;
    let match_count = matches.len();

    for file_match in matches {
        reporter.report_match(&file_match);
    }
    if total_match_count > match_count {
        reporter.warn_matches_truncated(total_match_count, match_count);
    }
    if !walk_complete {
        reporter.warn_walk_incomplete(&incompleteness_reasons, &incompleteness_details);
    }

    Ok(())
}

fn list_directory(
    search_directory: &Path,
    limit: usize,
    reporter: &StdioReporter,
) -> io::Result<()> {
    let mut output = io::stdout().lock();
    let mut total_bytes = 0;
    for (shown_entries, entry) in std::fs::read_dir(search_directory)?.enumerate() {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        let line_bytes = name.len() + 1;
        if shown_entries == limit || total_bytes + line_bytes > MAX_LISTING_BYTES {
            output.flush()?;
            reporter.warn_listing_truncated(shown_entries);
            break;
        }
        writeln!(output, "{name}")?;
        total_bytes += line_bytes;
    }
    Ok(())
}

struct StdioReporter {
    write_output_as_json: bool,
    show_indices: bool,
}

impl StdioReporter {
    fn report_match(&self, file_match: &FileMatch) {
        println!("{}", self.render_match(file_match));
    }

    fn render_match(&self, file_match: &FileMatch) -> String {
        if self.write_output_as_json {
            #[allow(clippy::unwrap_used)]
            return serde_json::to_string(file_match).unwrap();
        }
        if self.show_indices {
            #[allow(clippy::expect_used)]
            let indices = file_match
                .indices
                .as_ref()
                .expect("--compute-indices was specified");
            // `indices` is guaranteed to be sorted in ascending order. Instead
            // of calling `contains` for every character (which would be O(N^2)
            // in the worst-case), walk through the `indices` vector once while
            // iterating over the characters.
            let mut indices_iter = indices.iter().peekable();
            let mut rendered = String::new();

            for (i, c) in file_match.path.to_string_lossy().chars().enumerate() {
                match indices_iter.peek() {
                    Some(next) if **next == i as u32 => {
                        rendered.push_str("\x1b[1m");
                        rendered.push(c);
                        rendered.push_str("\x1b[0m");
                        indices_iter.next();
                    }
                    _ => rendered.push(c),
                }
            }
            rendered
        } else {
            file_match.path.to_string_lossy().into_owned()
        }
    }

    fn warn_matches_truncated(&self, total_match_count: usize, shown_match_count: usize) {
        if self.write_output_as_json {
            let value = json!({"matches_truncated": true});
            #[allow(clippy::unwrap_used)]
            let json = serde_json::to_string(&value).unwrap();
            println!("{json}");
        } else {
            eprintln!(
                "Warning: showing {shown_match_count} out of {total_match_count} results. Provide a more specific pattern or increase the --limit.",
            );
        }
    }

    fn warn_no_search_pattern(&self, search_directory: &Path) {
        eprintln!(
            "No search pattern specified. Showing the contents of the current directory ({}):",
            search_directory.to_string_lossy()
        );
    }

    fn warn_listing_truncated(&self, shown_entries: usize) {
        eprintln!(
            "Warning: directory listing truncated after {shown_entries} entries. Provide a search pattern or increase --limit (listing output is capped at {MAX_LISTING_BYTES} bytes)."
        );
    }

    fn warn_walk_incomplete(
        &self,
        reasons: &[FileSearchIncompletenessReason],
        details: &[FileSearchIncompletenessDetail],
    ) {
        if self.write_output_as_json {
            println!(
                "{}",
                json!({
                    "walk_incomplete": true,
                    "incompleteness_reasons": reasons,
                    "incompleteness_details": details,
                })
            );
        } else {
            eprintln!(
                "Warning: the directory walk was incomplete; matching files may be missing. Narrow the search directory or check for inaccessible paths."
            );
            for detail in details {
                let FileSearchIncompletenessDetail {
                    reason,
                    occurrences,
                    path,
                    message,
                    ..
                } = detail;
                if let Some(path) = path {
                    eprintln!("  {reason:?} ({occurrences}) at {path:?}: {message:?}");
                } else {
                    eprintln!("  {reason:?} ({occurrences}): {message:?}");
                }
            }
        }
    }
}

