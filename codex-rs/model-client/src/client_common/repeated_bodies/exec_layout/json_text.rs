//! Reversible display of the text that a JSON result carries in escaped strings.
//!
//! Every key, scalar and receipt field stays where it was. Only three kinds of
//! value are shown literally: one long string, a list of search hits by file,
//! and a before/after pair, whose shared lines are then shown once.

use serde_json::Value;

use super::json_formats::json_blocks;

const HEAD: &str = "JSON display; each block ends ⟦/⟧.";
const TEXT_HELP: &str = " ⟦text⟧: one LF-joined string.";
const FILES_HELP: &str = " ⟦files K⟧: array of {K,count,lines}; a K row, then its lines; (count) only if it differs.";
const HUNK_HELP: &str = " ⟦@@ -b,m +a,n⟧: {before:{start:b,count:m,text},after:{start:a,count:n,text},text_included:true} as a unified diff.";

const TEXT: &str = "⟦text⟧\n";
const FILES: &str = "⟦files ";
const HUNK: &str = "⟦@@ -";
const OPENED: &str = "⟧\n";
const END: &str = "⟦/⟧";
/// Follows a row whose text has no final LF.
const NO_LF: &str = "\\ no LF";

/// Escapes that a block must remove to pay for its two markers.
const MIN_ESCAPES: usize = 24;
/// Cells of the line table. Larger changes show all old rows, then all new ones.
const MAX_LINE_PAIRS: usize = 40_000;

pub(super) fn project(s: &str) -> Option<String> {
    // Most outputs hold none of the three. Do not parse those on every request.
    if !s.contains("\\n") && !s.contains("\"lines\":[\"") {
        return None;
    }
    let body = json_blocks(s, "", |value| {
        let display = hunk(value).or_else(|| files(value)).or_else(|| text(value))?;
        Some((value.to_string(), display))
    })?;
    let mut display = String::from(HEAD);
    for (marker, help) in [(TEXT, TEXT_HELP), (FILES, FILES_HELP), (HUNK, HUNK_HELP)] {
        if body.contains(marker) {
            display.push_str(help);
        }
    }
    display.push('\n');
    display.push_str(&body);
    Some(display)
}

pub(super) fn restore(s: &str) -> Option<String> {
    let (_, mut rest) = s.strip_prefix(HEAD)?.split_once('\n')?;
    let mut out = String::new();
    while let Some(at) = rest.find('⟦') {
        out.push_str(&rest[..at]);
        let (header, after) = rest[at..].split_once(OPENED)?;
        let (body, after) = after.split_once(END)?;
        if header == TEXT.strip_suffix(OPENED)? {
            out.push_str(&serde_json::to_string(body.strip_suffix('\n')?).ok()?);
        } else if let Some(key) = header.strip_prefix(FILES) {
            out.push_str(&restore_files(key, body)?);
        } else {
            out.push_str(&restore_hunk(header.strip_prefix(HUNK)?, body)?);
        }
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let escapes = text.bytes().filter(|b| matches!(b, b'\n' | b'"' | b'\\' | b'\t')).count();
    (escapes >= MIN_ESCAPES && text.contains('\n')).then(|| format!("{TEXT}{text}\n{END}"))
}

fn hit_row(row: &str) -> bool {
    row.split_once(": ").is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn files(value: &Value) -> Option<String> {
    let rows = value.as_array()?;
    let key = match rows.first()?.as_object()?.keys().next()?.as_str() {
        key @ ("path" | "path_suffix") => key,
        _ => return None,
    };
    let mut display = format!("{FILES}{key}{OPENED}");
    for row in rows {
        let row = row.as_object()?;
        if !row.keys().map(String::as_str).eq([key, "count", "lines"]) {
            return None;
        }
        let (path, count, lines) = (row[key].as_str()?, row["count"].as_u64()?, row["lines"].as_array()?);
        // Each row is either a file or one of its hits, never possibly both.
        if path.is_empty() || path.ends_with(')') || path.contains(['\r', '\n']) || hit_row(path) {
            return None;
        }
        display.push_str(path);
        if count != lines.len() as u64 {
            display.push_str(&format!(" ({count})"));
        }
        display.push('\n');
        for line in lines {
            let line = line.as_str().filter(|line| hit_row(line) && !line.contains(['\r', '\n']))?;
            display.push_str(line);
            display.push('\n');
        }
    }
    display.push_str(END);
    Some(display)
}

fn restore_files(key: &str, body: &str) -> Option<String> {
    let mut files: Vec<(&str, Option<u64>, Vec<&str>)> = Vec::new();
    for row in body.strip_suffix('\n')?.split('\n') {
        if hit_row(row) {
            files.last_mut()?.2.push(row);
            continue;
        }
        let counted = row.strip_suffix(')').and_then(|row| row.rsplit_once(" ("));
        files.push(match counted {
            Some((path, count)) => (path, Some(count.parse().ok()?), Vec::new()),
            None => (row, None, Vec::new()),
        });
    }
    let mut out = Vec::new();
    for (path, count, lines) in files {
        let count = count.unwrap_or(lines.len() as u64);
        let (path, lines) = (serde_json::to_string(path).ok()?, serde_json::to_string(&lines).ok()?);
        out.push(format!("{{\"{key}\":{path},\"count\":{count},\"lines\":{lines}}}"));
    }
    Some(format!("[{}]", out.join(",")))
}

fn side(value: &Value) -> Option<(u64, u64, &str)> {
    let side = value.as_object()?;
    if !side.keys().map(String::as_str).eq(["start", "count", "text"]) {
        return None;
    }
    Some((side["start"].as_u64()?, side["count"].as_u64()?, side["text"].as_str()?))
}

fn hunk(value: &Value) -> Option<String> {
    let pair = value.as_object()?;
    if !pair.keys().map(String::as_str).eq(["before", "after", "text_included"]) || pair["text_included"] != true {
        return None;
    }
    let (b, m, before) = side(&pair["before"])?;
    let (a, n, after) = side(&pair["after"])?;
    let mut display = format!("{HUNK}{b},{m} +{a},{n}{OPENED}");
    for (sign, line) in changed_lines(before, after) {
        display.push(sign);
        match line.strip_suffix('\n') {
            Some(line) => display.push_str(line),
            None => display.push_str(&format!("{line}\n{NO_LF}")),
        }
        display.push('\n');
    }
    display.push_str(END);
    Some(display)
}

fn restore_hunk(header: &str, body: &str) -> Option<String> {
    let (before, after) = header.split_once(" +")?;
    let mut sides = Vec::new();
    for range in [before, after] {
        let (start, count) = range.split_once(',')?;
        sides.push((start.parse::<u64>().ok()?, count.parse::<u64>().ok()?, String::new()));
    }
    let mut rows = body.split_inclusive('\n').peekable();
    while let Some(row) = rows.next() {
        let mut line = row.get(1..)?;
        if rows.peek().is_some_and(|next| next.strip_suffix('\n') == Some(NO_LF)) {
            line = line.strip_suffix('\n')?;
            rows.next();
        }
        let shown_on = match row.as_bytes()[0] {
            b' ' => [true, true],
            b'-' => [true, false],
            b'+' => [false, true],
            _ => return None,
        };
        for (side, shown) in sides.iter_mut().zip(shown_on) {
            if shown {
                side.2.push_str(line);
            }
        }
    }
    let side = |(start, count, text): &(u64, u64, String)| {
        Some(format!("{{\"start\":{start},\"count\":{count},\"text\":{}}}", serde_json::to_string(text).ok()?))
    };
    Some(format!("{{\"before\":{},\"after\":{},\"text_included\":true}}", side(&sides[0])?, side(&sides[1])?))
}

/// Any pairing of equal lines restores both sides, so a cheaper one only costs tokens.
fn changed_lines<'a>(before: &'a str, after: &'a str) -> Vec<(char, &'a str)> {
    let old: Vec<&str> = before.split_inclusive('\n').collect();
    let new: Vec<&str> = after.split_inclusive('\n').collect();
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[head..].iter().rev().zip(new[head..].iter().rev()).take_while(|(a, b)| a == b).count();
    let (gone, added) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    let mut rows: Vec<(char, &str)> = old[..head].iter().map(|line| (' ', *line)).collect();
    let (mut i, mut j) = (0, 0);
    if gone.len() * added.len() <= MAX_LINE_PAIRS {
        // Longest common lines of the remaining suffixes.
        let width = added.len() + 1;
        let mut common = vec![0_u16; (gone.len() + 1) * width];
        for i in (0..gone.len()).rev() {
            for j in (0..added.len()).rev() {
                common[i * width + j] = if gone[i] == added[j] {
                    common[(i + 1) * width + j + 1] + 1
                } else {
                    common[(i + 1) * width + j].max(common[i * width + j + 1])
                };
            }
        }
        while i < gone.len() && j < added.len() {
            if gone[i] == added[j] {
                rows.push((' ', gone[i]));
                (i, j) = (i + 1, j + 1);
            } else if common[(i + 1) * width + j] >= common[i * width + j + 1] {
                rows.push(('-', gone[i]));
                i += 1;
            } else {
                rows.push(('+', added[j]));
                j += 1;
            }
        }
    }
    rows.extend(gone[i..].iter().map(|line| ('-', *line)));
    rows.extend(added[j..].iter().map(|line| ('+', *line)));
    rows.extend(old[old.len() - tail..].iter().map(|line| (' ', *line)));
    rows
}
