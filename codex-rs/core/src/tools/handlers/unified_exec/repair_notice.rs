//! Owns how host notices are joined in a command receipt's repair_notice.

pub(super) fn append_notice(
    target: &mut Option<String>,
    separator: &str,
    notice: impl AsRef<str> + Into<String>,
) {
    if let Some(previous) = target {
        previous.push_str(separator);
        previous.push_str(notice.as_ref());
    } else {
        *target = Some(notice.into());
    }
}

/// Puts a notice the call already carried before the receipt's own.
pub(super) fn prepend_notice(target: &mut Option<String>, notice: Option<String>) {
    if let Some(notice) = notice {
        *target = Some(match target.take() {
            Some(receipt) => format!("{notice}\n{receipt}"),
            None => notice,
        });
    }
}
