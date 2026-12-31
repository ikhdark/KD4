//! Owns the hint for a JSON pointer that does not exist.

use crate::selector::line_index::SelectorSource;
use crate::snapshot::authentication::validated_snapshot_range;

/// Recovery for an absent JSON pointer. Every present ancestor of a requested
/// pointer is indexed, so the deepest one and its actual member addresses turn
/// a guessed path into one corrected selector. Names only; never value previews.
pub(super) fn json_pointer_miss_hint(
    source: &SelectorSource<'_>,
    pointer: &str,
) -> Option<String> {
    const LISTED: usize = 24;
    const CLOSEST: usize = 3;
    const MAX_LISTED_NAME_BYTES: usize = 96;

    #[derive(Default)]
    struct Members {
        count: usize,
        listed: Vec<String>,
        closest: Vec<(usize, String)>,
    }

    struct MemberVisitor<'a> {
        wanted: &'a str,
        edit_limit: usize,
    }

    impl<'de> serde::de::Visitor<'de> for MemberVisitor<'_> {
        type Value = Members;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object or array")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
            let mut members = Members::default();
            while let Some((name, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                members.count += 1;
                if name.len() > MAX_LISTED_NAME_BYTES {
                    continue;
                }
                if members.listed.len() < LISTED {
                    members.listed.push(name.clone());
                }
                // Case and containment slips first, then small edit distances.
                let lower = name.to_lowercase();
                let rank = if lower == self.wanted {
                    Some(0)
                } else if self.wanted.len() >= 3
                    && (lower.contains(self.wanted) || self.wanted.contains(&lower))
                {
                    Some(1)
                } else {
                    bounded_edit_distance(&lower, self.wanted, self.edit_limit)
                        .map(|distance| 1 + distance)
                };
                if let Some(rank) = rank {
                    // Equal ranks keep encounter order. Retain only candidates
                    // that can appear in the result, even for huge objects.
                    let position = members.closest.partition_point(|(old, _)| *old <= rank);
                    if position < CLOSEST {
                        if members.closest.len() == CLOSEST {
                            members.closest.pop();
                        }
                        members.closest.insert(position, (rank, name));
                    }
                }
            }
            Ok(members)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Members, A::Error> {
            let mut members = Members::default();
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                members.count += 1;
            }
            Ok(members)
        }
    }

    let mut end = pointer.len();
    let (parent, range) = loop {
        end = pointer[..end].rfind('/')?;
        if let Some(range) = source.metadata.json_pointers.range(&pointer[..end]) {
            break (&pointer[..end], range);
        }
    };
    let missing = pointer[end + 1..]
        .split('/')
        .next()
        .unwrap_or_default()
        .replace("~1", "/")
        .replace("~0", "~");
    let quoted = |value: &str| serde_json::to_string(value).unwrap_or_default();
    let owner = if parent.is_empty() {
        "the document root".to_string()
    } else {
        format!("the deepest present ancestor {}", quoted(parent))
    };
    let array_hint = |count: usize| {
        let position = missing.parse::<usize>().ok().filter(|_| missing == "0" || !missing.starts_with('0'));
        match (count, position) {
            (0, _) => format!("{owner} is an empty array"),
            (_, Some(position)) if position >= count => format!(
                "{owner} is an array of {count} elements, so index {position} is past its end; valid members are {} through {}",
                quoted(&format!("{parent}/0")), quoted(&format!("{parent}/{}", count - 1)),
            ),
            _ => format!(
                "{owner} is an array of {count} elements; arrays are addressed by decimal index, {} through {}",
                quoted(&format!("{parent}/0")), quoted(&format!("{parent}/{}", count - 1)),
            ),
        }
    };
    if let Some(&count) = source.array_counts.borrow().get(&range.start) {
        return Some(array_hint(count));
    }
    let text = std::str::from_utf8(validated_snapshot_range(source.snapshot, range).ok()?).ok()?;
    let text = text.trim_start();
    let array = text.starts_with('[');
    if !array && !text.starts_with('{') {
        return Some(format!(
            "{owner} is a scalar value, so it has no member {}",
            quoted(&missing)
        ));
    }
    let wanted = missing.to_lowercase();
    let edit_limit = (wanted.chars().count() / 3).clamp(1, 3);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let Members {
        count,
        listed,
        closest,
    } = serde::Deserializer::deserialize_any(
        &mut deserializer,
        MemberVisitor {
            wanted: &wanted,
            edit_limit,
        },
    )
    .ok()?;
    deserializer.end().ok()?;
    if array {
        // Only remember complete parses on this immutable selection.
        source.array_counts.borrow_mut().insert(range.start, count);
        return Some(array_hint(count));
    }
    if count == 0 {
        return Some(format!("{owner} is an empty object"));
    }
    let address = |name: &str| quoted(&format!("{parent}/{}", name.replace('~', "~0").replace('/', "~1")));
    let closest = closest.iter().map(|(_, name)| address(name)).collect::<Vec<_>>();
    let listed = listed.iter().map(|name| address(name)).collect::<Vec<_>>();
    let omitted = count - listed.len();
    Some(format!(
        "{owner} is an object with {} member{}{}; members: {}{}",
        count,
        if count == 1 { "" } else { "s" },
        if closest.is_empty() { String::new() } else { format!("; closest: {}", closest.join(", ")) },
        listed.join(", "),
        if omitted == 0 { String::new() } else { format!(", … (+{omitted} more)") },
    ))
}

/// Levenshtein distance when it is at most `limit`; short names only.
fn bounded_edit_distance(left: &str, right: &str, limit: usize) -> Option<usize> {
    // A 65th character suffices to reject an input outside the ranking limit.
    let left = left.chars().take(65).collect::<Vec<_>>();
    let right = right.chars().take(65).collect::<Vec<_>>();
    if left.len().abs_diff(right.len()) > limit || left.len() > 64 || right.len() > 64 {
        return None;
    }
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    for (row, left_char) in left.iter().enumerate() {
        let mut current = vec![row + 1; right.len() + 1];
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != right_char);
            current[column + 1] = substitution.min(previous[column + 1] + 1).min(current[column] + 1);
        }
        previous = current;
    }
    previous.last().copied().filter(|distance| *distance <= limit)
}
