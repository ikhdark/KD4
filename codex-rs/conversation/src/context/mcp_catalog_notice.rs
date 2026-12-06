use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::BTreeSet;

pub const MCP_DISCOVERY_COMPLETE_NOTICE: &str =
    "MCP discovery is complete: no servers are pending, failed, or cancelled. Earlier incomplete-discovery notices no longer apply.";

const OPEN: &str = "<mcp_catalog_availability>\n";
const CLOSE: &str = "\n</mcp_catalog_availability>";
const LEGACY_PREFIX: &str =
    "MCP discovery is incomplete. Already advertised tools remain usable. Pending servers: ";
const LEGACY_SEPARATOR: &str = ". Failed or cancelled servers: ";
const LEGACY_SUFFIX: &str = ". A later step may discover more capabilities.";

pub fn mcp_catalog_incomplete_notice<'a>(
    pending: impl IntoIterator<Item = &'a str>,
    failed: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let pending = pending.into_iter().collect::<BTreeSet<_>>();
    let failed = failed.into_iter().collect::<BTreeSet<_>>();
    (!pending.is_empty() || !failed.is_empty()).then(|| {
        let pending: Vec<_> = pending.into_iter().collect();
        let failed: Vec<_> = failed.into_iter().collect();
        format!("{LEGACY_PREFIX}{pending:?}{LEGACY_SEPARATOR}{failed:?}{LEGACY_SUFFIX}")
    })
}

#[derive(PartialEq, Eq)]
enum Availability {
    Complete,
    Incomplete { pending: Vec<String>, failed: Vec<String> },
}

fn normalize_incomplete_notice(body: &str) -> Option<Availability> {
    let lists = body
        .strip_prefix(LEGACY_PREFIX)?
        .strip_suffix(LEGACY_SUFFIX)?;
    let (mut pending, rest) = decode_debug_names(lists)?;
    let (mut failed, rest) = decode_debug_names(rest.strip_prefix(LEGACY_SEPARATOR)?)?;
    if !rest.is_empty() || (pending.is_empty() && failed.is_empty()) {
        return None;
    }
    pending.sort_unstable();
    pending.dedup();
    failed.sort_unstable();
    failed.dedup();
    Some(Availability::Incomplete { pending, failed })
}

/// Consume a Rust debug array without treating punctuation inside a quoted
/// name as notice syntax. Rust string escapes are not all valid JSON escapes.
fn decode_debug_names(input: &str) -> Option<(Vec<String>, &str)> {
    let mut rest = input.strip_prefix('[')?;
    let mut names = Vec::new();
    if let Some(tail) = rest.strip_prefix(']') {
        return Some((names, tail));
    }

    loop {
        rest = rest.strip_prefix('"')?;
        let mut name = String::new();
        loop {
            let special = rest.find(['\\', '"'])?;
            name.push_str(&rest[..special]);
            let (delimiter, tail) = rest[special..].split_at(1);
            rest = tail;
            if delimiter == "\"" {
                break;
            }
            let escape = rest.chars().next()?;
            rest = &rest[escape.len_utf8()..];
            name.push(match escape {
                '\\' | '"' => escape,
                '0' => '\0',
                't' => '\t',
                'n' => '\n',
                'r' => '\r',
                'u' => {
                    let (hex, tail) = rest.strip_prefix('{')?.split_once('}')?;
                    rest = tail;
                    char::from_u32(u32::from_str_radix(hex, 16).ok()?)?
                }
                _ => return None,
            });
        }
        names.push(name);
        if let Some(tail) = rest.strip_prefix(']') {
            // Unknown or noncanonical notices must not be used to suppress a
            // real catalog transition.
            let consumed = &input[..input.len() - tail.len()];
            return (format!("{names:?}") == consumed).then_some((names, tail));
        }
        rest = rest.strip_prefix(", ")?;
    }
}

fn availability_text(item: &ResponseItem) -> Option<&str> {
    let ResponseItem::Message { role, content, phase: None, .. } = item else {
        return None;
    };
    let [ContentItem::InputText { text }] = content.as_slice() else {
        return None;
    };
    (role == "developer" && text.starts_with(OPEN) && text.ends_with(CLOSE))
        .then_some(text.as_str())
}

fn normalized_body(text: &str) -> Option<Availability> {
    let body = text.strip_prefix(OPEN)?.strip_suffix(CLOSE)?;
    if body == MCP_DISCOVERY_COMPLETE_NOTICE {
        return Some(Availability::Complete);
    }
    normalize_incomplete_notice(body)
}

/// Compare recognized notices without rewriting either message.
pub fn same_mcp_catalog_availability(previous: &str, next: &str) -> bool {
    normalized_body(previous).is_some_and(|previous| {
        normalized_body(next).is_some_and(|next| previous == next)
    })
}

/// Keep the first occurrence, byte for byte, in each run of equivalent
/// catalog states. Preserve distinct transitions in sampling so a new state
/// can append without rewriting the provider's accepted prefix. On an
/// explicit reset, older snapshots are superseded by the latest recognized
/// state; unknown notices and canonical history stay intact.
pub(crate) fn project_mcp_catalog_notices(items: &mut Vec<ResponseItem>, reset: bool) {
    if reset {
        let Some(baseline) = items
            .iter()
            .rposition(|item| availability_text(item).and_then(normalized_body).is_some())
        else {
            return;
        };
        let mut index = 0;
        items.retain(|item| {
            let position = index;
            index += 1;
            // The baseline was recognized above; anything later is unknown or
            // not a notice. Keep both without decoding their bodies again.
            position >= baseline || availability_text(item).and_then(normalized_body).is_none()
        });
        return;
    }

    let mut previous = None;
    items.retain(|item| {
        let Some(text) = availability_text(item) else {
            return true;
        };
        let Some(body) = normalized_body(text) else {
            // An unrecognized status must not be used to suppress another.
            previous = None;
            return true;
        };
        if previous.as_ref() == Some(&body) {
            return false;
        }
        previous = Some(body);
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(body: &str) -> ResponseItem {
        ResponseItem::Message {
            id: None,
            role: "developer".into(),
            content: vec![ContentItem::InputText { text: format!("{OPEN}{body}{CLOSE}") }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    #[test]
    fn availability_projects_recognized_states_without_rewriting_notices() {
        let a = "quoted \"name\" with separator . Failed or cancelled servers: ";
        let b = "control \u{1b}";
        let repeated = vec![b, a, b];
        let original = notice(&format!("{LEGACY_PREFIX}{repeated:?}{LEGACY_SEPARATOR}[]{LEGACY_SUFFIX}"));
        let same = notice(&mcp_catalog_incomplete_notice([a, b], []).unwrap());
        let complete = notice(MCP_DISCOVERY_COMPLETE_NOTICE);
        let unknown = notice("Unknown status");
        assert!(same_mcp_catalog_availability(
            availability_text(&original).unwrap(),
            availability_text(&same).unwrap(),
        ));
        assert!(!same_mcp_catalog_availability(
            availability_text(&complete).unwrap(),
            availability_text(&same).unwrap(),
        ));
        let mut items = vec![original.clone(), same.clone(), complete.clone(), unknown.clone()];
        project_mcp_catalog_notices(&mut items, false);
        assert_eq!(items, vec![original.clone(), complete, unknown.clone()]);
        let mut items = vec![original, unknown.clone(), same.clone(), unknown.clone()];
        project_mcp_catalog_notices(&mut items, true);
        assert_eq!(items, vec![unknown.clone(), same, unknown]);
        let mut items = vec![notice("unrecognized")];
        let expected = items.clone();
        project_mcp_catalog_notices(&mut items, true);
        assert_eq!(items, expected);
    }
}
