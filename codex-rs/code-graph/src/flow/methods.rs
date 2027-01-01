//! Which methods only read their receiver, which write it, and which hand out access to it.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MethodEffect {
    /// The result has nothing to do with the receiver any more.
    Reads,
    /// Reads, and the result still gives access to what the receiver gave access to.
    Passes,
    Writes,
    /// Changing the result changes the receiver.
    Lends,
    Unknown,
}

const RUST_LENDS: &[&str] = &[
    "lock", "write", "borrow_mut", "entry", "by_ref", "or_default", "or_insert", "or_insert_with", "or_insert_with_key",
    "peekable", "get_or_insert_with", "get_or_insert", "blocking_lock", "blocking_write", "deref_mut", "as_pin_mut",
];

/// Adapters that hand on whatever access their receiver has.
const RUST_PASSES: &[&str] = &[
    "and", "and_then", "chain", "cloned", "collect", "copied", "cycle", "deref", "enumerate", "expect", "filter",
    "filter_map", "find", "find_map", "first", "flat_map", "flatten", "fold", "for_each", "inspect", "inspect_err",
    "into", "into_inner", "into_iter", "into_values", "last", "map", "map_err", "map_or", "map_or_else", "map_while",
    "max_by", "max_by_key", "min_by", "min_by_key", "ok", "ok_or", "ok_or_else", "or", "or_else", "partition",
    "reduce", "rev", "skip", "skip_while", "split_at", "split_first", "split_last", "step_by", "take_while", "then",
    "try_fold", "unwrap", "unwrap_or", "unwrap_or_default", "unwrap_or_else", "unzip", "zip",
];

/// The result is a new value or a view that cannot change the receiver.
const RUST_READS: &[&str] = &[
    "all", "any", "binary_search", "binary_search_by", "binary_search_by_key", "borrow", "bytes",
    "ceil_char_boundary", "char_indices", "chars", "checked_add", "checked_sub", "chunks", "chunks_exact", "clone",
    "cmp", "contains", "contains_key", "count", "difference", "display", "elapsed", "ends_with", "eq",
    "eq_ignore_ascii_case", "err", "exists", "expect_err", "floor_char_boundary", "get", "get_key_value",
    "get_unchecked", "has_error", "hash", "intersection", "into_boxed_str", "into_bytes", "into_keys", "into_string",
    "iter", "join", "keys", "kind", "len", "lines", "load", "matches", "max", "min", "name", "ne", "parent", "parse",
    "partial_cmp", "path", "peek", "position", "product", "range", "read", "repeat", "replacen", "rfind", "rposition",
    "rsplit", "rsplit_once", "rsplitn", "saturating_add", "saturating_sub", "split", "split_ascii_whitespace",
    "split_once", "split_whitespace", "splitn", "starts_with", "strip_prefix", "strip_suffix", "sum",
    "symmetric_difference", "then_some", "trim", "trim_end", "trim_end_matches", "trim_matches", "trim_start",
    "trim_start_matches", "try_for_each", "try_from", "try_into", "union", "unwrap_err", "values", "windows",
    "with_capacity", "wrapping_add", "wrapping_sub",
];

const RUST_WRITES: &[&str] = &[
    "advance", "append", "clear", "clone_from", "compare_exchange", "dedup", "dedup_by", "dedup_by_key", "drain", "extend",
    "extend_from_slice", "fetch_add", "fetch_and", "fetch_max", "fetch_min", "fetch_or", "fetch_sub", "fetch_update", "fill",
    "flush", "insert", "insert_str", "kill", "next", "next_back", "nth", "pop", "pop_back", "pop_first", "pop_front",
    "pop_last", "push", "push_back", "push_front", "push_str", "read_exact", "read_line", "read_to_end", "read_to_string",
    "remove", "remove_entry", "replace", "reserve", "resize", "retain", "reverse", "rotate_left", "rotate_right", "seek", "set",
    "shrink_to_fit", "sort", "sort_by", "sort_by_cached_key", "sort_by_key", "sort_unstable", "sort_unstable_by",
    "sort_unstable_by_key", "split_off", "store", "swap", "swap_remove", "take", "truncate", "update", "wait", "write_all",
    "write_fmt", "write_str",
];

/// Prefixes that the standard library and its conventions reserve for reading.
const RUST_READ_PREFIXES: &[&str] = &["is_", "as_", "to_", "has_", "into_"];

pub(super) fn rust(name: &str) -> MethodEffect {
    if RUST_LENDS.contains(&name) || name.ends_with("_mut") {
        MethodEffect::Lends
    } else if RUST_WRITES.contains(&name) {
        MethodEffect::Writes
    } else if RUST_PASSES.contains(&name) {
        MethodEffect::Passes
    } else if RUST_READS.contains(&name) || RUST_READ_PREFIXES.iter().any(|prefix| name.starts_with(prefix)) {
        MethodEffect::Reads
    } else {
        MethodEffect::Unknown
    }
}

const JAVASCRIPT_READS: &[&str] = &[
    "charAt", "charCodeAt", "codePointAt", "concat", "endsWith", "every", "filter", "flat", "flatMap", "forEach",
    "has", "hasOwnProperty", "includes", "indexOf", "isArray", "join", "lastIndexOf", "localeCompare", "map", "match", "matchAll",
    "normalize", "padEnd", "padStart", "reduce", "reduceRight", "repeat", "replace", "replaceAll", "search", "slice", "some",
    "split", "startsWith", "substring", "substr", "test", "toFixed", "toISOString", "toJSON", "toLocaleString", "toLowerCase", "toReversed",
    "toSorted", "toSpliced", "toString", "toUpperCase", "trim", "trimEnd", "trimStart", "valueOf", "then", "catch", "finally",
    "getTime", "bind", "call", "apply", "getAttribute",
];

const JAVASCRIPT_LENDS: &[&str] = &[
    "get", "find", "findLast", "at", "entries", "values", "keys", "querySelector", "getElementById",
];

pub(super) fn javascript(name: &str) -> MethodEffect {
    if JAVASCRIPT_LENDS.contains(&name) {
        MethodEffect::Lends
    } else if JAVASCRIPT_READS.contains(&name) {
        MethodEffect::Reads
    } else {
        MethodEffect::Unknown
    }
}

const PYTHON_READS: &[&str] = &[
    "capitalize", "casefold", "center", "copy", "count", "decode", "difference", "encode", "endswith", "exists", "expandtabs", "find",
    "format", "format_map", "group", "groupdict", "groups", "hexdigest", "digest", "index", "intersection", "is_absolute", "is_dir", "is_file", "is_symlink",
    "isalnum", "isalpha", "isascii", "isdecimal", "isdigit", "isdisjoint", "isidentifier", "islower", "isnumeric",
    "isprintable", "isspace", "issubset", "issuperset", "istitle", "isupper", "join", "joinpath", "ljust", "lower", "lstrip", "match",
    "fullmatch", "findall", "finditer", "search", "partition", "read_bytes", "read_text", "relative_to", "removeprefix", "removesuffix",
    "resolve", "rfind", "rindex", "rjust", "rpartition", "rsplit", "rstrip", "split", "splitlines", "startswith", "stat", "strip",
    "sub", "swapcase", "symmetric_difference", "title", "translate", "union", "upper", "with_name", "with_suffix", "zfill", "as_posix",
    "iterdir", "glob", "rglob", "absolute", "total_seconds", "isoformat",
];

const PYTHON_LENDS: &[&str] = &["get", "setdefault", "items", "values", "keys"];

pub(super) fn python(name: &str) -> MethodEffect {
    if PYTHON_LENDS.contains(&name) {
        MethodEffect::Lends
    } else if PYTHON_READS.contains(&name) {
        MethodEffect::Reads
    } else {
        MethodEffect::Unknown
    }
}

/// Calls that keep or show their arguments but do not change them.
const KEEPS_ARGUMENTS: &[&str] = &[
    "add", "append", "appendChild", "assert", "critical", "debug", "delete", "discard", "emit", "end", "error", "exception",
    "extend", "has", "info", "insert", "log", "postMessage", "print", "push", "raise_for_status", "reject", "remove", "resolve", "send",
    "set", "setTimeout", "trace", "unshift", "update", "warn", "warning", "write", "writelines",
];

pub(super) fn keeps_arguments(name: &str) -> bool {
    KEEPS_ARGUMENTS.contains(&name)
}

/// Methods of locks, cells, atomics and channels, which work through a shared handle.
const SHARED_ACCESS: &[&str] = &[
    "blocking_lock", "blocking_write", "borrow_mut", "compare_exchange", "fetch_add", "fetch_and", "fetch_max", "fetch_min",
    "fetch_or", "fetch_sub", "fetch_update", "lock", "replace", "set", "store", "swap", "try_borrow_mut", "try_lock", "try_write", "write",
];

pub(super) fn reaches_shared_value(name: &str) -> bool {
    SHARED_ACCESS.contains(&name)
}
