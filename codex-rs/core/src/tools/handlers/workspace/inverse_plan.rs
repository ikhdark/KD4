//! Owns computing the edit that undoes a session's own changes.

use std::path::Path;
use std::time::Duration;

use codex_apply_patch::mutation_continuity_identity;
use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use serde_json::Value;
use serde_json::json;
use sqlx::Row;
use sqlx::SqlitePool;

use super::ledger::hash;
use super::ledger::key;

// Rebase the reverse diff (post -> pre) over edits (post -> current).
// Use LF-inclusive slices to retain exact terminators. No fuzzy relocation.
fn invert(pre: &str, post: &str, current: &str) -> Result<String, Value> {
    let a = post.split_inclusive('\n').collect::<Vec<_>>();
    let b = pre.split_inclusive('\n').collect::<Vec<_>>();
    let mut c = current.split_inclusive('\n').collect::<Vec<_>>();
    let mut config = similar::TextDiff::configure();
    config.timeout(Duration::from_millis(200));
    let own = config.diff_slices(&a, &b);
    let other = config.diff_slices(&a, &c);
    let changes = |op: &&similar::DiffOp| !matches!(op, similar::DiffOp::Equal { .. });
    let mut edits = Vec::new();
    let mut it = other.ops().iter().filter(changes).peekable();
    let mut offset = 0isize;
    for op in own.ops().iter().filter(changes) {
        let old = op.old_range();
        while let Some(x) = it.peek() {
            let r = x.old_range();
            if r.start > old.end {
                break;
            }
            if r.end >= old.start {
                return Err(
                    json!({"reason":"adjacent or overlapping edit","inverse":op.old_range(),"restore":b[op.new_range()],"intervening":r,"observed":c[x.new_range()]}),
                );
            }
            offset += x.new_range().len() as isize - r.len() as isize;
            it.next();
        }
        let i = old
            .start
            .checked_add_signed(offset)
            .ok_or(json!("offset overflow"))?;
        if c.get(i..i + old.len()) != Some(&a[old.clone()]) {
            return Err(json!("preimage mismatch"));
        }
        edits.push((i..i + old.len(), op.new_range()));
    }

    for (dst, src) in edits.into_iter().rev() {
        c.splice(dst, b[src].iter().copied());
    }
    Ok(c.concat())
}

pub(super) async fn plan(
    db: &SqlitePool,
    owner: &str,
    fs: &dyn ExecutorFileSystem,
    requested: &PathUri,
    endpoint: &PathUri,
    path: &Path,
    turns: Option<&[String]>,
) -> Result<Value, Value> {
    // A previously owned spelling may now point to a different owned file.
    // Include its own history to detect retargeting, not as another input.
    let mut rows = sqlx::query(
        "SELECT seq,turn,pre,post,endpoint FROM mutations WHERE owner=? AND
         (endpoint IN (?,?) OR (endpoint IS NULL AND path=?)) ORDER BY seq DESC LIMIT 257",
    )
    .bind(owner)
    .bind(endpoint.as_str())
    .bind(requested.as_str())
    .bind(key(path))
    .fetch_all(db)
    .await
    .map_err(|e| json!(e.to_string()))?;
    if rows.len() > 256 {
        return Err(json!("too many changes"));
    }
    if let Some(turns) = turns {
        rows.retain(|row| turns.contains(&row.get(1)));
    }
    if rows.is_empty() {
        return Err(json!("no matching owned history"));
    }
    if rows.iter().any(|row| row.get::<Option<&str>, _>(4) != Some(endpoint.as_str())) {
        return Err(json!("workspace endpoint changed or legacy identity unavailable"));
    }
    // Read through the user's spelling, not a symlink or junction target
    // discovered by canonicalization. Bind the bytes to the opened object.
    let original = match fs.read_file_bounded_no_follow(requested, 8 << 20, None).await {
        Ok(Some((bytes, Some(opened)))) => {
            let opened = PathUri::from_host_native_path(&opened)
                .map_err(|e| json!(e.to_string()))?;
            if opened != *endpoint {
                return Err(json!("opened workspace endpoint differs from recorded identity"));
            }
            Some(String::from_utf8(bytes).map_err(|e| json!(e.to_string()))?)
        }
        Ok(Some((_, None))) => return Err(json!("missing opened workspace identity")),
        Ok(None) => return Err(json!("workspace file is unstable or exceeds the ledger limit")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(json!(error.to_string())),
    };
    if mutation_continuity_identity(fs, requested, None).await.as_deref().ok() != Some(endpoint.as_str()) {
        return Err(json!("workspace endpoint changed or unavailable"));
    }
    let mut current = original.clone();
    for row in rows {
        // Fetch one reversible event at a time and verify its immutable endpoints.
        let event = sqlx::query(
            "SELECT before_text,after_text FROM mutations WHERE seq=? AND owner=? AND endpoint=?",
        )
        .bind(row.get::<i64, _>(0))
        .bind(owner)
        .bind(endpoint.as_str())
        .fetch_one(db)
        .await
        .map_err(|e| json!(e.to_string()))?;
        let pre: Option<String> = event.get(0);
        let post: Option<String> = event.get(1);
        if pre.as_deref().map(hash) != row.get::<Option<String>, _>(2)
            || post.as_deref().map(hash) != row.get::<Option<String>, _>(3)
        {
            return Err(json!("ledger digest mismatch"));
        }
        current = if post == current {
            pre
        } else if let (Some(a), Some(b), Some(c)) = (pre, post, current) {
            Some(invert(&a, &b, &c)?)
        } else {
            return Err(json!("create/delete endpoint changed"));
        };
    }
    if current == original {
        return Ok(Value::Null);
    }
    Ok(match (original, current) {
        (Some(old), Some(new)) if !old.is_empty() => {
            json!(["replace", [path, hash(&old), old, new, 1]])
        }
        (Some(old), None) => {
            // A rollback of a deletion has no live leaf to recover the original case from.
            let opened = endpoint.to_abs_path().map_err(|e| json!(e.to_string()))?;
            let leaf = opened.as_path().file_name().ok_or_else(|| json!("missing workspace leaf"))?;
            json!(["remove", [path.with_file_name(leaf), hash(&old)]])
        }
        (None, Some(new)) => json!(["add", [path, new]]),
        _ => {
            return Err(json!(
                "empty replacement preimage requires manual inversion"
            ));
        }
    })
}
