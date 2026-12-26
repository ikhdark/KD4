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
const MATCH_LIMIT_RECOVERY: &str =
    "Keep the same pattern, directory, and exclusions.";
const MATCH_LIMIT_INCOMPLETE: &str =
    "This limit covers the matches found so far, not any unread paths.";
const LISTING_ENTRY_LIMIT_RECOVERY: &str = "List the same directory with";
const LISTING_BYTE_LIMIT_RECOVERY: &str =
    "In PowerShell, run Get-ChildItem -LiteralPath <directory> -Force -Name with the directory shown above. This lists its immediate entries, including hidden entries, without the CLI byte cap.";
const WALK_INCOMPLETE: &str =
    "Warning: the directory walk was incomplete; matching files may be missing.";
const WALK_LIMIT_RECOVERY: &str = concat!(
    "The traversal ceilings are fixed; --limit changes only how many observed matches are shown. ",
    "An unchanged walk can hit the same ceiling.",
);
const WALK_ERROR_RECOVERY: &str =
    "Check and resolve reported walk errors before re-examining affected paths.";
const WALK_SCOPE_RECOVERY: &str = concat!(
    "Use an authorized read-only traversal as needed to cover the original scope and preserve its exclusions, ignore rules, and root-relative matching and ranking. ",
    "Use smaller subtrees only if you can preserve those rules and cover the entire required scope. ",
    "Report paths that remain unread.",
);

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

    let results = run(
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
    let mut output = io::stdout().lock();
    match reporter
        .write_search_results(&mut output, &results)
        .and_then(|()| output.flush())
    {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result.map_err(Into::into),
    }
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
        let name = name.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "directory listing contains a name that cannot be represented losslessly as UTF-8")
        })?;
        let line_bytes = name.len() + 1;
        // If both bounds are reached, raising --limit alone cannot recover.
        let bound = if total_bytes + line_bytes > MAX_LISTING_BYTES {
            Some(ListingBound::Bytes)
        } else if shown_entries == limit {
            Some(ListingBound::Entries)
        } else {
            None
        };
        if let Some(bound) = bound {
            output.flush()?;
            reporter.warn_listing_truncated(shown_entries, bound);
            break;
        }
        writeln!(output, "{name}")?;
        total_bytes += line_bytes;
    }
    Ok(())
}

enum ListingBound {
    Entries,
    Bytes,
}

struct StdioReporter {
    write_output_as_json: bool,
    show_indices: bool,
}

impl StdioReporter {
    fn write_search_results(
        &self,
        output: &mut impl Write,
        results: &FileSearchResults,
    ) -> io::Result<()> {
        for file_match in &results.matches {
            self.report_match(output, file_match)?;
        }
        if results.total_match_count > results.matches.len() {
            self.warn_matches_truncated(
                output, results.total_match_count, results.matches.len(), results.walk_complete,
            )?;
        }
        if !results.walk_complete {
            self.warn_walk_incomplete(
                output,
                &results.incompleteness_reasons,
                &results.incompleteness_details,
            )?;
        }
        Ok(())
    }

    fn report_match(&self, output: &mut impl Write, file_match: &FileMatch) -> io::Result<()> {
        if self.write_output_as_json {
            serde_json::to_writer(&mut *output, file_match)?;
            writeln!(output)?;
        } else {
            writeln!(output, "{}", self.render_match(file_match))?;
        }
        Ok(())
    }

    fn render_match(&self, file_match: &FileMatch) -> String {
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

    fn warn_matches_truncated(
        &self,
        output: &mut impl Write,
        total_match_count: usize,
        shown_match_count: usize,
        walk_complete: bool,
    ) -> io::Result<()> {
        if self.write_output_as_json {
            writeln!(output, "{}", json!({"matches_truncated": true}))?;
        } else {
            eprintln!(
                "Warning: showing {shown_match_count} out of {total_match_count} observed results. Rerun with --limit {total_match_count}. {MATCH_LIMIT_RECOVERY}",
            );
            if !walk_complete {
                eprintln!("{MATCH_LIMIT_INCOMPLETE}");
            }
        }
        Ok(())
    }

    fn warn_no_search_pattern(&self, search_directory: &Path) {
        eprintln!(
            "No search pattern specified. Showing the contents of the current directory ({}):",
            search_directory.to_string_lossy()
        );
    }

    fn warn_listing_truncated(&self, shown_entries: usize, bound: ListingBound) {
        let recovery = match bound {
            // Each printed entry costs at least one byte including its newline.
            // A count equal to the byte budget cannot stop this retry first.
            ListingBound::Entries => format!("{LISTING_ENTRY_LIMIT_RECOVERY} --limit {MAX_LISTING_BYTES}."),
            ListingBound::Bytes => LISTING_BYTE_LIMIT_RECOVERY.to_owned(),
        };
        eprintln!(
            "Warning: directory listing truncated after {shown_entries} entries. Listing output is capped at {MAX_LISTING_BYTES} bytes. {recovery}"
        );
    }

    fn warn_walk_incomplete(
        &self,
        output: &mut impl Write,
        reasons: &[FileSearchIncompletenessReason],
        details: &[FileSearchIncompletenessDetail],
    ) -> io::Result<()> {
        if self.write_output_as_json {
            writeln!(
                output,
                "{}",
                json!({
                    "walk_incomplete": true,
                    "incompleteness_reasons": reasons,
                    "incompleteness_details": details,
                })
            )?;
        } else {
            eprintln!("{WALK_INCOMPLETE}");
            if reasons.contains(&FileSearchIncompletenessReason::WalkLimit) {
                eprintln!("{WALK_LIMIT_RECOVERY}");
            }
            if reasons.iter().any(|reason| matches!(
                reason,
                FileSearchIncompletenessReason::TraversalError
                    | FileSearchIncompletenessReason::IgnoreFileError
            )) {
                eprintln!("{WALK_ERROR_RECOVERY}");
            }
            eprintln!("{WALK_SCOPE_RECOVERY}");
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
        Ok(())
    }
}

