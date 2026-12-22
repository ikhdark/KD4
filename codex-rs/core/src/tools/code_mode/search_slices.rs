//! JavaScript string coordinates for the exact bodies in a delivered page.
//! Keep native byte coordinates, match order and source evidence unchanged.
use serde_json::Value;
use serde_json::json;

#[derive(Clone, Copy)]
struct Body<'a> {
    result: usize,
    hydration: Option<usize>,
    start: u64,
    text: &'a str,
}

fn range(value: &Value) -> Option<(u64, u64)> {
    let r = &value["canonical_range"];
    Some((r["start"].as_u64()?, r["end"].as_u64()?))
}

impl<'a> Body<'a> {
    fn new(result: usize, hydration: Option<usize>, value: &'a Value) -> Option<Self> {
        let (start, end) = range(value)?;
        let text = value["text"].as_str()?;
        (end.checked_sub(start)? == text.len() as u64).then_some(Self {
            result,
            hydration,
            start,
            text,
        })
    }

    fn covers(&self, start: u64, end: u64) -> bool {
        self.start <= start && end <= self.start + self.text.len() as u64
    }
}

fn slices(
    result: usize,
    value: &Value,
    previous: &[Body<'_>],
    budget: &mut usize,
) -> Option<Value> {
    let hits = value["matches"].as_array()?;
    let ranges = value["hydrated_ranges"].as_array()?;
    if hits.is_empty()
        || hits.len() > codex_tool_artifacts::ARTIFACT_SEARCH_MAX_RESULTS
        || ranges.len() > codex_tool_artifacts::ARTIFACT_SEARCH_MAX_RESULTS
        || value["matches_returned"].as_u64() != Some(hits.len() as u64)
        || value["coverage_complete"] != true
    {
        return None;
    }
    let mut rows = Vec::with_capacity(hits.len());
    let mut needed = false;
    // Matches are ordered and nonoverlapping. Walk each UTF-8 prefix once,
    // even when many terms land on a very long generated line.
    let mut cursor = None;
    for hit in hits {
        let a = hit["start_byte"].as_u64()?;
        let b = hit["end_byte"].as_u64()?;
        if a >= b {
            return None;
        }
        let mut owners = ranges.iter().enumerate().filter(|(_, v)| {
            range(v).is_some_and(|(lo, hi)| lo <= a && b <= hi)
        });
        let (index, window) = owners.next()?;
        if owners.next().is_some() {
            return None;
        }
        let body = if window["shared"] == true {
            let (start, end) = range(window)?;
            let mut candidates = previous.iter().filter(|row| row.covers(start, end));
            let body = *candidates.next()?;
            if candidates.next().is_some() {
                return None;
            }
            needed = true;
            body
        } else {
            Body::new(result, Some(index), window)?
        };
        let key = (body.result, body.hydration);
        let (offset, units) = match cursor {
            Some((prior, offset, units)) if prior == key => {
                needed = true;
                (offset, units)
            }
            _ => (0, 0),
        };
        let left = (a - body.start) as usize;
        let right = (b - body.start) as usize;
        *budget = budget.checked_sub(right.checked_sub(offset)?)?;
        // get() refuses boundaries inside a scalar; never round a byte hit.
        let start = units + body.text.get(offset..left)?.encode_utf16().count();
        let end = start + body.text.get(left..right)?.encode_utf16().count();
        cursor = Some((key, right, end));
        needed |= start != left || end != right;
        rows.push((body.result, body.hydration, start, end));
    }
    needed.then(|| json!({
        "columns": ["result_index", "hydrated_range_index", "start_utf16", "end_utf16"],
        "in_match_order": rows,
    }))
}

pub(super) fn mappings(output: &Value) -> Vec<(usize, Value)> {
    if !output["source_sha256"].is_string() && !output["canonical_sha256"].is_string() {
        return Vec::new();
    }
    let Some(results) = output["results"].as_array() else {
        return Vec::new();
    };
    let mut budget = 8 * 1024 * 1024;
    let mut prior = Vec::new();
    let mut mappings = Vec::new();
    for (i, row) in results.iter().enumerate() {
        if !codex_tool_artifacts::ToolOutputSelectorResult::is_complete_row(row) {
            continue;
        }
        if row["selector"]["kind"] == "search" {
            let value = &row["value"];
            if value.get("utf16_slices").is_none()
                && let Some(mapping) = slices(i, value, &prior, &mut budget)
            {
                mappings.push((i, mapping));
            }
            if let Some(ranges) = value["hydrated_ranges"].as_array() {
                prior.extend(ranges.iter().enumerate().filter_map(|(j, range)| {
                    Body::new(i, Some(j), range)
                }));
            }
        } else if let Some(body) = Body::new(i, None, row) {
            prior.push(body);
        }
    }
    mappings
}
