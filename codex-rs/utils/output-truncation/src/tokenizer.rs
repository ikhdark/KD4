// Maximum decoded length among ordinary ranks in the vendored o200k_base.tiktoken.
// Keep this bound in sync if the fixed projection vocabulary changes.
const MAX_ORDINARY_TOKEN_BYTES: usize = 128;

/// Count ordinary text in o200k-base, the fixed vocabulary for this output
/// projection budget. This is not a provider/model-specific usage count.
/// Strings resembling special tokens are counted as literal tool output.
pub fn model_token_count(text: &str) -> usize {
    tiktoken_rs::o200k_base_singleton()
        .ordinary_token_byte_edges(text, 0, 0)
        .0
}

/// Exact through the limit, then a single overflow sentinel. An input too
/// large even at the vocabulary's longest token cannot reach the exact
/// tokenizer, including a giant single-regex-piece payload.
pub fn model_token_count_capped(text: &str, limit: usize) -> usize {
    let overflow = limit.saturating_add(1);
    if text.len() > limit.saturating_mul(MAX_ORDINARY_TOKEN_BYTES) {
        overflow
    } else {
        tiktoken_rs::o200k_base_singleton().ordinary_token_count_capped(text, limit)
    }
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
/// `limit`. Check admission exactly when a whole packet might fit. Callers own
/// the hard cap; a zero truncation budget never admits a nonempty packet.
pub fn truncate_model_text_at_lines_with_limits(
    text: &str,
    limit: usize,
    whole_packet_limit: usize,
    line_offset: usize,
    total_lines: usize,
    artifact_id: Option<&str>,
) -> (String, Option<(usize, usize)>) {
    truncate_model_text_with_attribution(
        text, limit, whole_packet_limit, line_offset, total_lines, artifact_id,
        OutputAttribution::default(),
    )
}

/// Exact producer-supplied byte positions in one diagnostic text item. Never
/// construct these records by interpreting subprocess output or display text.
#[derive(Default)]
pub struct OutputAttribution<'a> {
    pub source_frames: &'a [SourceFrame],
    pub search_records: &'a [SearchRecord<'a>],
}

/// The producer's label is `label_start..body_start`, including its newline.
pub struct SourceFrame {
    pub label_start: usize,
    pub body_start: usize,
    pub body_end: usize,
}

/// The range covers a declared search record or envelope containing these
/// hits. Partly omitted ranges never contribute to the annotated count.
pub struct SearchRecord<'a> {
    pub start: usize,
    pub end: usize,
    pub path: &'a str,
    pub hits: usize,
}

/// As with the generic truncator, selectors address the original text, not
/// the optional display annotations. Enrichment never displaces source text
/// or expands the token budget.
pub fn truncate_model_text_with_attribution(
    text: &str,
    limit: usize,
    whole_packet_limit: usize,
    line_offset: usize,
    total_lines: usize,
    artifact_id: Option<&str>,
    attribution: OutputAttribution<'_>,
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
    let head_limit = limit / 2;
    let tail_limit = limit - head_limit;
    let max_whole_bytes = whole_packet_limit.saturating_mul(MAX_ORDINARY_TOKEN_BYTES);
    let (head, tail) = if text.len() > max_whole_bytes {
        // Even the longest tokens cannot make this capture fit. Tokenize
        // separate edge samples so BPE scratch cannot grow with a giant regex
        // piece in the discarded middle. The samples need not tokenize like
        // the original across the cuts; the final joined packet is counted.
        let head_end = text.ceil_char_boundary(head_limit * MAX_ORDINARY_TOKEN_BYTES);
        let tail_start =
            text.floor_char_boundary(text.len() - tail_limit * MAX_ORDINARY_TOKEN_BYTES);
        if head_end <= tail_start {
            let (_, head, _) = bpe.ordinary_token_byte_edges(&text[..head_end], head_limit, 0);
            let (_, _, tail) = bpe.ordinary_token_byte_edges(&text[tail_start..], 0, tail_limit);
            (head, tail)
        } else {
            // UTF-8 rounding made the samples overlap. The whole capture is
            // still within one character of the budget-derived byte bound.
            let (_, head, tail) = bpe.ordinary_token_byte_edges(text, head_limit, tail_limit);
            (head, tail)
        }
    } else {
        let (count, head, tail) = bpe.ordinary_token_byte_edges(text, head_limit, tail_limit);
        if count <= whole_packet_limit {
            return (text.to_string(), None);
        }
        (head, tail)
    };
    let prefix_lengths = |sizes: &mut dyn Iterator<Item = usize>| {
        let mut lengths = vec![0];
        for size in sizes {
            lengths.push(lengths.last().copied().unwrap_or(0) + size);
        }
        lengths
    };
    let head_lengths = prefix_lengths(&mut head.into_iter());
    let tail_lengths = prefix_lengths(&mut tail.into_iter().rev());
    let newline_count = count_newlines(text);
    let initial_cut = |retained: usize| {
        let head = retained / 2;
        let tail = retained - head;
        // A token may split a UTF-8 character. Keep valid source seams.
        (
            text.floor_char_boundary(head_lengths[head]),
            text.ceil_char_boundary(text.len() - tail_lengths[tail]),
        )
    };

    // Advance the line counts with the moving seams rather than scanning
    // both retained slices again on each exact-token fit attempt.
    let fit = |budget: usize| {
        let evidence_reserve = (budget / 2).min(8);
        let mut retained = budget;
        let mut cut = initial_cut(retained);
        let mut head_newlines = count_newlines(&text[..cut.0]);
        let mut tail_newlines = count_newlines(&text[cut.1..]);
        loop {
            let (head, tail) = cut;
            let first = head_newlines + 1 + line_offset;
            let last = newline_count - tail_newlines + 1 + line_offset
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
            let next = initial_cut(retained);
            head_newlines -= count_newlines(&text[next.0..cut.0]);
            tail_newlines -= count_newlines(&text[cut.1..next.1]);
            cut = next;
        }
    };

    let (mut packet, (head, tail), lines, marker) = fit(limit);
    if head < tail && marker != "…" {
        let label = omitted_tail_label(text, head, tail, attribution.source_frames);
        let counts = omitted_search_counts(text, head, tail, attribution.search_records);
        let enrich = |counts: &str, label: &str| {
            if counts.is_empty() && label.is_empty() {
                return None;
            }
            let candidate = format!("{}{marker}{counts}{label}{}", &text[..head], &text[tail..]);
            (model_token_count(&candidate) <= limit).then_some(candidate)
        };
        if let Some(enriched) = enrich(&counts, label)
            .or_else(|| if counts.is_empty() { None } else { enrich("", label) })
            .or_else(|| if label.is_empty() { None } else { enrich(&counts, "") })
        {
            packet = enriched;
        }
    }
    (packet, Some(lines))
}

fn omitted_tail_label<'a>(text: &'a str, head: usize, tail: usize, frames: &[SourceFrame]) -> &'a str {
    const MAX_FRAMES: usize = 256;
    if frames.len() > MAX_FRAMES {
        return "";
    }
    let mut matches = frames.iter().filter_map(|frame| {
        if head > frame.label_start
            || frame.label_start >= frame.body_start
            || frame.body_start > tail
            || tail >= frame.body_end
            || frame.body_start - frame.label_start > 2048
            || !text.is_char_boundary(frame.body_end)
        {
            return None;
        }
        let label = text.get(frame.label_start..frame.body_start)?;
        (label.starts_with("[source ") && label.ends_with("]\n")
            && !label[..label.len() - 1].contains('\n')).then_some(label)
    });
    match (matches.next(), matches.next()) {
        (Some(label), None) => label,
        _ => "",
    }
}

fn omitted_search_counts(text: &str, head: usize, tail: usize, records: &[SearchRecord<'_>]) -> String {
    const MAX_RECORDS: usize = 256;
    const MAX_FILES: usize = 16;
    if records.len() > MAX_RECORDS {
        return String::new();
    }
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for record in records {
        if record.start < head || record.end > tail || record.start >= record.end
            || record.hits == 0 || record.path.is_empty() || record.path.len() > 512
            || text.get(record.start..record.end).is_none()
        {
            continue;
        }
        let total = counts.entry(record.path).or_default();
        *total = total.saturating_add(record.hits);
        if counts.len() > MAX_FILES {
            // A partial file inventory would misrepresent the declared rows.
            return String::new();
        }
    }
    if counts.is_empty() {
        return String::new();
    }
    serde_json::to_string(&counts).map_or_else(
        |_| String::new(),
        |counts| format!("Omitted hits by file: {counts}\n"),
    )
}

fn count_newlines(text: &str) -> usize {
    text.bytes().filter(|&byte| byte == b'\n').count()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_model_count_matches_complete_ordinary_encoding() {
        let bpe = tiktoken_rs::o200k_base_singleton();
        let fragments = [
            "plain prose", "'s", "  ", "\r\n\t", "\u{3000}\u{00a0}X", "世界💡",
            "012345", "<|endoftext|>", "<|endofprompt|>", "é", "\n", "!",
        ];
        let mut texts = vec![String::new(), "z".repeat(32_768), "\r\n\t".repeat(4_096)];
        for seed in 0_u32..32 {
            let mut state = seed;
            texts.push((0..48).map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                fragments[((state >> 16) as usize) % fragments.len()]
            }).collect());
        }
        for text in texts {
            let tokens = bpe.encode_ordinary(&text);
            let count = tokens.len();
            assert_eq!(model_token_count(&text), count);
            assert_eq!(bpe.decode_bytes(&tokens).unwrap(), text.as_bytes());
            let first_nonshortcut = text.len().div_ceil(MAX_ORDINARY_TOKEN_BYTES);
            for limit in [
                0, 1, first_nonshortcut, count / 2, count.saturating_sub(1), count,
                count.saturating_add(1), usize::MAX,
            ] {
                let expected = count.min(limit.saturating_add(1));
                assert_eq!(model_token_count_capped(&text, limit), expected, "bytes={}, limit={limit}", text.len());
            }
        }
        let marker = "<|endoftext|>";
        assert_eq!(bpe.encode_with_special_tokens(marker).len(), 1);
        assert!(model_token_count(marker) > 1);
        assert_eq!(model_token_count_capped(marker, 1), 2);
        let giant = "a".repeat(16 * MAX_ORDINARY_TOKEN_BYTES + 1);
        assert_eq!(model_token_count_capped(&giant, 16), 17);
    }
}
