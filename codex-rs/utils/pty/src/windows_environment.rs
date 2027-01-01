use std::collections::HashMap;

fn compare_windows_environment_keys(left: &[u16], right: &[u16]) -> std::cmp::Ordering {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CompareStringOrdinal(
            left: *const u16,
            left_len: i32,
            right: *const u16,
            right_len: i32,
            ignore_case: i32,
        ) -> i32;
    }

    if left.is_empty() || right.is_empty() {
        return left.cmp(right);
    }
    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len())) else {
        // Keys this long cannot enter a Windows environment block.
        return left.cmp(right);
    };
    // SAFETY: Both UTF-16 slices are live and passed with their exact lengths.
    match unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) } {
        1 => std::cmp::Ordering::Less,
        2 => std::cmp::Ordering::Equal,
        3 => std::cmp::Ordering::Greater,
        _ => left.cmp(right),
    }
}

/// Windows folds environment names. For ambiguous input, choose the
/// lexicographically last spelling, as shell_environment in codex-protocol does,
/// independent of HashMap iteration order.
pub fn normalized_windows_environment(env: &HashMap<String, String>) -> Vec<(&str, &str)> {
    let mut entries = env
        .iter()
        .map(|(key, value)| (key.encode_utf16().collect::<Vec<_>>(), key, value))
        .collect::<Vec<_>>();
    entries.sort_unstable_by(|(left, a, _), (right, b, _)| {
        compare_windows_environment_keys(left, right).then_with(|| b.cmp(a))
    });
    entries.dedup_by(|(left, _, _), (right, _, _)| {
        compare_windows_environment_keys(left, right).is_eq()
    });
    entries.into_iter().map(|(_, key, value)| (key.as_str(), value.as_str())).collect()
}

/// Read a launch value using the same Windows collision policy as both native
/// backends, so requested-name receipts describe the value actually passed.
pub fn windows_environment_value<'a>(
    env: &'a HashMap<String, String>,
    requested: &str,
) -> Option<&'a str> {
    let requested_wide = requested.encode_utf16().collect::<Vec<_>>();
    env.iter()
        .filter(|(key, _)| {
            if key.is_ascii() && requested.is_ascii() {
                key.eq_ignore_ascii_case(requested)
            } else {
                compare_windows_environment_keys(
                    &key.encode_utf16().collect::<Vec<_>>(), &requested_wide,
                ).is_eq()
            }
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, value)| value.as_str())
}
