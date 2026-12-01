/// Count ordinary text in o200k-base, the fixed vocabulary for this output
/// projection budget. This is not a provider/model-specific usage count.
/// Strings resembling special tokens are counted as literal tool output.
pub fn model_token_count(text: &str) -> usize {
    tiktoken_rs::o200k_base_singleton().count_ordinary(text)
}

/// Loads the o200k vocabulary ahead of the first count that needs it. The load
/// takes tens of milliseconds, and projections that exceed their byte shortcut
/// pay it on the critical path of whichever tool result is first. The vocabulary
/// is a process-wide `LazyLock`: a concurrent count waits for this load rather
/// than repeating it, and calling this again is free.
pub fn warm_model_tokenizer() {
    let _ = tiktoken_rs::o200k_base_singleton();
}

/// Keep the head and failure tail, counting the complete rendered packet.
pub fn truncate_model_text(text: &str, limit: usize) -> String {
    truncate_model_text_at_lines(text, limit, 0, text.lines().count())
}

pub fn truncate_model_text_at_lines(
    text: &str,
    limit: usize,
    line_offset: usize,
    total_lines: usize,
) -> String {
    truncate_model_text_at_lines_with_artifact(text, limit, line_offset, total_lines, None)
}

pub fn truncate_model_text_at_lines_with_artifact(
    text: &str,
    limit: usize,
    line_offset: usize,
    total_lines: usize,
    artifact_id: Option<&str>,
) -> String {
    truncate_model_text_at_lines_with_recovery(text, limit, line_offset, total_lines, artifact_id).0
}

/// Returns the actual omitted source lines alongside presentation, even when
/// the budget is too small to display a coordinate marker.
pub fn truncate_model_text_at_lines_with_recovery(
    text: &str,
    limit: usize,
    line_offset: usize,
    total_lines: usize,
    artifact_id: Option<&str>,
) -> (String, Option<(usize, usize)>) {
    truncate_model_text_at_lines_with_limits(
        text,
        limit,
        limit,
        line_offset,
        total_lines,
        artifact_id,
    )
}

/// Retain a whole packet up to `whole_packet_limit`, otherwise truncate to
/// `limit`. Reuse the same encoding for admission and truncation. Callers own
/// the hard cap; a zero truncation budget never admits a nonempty packet.
pub fn truncate_model_text_at_lines_with_limits(
    text: &str,
    limit: usize,
    whole_packet_limit: usize,
    line_offset: usize,
    total_lines: usize,
    artifact_id: Option<&str>,
) -> (String, Option<(usize, usize)>) {
    let all_lines = ||
        (!text.is_empty()).then(|| (line_offset + 1, line_offset + text.lines().count()));
    // Silent projections need neither the vocabulary nor a token vector for
    // output that will be discarded, including logs preceding a script error.
    if limit == 0 {
        return (String::new(), all_lines());
    }
    // Every ordinary token encodes at least one byte, so text this short fits
    // without encoding it or loading the vocabulary.
    let whole_packet_limit = whole_packet_limit.max(limit);
    if text.len() <= whole_packet_limit {
        return (text.to_string(), None);
    }
    let bpe = tiktoken_rs::o200k_base_singleton();
    let tokens = bpe.encode_ordinary(text);
    if tokens.len() <= whole_packet_limit {
        return (text.to_string(), None);
    }
    let newline_count = count_newlines(text);
    let initial_cut = |retained: usize| {
        let head = retained / 2;
        let tail = retained - head;
        // Tokens can split a UTF-8 character. Recover the actual source
        // boundaries rather than retaining a malformed character fragment.
        let head_len = bpe.decode_bytes(&tokens[..head]).map_or(0, |bytes| bytes.len());
        let tail_len = bpe
            .decode_bytes(&tokens[tokens.len() - tail..])
            .map_or(0, |bytes| bytes.len());
        (
            text.floor_char_boundary(head_len),
            text.ceil_char_boundary(text.len() - tail_len),
        )
    };

    let fit = |budget: usize| {
        let evidence_reserve = (budget / 2).min(8);
        let mut retained = budget;
        let mut cut = initial_cut(retained);
        loop {
            let (head, tail) = cut;
            let first = count_newlines(&text[..head]) + 1 + line_offset;
            let last = newline_count - count_newlines(&text[tail..]) + 1 + line_offset
                - usize::from(text[..tail].ends_with('\n'));
            let partial = (head > 0 && !text[..head].ends_with('\n'))
                || (tail < text.len() && !text[..tail].ends_with('\n'));
            let coordinates = format!(
                "\n[omitted lines {first}-{last} of {total_lines}{}",
                if partial { "; boundary lines partially retained" } else { "" }
            );

            // Try the real marker before spending evidence on it. Artifact
            // identifiers are normally short; do not encode arbitrary metadata
            // many times when it cannot usefully fit a projection.
            let marker_budget = budget - evidence_reserve;
            let artifact_marker = artifact_id
                .filter(|id| id.len() <= marker_budget.saturating_mul(4))
                .map(|id| format!("{coordinates}; artifact_id={id}]\n"));
            let marker = artifact_marker
                .filter(|marker| model_token_count(marker) <= marker_budget)
                .or_else(|| {
                    let marker = format!("{coordinates}]\n");
                    (model_token_count(&marker) <= marker_budget).then_some(marker)
                })
                .unwrap_or_else(|| "…".to_owned());

            let packet = format!("{}{marker}{}", &text[..head], &text[tail..]);
            let cost = model_token_count(&packet);
            if cost <= budget || retained == 0 {
                return (packet, cut, (first, last), marker);
            }
            let excess = (cost - budget).min(retained.saturating_sub(32));
            retained = retained.saturating_sub(excess.max(1).max(retained / 100));
            cut = initial_cut(retained);
        }
    };

    let reserve = (limit / 5).min(128);
    // Price optional metadata once against a fixed candidate cut. It cannot
    // change the gap whose filenames and source label it describes.
    if reserve >= 16 {
        let (_, (head, tail), lines, mut marker) = fit(limit - reserve);
        if marker != "…" {
            let files = omitted_file_counts(text, head, tail);
            let label = omitted_source_label(text, head, tail);
            let mut enriched = false;
            // Prefer the tail's attribution if both enrichments cannot fit.
            let label = label.filter(|label| model_token_count(label) < reserve);
            let fits = |marker: &str, files: &str, label: Option<&str>| {
                model_token_count(&format!(
                    "{}{marker}{files}{}{}{}",
                    &text[..head],
                    label.unwrap_or_default(),
                    if label.is_some() { "\n" } else { "" },
                    &text[tail..]
                )) <= limit
            };
            if !files.is_empty() && fits(&marker, &files, label) {
                marker.push_str(&files);
                enriched = true;
            }
            if let Some(label) = label.filter(|label| fits(&marker, "", Some(label))) {
                marker.push_str(label);
                marker.push('\n');
                enriched = true;
            }
            if enriched {
                return (format!("{}{marker}{}", &text[..head], &text[tail..]), Some(lines));
            }
        }
    }

    let (packet, _, lines, _) = fit(limit);
    (packet, Some(lines))
}

fn count_newlines(text: &str) -> usize {
    text.bytes().filter(|&byte| byte == b'\n').count()
}

/// Mirrors the per-body label printed by the code-mode output projection.
const SOURCE_LABEL_PREFIX: &str = "[source {";

/// Last source label that starts and ends in the omitted range.
fn omitted_source_label(text: &str, start: usize, end: usize) -> Option<&str> {
    if text[end..].starts_with(SOURCE_LABEL_PREFIX) {
        return None;
    }
    // Labels are optional bounded enrichment, not a second scan of a large
    // artifact. If the last candidate crosses the seam, don't restore an
    // older label that may belong to a different source.
    let start = text.ceil_char_boundary(start.max(end.saturating_sub(64 * 1024)));
    let offset = text[start..end]
        .rmatch_indices(SOURCE_LABEL_PREFIX)
        .map(|(relative, _)| start + relative)
        .find(|&offset| offset == 0 || text.as_bytes()[offset - 1] == b'\n')?;
    let line = match text[offset..end].split_once('\n') {
        Some((line, _)) => line,
        None if end == text.len() || text.as_bytes()[end] == b'\n' => &text[offset..end],
        None => return None,
    };
    let line = line.trim_end_matches('\r');
    line.ends_with("}]").then_some(line)
}

fn omitted_file_counts(text: &str, start: usize, end: usize) -> String {
    // Report exact counts or nothing. The marker still names the complete
    // omitted range when its optional per-file census would be too costly.
    const SCAN_BYTES: usize = 1024 * 1024;
    if end - start > SCAN_BYTES {
        return String::new();
    }
    let floor = text.ceil_char_boundary(end.saturating_sub(SCAN_BYTES));
    let first = match text[floor..start].rfind('\n') {
        Some(offset) => floor + offset + 1,
        None if floor == 0 || text[..floor].ends_with('\n') => floor,
        None => return String::new(),
    };
    let last = if text[..end].ends_with('\n') {
        end
    } else {
        let ceiling = text.floor_char_boundary(first.saturating_add(SCAN_BYTES).min(text.len()));
        match text[end..ceiling].find('\n') {
            Some(offset) => end + offset,
            None if ceiling == text.len() || text.as_bytes()[ceiling] == b'\n' => ceiling,
            None => return String::new(),
        }
    };
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for line in text[first..last].lines() {
        if let Some(path) = search_result_path(line)
            .filter(|path| !path.is_empty() && !path.contains(['\u{1b}', '\t']))
        {
            *counts.entry(path).or_default() += 1;
        }
    }
    if counts.is_empty() {
        return String::new();
    }
    let mut notice = String::from("Omitted hits by file (includes partial boundary lines):\n");
    let mut shown = 0;
    for (path, count) in &counts {
        if shown == 8 {
            break;
        }
        if path.len() > 160 {
            continue;
        }
        notice.push_str(&format!("{path}: {count}\n"));
        shown += 1;
    }
    if shown < counts.len() {
        notice.push_str(&format!(
            "{} additional files not listed\n",
            counts.len() - shown
        ));
    }
    notice
}


fn search_result_path(line: &str) -> Option<&str> {
    let mut has_separator = false;
    let mut has_whitespace = false;
    let starts_with_digit = line.starts_with(|ch: char| ch.is_ascii_digit());
    let mut previous_colon = None;
    let mut valid_prefix = false;
    let mut digits = true;
    for (index, ch) in line.char_indices() {
        if ch == ':' {
            if let Some(previous) = previous_colon
                && valid_prefix
                && digits
                && index > previous + 1
            {
                return Some(&line[..previous]);
            }
            previous_colon = Some(index);
            valid_prefix = has_separator || !(has_whitespace || starts_with_digit);
            digits = true;
        } else {
            digits &= ch.is_ascii_digit();
            has_separator |= matches!(ch, '/' | '\\');
            has_whitespace |= ch.is_whitespace();
        }
    }
    // Bare paths from rg --files/-l. Do not turn ordinary prose or
    // source lines into invented filenames.
    (!line.is_empty()
        && !has_whitespace
        && (has_separator
            || line.rsplit_once('.').is_some_and(|(base, ext)| {
                !base.is_empty() && !ext.is_empty() && ext.chars().all(char::is_alphanumeric)
            })))
    .then_some(line)
}
