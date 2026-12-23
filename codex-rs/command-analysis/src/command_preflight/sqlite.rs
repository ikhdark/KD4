//! Qualify bare sort keys only in flat, grouped, read-only join reports.
//! Do not open the database during preflight or guess from table names.

use std::sync::LazyLock;

use regex_lite::Regex;

// Match the entire statement. No output aliases (including implicit aliases),
// comments, subqueries, quoted identifiers, wildcards or compound statements.
// String arguments cannot contain dots, so only actual columns match COLUMN.
static REPORT: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let id = r"[a-z_][a-z_0-9]*";
    let column = format!(r"{id}\.{id}");
    let arg = r"(?:[0-9]+|'[a-z_0-9 -]*')";
    let function = r"(?:count|sum|avg|min|max|total|substr|date|time|datetime|round)";
    let item = format!(
        r"(?:{column}|{function}\(\s*(?:\*|{column}(?:\s*[/=]\s*[0-9]+)?)(?:\s*,\s*{arg})*\s*\))"
    );
    let table = format!(r"{id}(?:\s+(?:as\s+)?{id})?");
    let join = format!(r"\s+(?:(?:left|inner)\s+)?join\s+{table}\s+on\s+{column}\s*=\s*{column}");
    let key = format!(r"(?:{id}\.)?{id}(?:\s+(?:asc|desc))?");
    Regex::new(&format!(
        r"(?i)^\s*select\s+({item}(?:\s*,\s*{item})*)\s+from\s+{table}(?:{join})+\s+group\s+by\s+({id})\.{id}\s+order\s+by\s+({key}(?:\s*,\s*{key})*)(?:\s+limit\s+[0-9]+)?\s*;?\s*$"
    )).ok()
});

static COLUMN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)([a-z_][a-z_0-9]*)\.([a-z_][a-z_0-9]*)").ok());

pub(super) fn qualify_order_by(query: &str) -> Option<(String, String)> {
    if !query.is_ascii() || query.len() > 8192 {
        return None;
    }
    let captures = REPORT.as_ref()?.captures(query)?;
    let projection = captures.get(1)?;
    let owner = captures.get(2)?.as_str();
    let order = captures.get(3)?;
    // Index once: a long sort list must not rescan the query for each key.
    let mut projected = std::collections::HashSet::new();
    let mut competing = std::collections::HashSet::new();
    for column in COLUMN.as_ref()?.captures_iter(&query[..order.start()]) {
        if !column[1].eq_ignore_ascii_case(owner) {
            competing.insert(column[2].to_ascii_lowercase());
        } else if column.get(0)?.end() <= projection.end() {
            projected.insert(column[2].to_ascii_lowercase());
        }
    }
    let mut keys = Vec::new();
    for term in order.as_str().split(',') {
        let key = term.split_ascii_whitespace().next()?;
        if key.contains('.') {
            keys.push(term.to_owned());
            continue;
        }
        // The grouped relation must also be the only observed source of
        // this projected column, including references inside functions.
        let name = key.to_ascii_lowercase();
        if !projected.contains(&name)
            || competing.contains(&name)
            || matches!(
                name.as_str(),
                "current_date" | "current_time" | "current_timestamp" | "null" | "true" | "false"
            )
        {
            return None;
        }
        keys.push(term.replacen(key, &format!("{owner}.{key}"), 1));
    }
    let qualified = keys.join(",");
    if qualified == order.as_str() {
        return None;
    }
    let mut repaired = query.to_owned();
    repaired.replace_range(order.range(), &qualified);
    Some((
        repaired,
        format!("ORDER BY {} -> {qualified}", order.as_str()),
    ))
}
