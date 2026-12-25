//! Renders approved command prefixes within a text budget.

use std::io;

const MAX_RENDERED_PREFIXES: usize = 100;

const MAX_SCANNED_PREFIXES: usize = 4 * MAX_RENDERED_PREFIXES;

const MAX_ALLOW_PREFIX_TEXT_BYTES: usize = 5000;

const TRUNCATED_MARKER: &str = "...\n[Some commands were truncated]";

pub fn format_allow_prefixes(prefixes: Vec<Vec<String>>) -> Option<String> {
    let mut prefixes: Vec<_> = prefixes
        .into_iter()
        .map(|prefix| {
            let bytes = prefix.iter().map(String::len).sum::<usize>();
            (prefix.len(), bytes, prefix)
        })
        .collect();
    prefixes.sort_unstable();
    prefixes.dedup();

    let (mut output, truncated) = render_allow_prefixes(&prefixes, MAX_ALLOW_PREFIX_TEXT_BYTES);
    if truncated {
        let prefix_budget = MAX_ALLOW_PREFIX_TEXT_BYTES - TRUNCATED_MARKER.len() - 1;
        if output.len() > prefix_budget {
            // Reserving space for the marker can make a previously fitting
            // entry too large. Reconsider later candidates in that case.
            (output, _) = render_allow_prefixes(&prefixes, prefix_budget);
        }
        if !output.is_empty() {
            output.push(b'\n');
        }
        output.extend_from_slice(TRUNCATED_MARKER.as_bytes());
    }
    String::from_utf8(output).ok()
}

fn render_allow_prefixes(
    prefixes: &[(usize, usize, Vec<String>)],
    byte_budget: usize,
) -> (Vec<u8>, bool) {
    let mut output = Vec::new();
    let mut rendered = 0;
    let mut truncated = prefixes.len() > MAX_RENDERED_PREFIXES;
    for (_, raw_bytes, prefix) in prefixes.iter().take(MAX_SCANNED_PREFIXES) {
        let start = output.len();
        // Include quotes, separators, brackets and list prefix before touching
        // any argument. Escaping can expand this lower bound.
        let separator = usize::from(!output.is_empty());
        let minimum = raw_bytes
            .saturating_add(prefix.len().saturating_mul(2))
            .saturating_add(prefix.len().saturating_sub(1).saturating_mul(2))
            .saturating_add(4 + separator);
        if minimum > byte_budget - start {
            truncated = true;
            continue;
        }
        if separator != 0 {
            output.push(b'\n');
        }
        if write_command_prefix(&mut PrefixDisplayWriter(&mut output, byte_budget), prefix).is_err()
        {
            output.truncate(start);
            truncated = true;
            continue;
        }
        rendered += 1;
        if rendered == MAX_RENDERED_PREFIXES {
            break;
        }
    }

    (output, truncated)
}

struct PrefixDisplayWriter<'a>(&'a mut Vec<u8>, usize);

impl io::Write for PrefixDisplayWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.1 - self.0.len() {
            return Err(io::Error::other("approved prefix display limit exceeded"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn write_command_prefix(mut out: impl io::Write, prefix: &[String]) -> io::Result<()> {
    out.write_all(b"- [")?;
    for (index, token) in prefix.iter().enumerate() {
        if index != 0 {
            out.write_all(b", ")?;
        }
        serde_json::to_writer(&mut out, token).map_err(io::Error::other)?;
    }
    out.write_all(b"]")
}
