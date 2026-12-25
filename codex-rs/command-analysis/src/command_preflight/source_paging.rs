//! Owns the advisory about paging source with a shell.

use crate::command_syntax::matches_ignore_ascii_case;

pub(super) fn source_paging_advisory(argv_commands: &[Vec<String>]) -> Option<&'static str> {
    let mut reads = 0;
    let mut paged = false;
    for argv in argv_commands {
        let (program, args) = argv.split_first()?;
        if program.eq_ignore_ascii_case("Get-Content") {
            // Encoding conversions, byte streams and live tails are not native
            // UTF-8 snapshot reads. Do not suggest replacing their semantics.
            if args.iter().any(|arg| {
                arg.starts_with('-')
                    && !["-LiteralPath", "-Path", "-TotalCount", "-Head"]
                        .iter()
                        .any(|allowed| arg.eq_ignore_ascii_case(allowed))
            }) {
                return None;
            }
            reads += 1;
            paged |= args.windows(2).any(|pair| {
                matches_ignore_ascii_case(&pair[0], &["-TotalCount", "-Head"])
                    && pair[1].parse::<usize>().is_ok()
            });
        } else if program.eq_ignore_ascii_case("Select-Object") {
            if args.is_empty()
                || args.len() % 2 != 0
                || !args.as_chunks::<2>().0.iter().all(|pair| {
                    matches_ignore_ascii_case(&pair[0], &["-Skip", "-First"])
                        && pair[1].parse::<usize>().is_ok()
                })
            {
                return None;
            }
            paged = true;
        } else {
            // Mixed scripts may transform data or mutate state. Leave them alone.
            return None;
        }
    }
    (reads > 0 && paged).then_some(
        "Source-read advisory: this shell read runs unchanged. For later UTF-8 reads, batch 1-based inclusive read_file line selectors (-Skip N starts at N+1); check each result and file_complete, and recover omissions from the snapshot. Keep shell-specific semantics and don't reread delivered data.",
    )
}
