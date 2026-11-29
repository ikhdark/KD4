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

fn normalize_incomplete_notice(body: &str) -> Option<String> {
    let (pending, failed) = body
        .strip_prefix(LEGACY_PREFIX)?
        .strip_suffix(LEGACY_SUFFIX)?
        .split_once(LEGACY_SEPARATOR)?;
    // The legacy producer rendered Rust debug arrays. Only normalize arrays
    // we can decode and round-trip exactly; unfamiliar forms stay untouched.
    fn decode(body: &str) -> Option<Vec<String>> {
        let names: Vec<String> = serde_json::from_str(body).ok()?;
        (format!("{names:?}") == body).then_some(names)
    }
    let pending = decode(pending)?;
    let failed = decode(failed)?;
    mcp_catalog_incomplete_notice(
        pending.iter().map(String::as_str),
        failed.iter().map(String::as_str),
    )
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

fn normalized_body(text: &str) -> Option<std::borrow::Cow<'_, str>> {
    let body = text.strip_prefix(OPEN)?.strip_suffix(CLOSE)?;
    if body == MCP_DISCOVERY_COMPLETE_NOTICE {
        return Some(std::borrow::Cow::Borrowed(body));
    }
    normalize_incomplete_notice(body).map(std::borrow::Cow::Owned)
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
    let baseline = if reset {
        items.iter().rposition(|item| availability_text(item).and_then(normalized_body).is_some())
    } else {
        None
    };
    let mut index = 0;
    let mut previous = None;
    items.retain(|item| {
        let position = index;
        index += 1;
        let Some(text) = availability_text(item) else {
            return true;
        };
        let Some(body) = normalized_body(text) else {
            // An unrecognized status must not be used to suppress another.
            previous = None;
            return true;
        };
        if baseline.is_some_and(|baseline| position < baseline)
            || previous.as_deref() == Some(body.as_ref())
        {
            return false;
        }
        previous = Some(body.into_owned());
        true
    });
}
