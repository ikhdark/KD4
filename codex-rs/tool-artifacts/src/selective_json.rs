//! Request-targeted lexical addresses. The borrowed parser authenticates the
//! document grammar before the address walker examines only relevant subtrees.
use super::*;

const MAX_POINTER_ENTRIES: usize = 4_096;
const MAX_POINTER_BYTES: usize = 2 * 1024 * 1024;
const ENTRY_BYTES: usize = 256;
const MAX_DEPTH: usize = 128;

#[derive(Clone, Debug)]
pub(super) enum IndexError {
    Parser(String),
    DepthLimit,
    AddressBudget,
    Cancelled,
}

// Keep the same guidance for owned parser diagnostics and borrowed pointer errors.
macro_rules! pointer_failure {
    ($reason:literal) => {
        concat!($reason, "; recover bytes instead.")
    };
    (target, $reason:literal) => {
        concat!(
            $reason,
            "; recover exact bytes for the requested value on the same snapshot. ",
            "A child pointer is a distinct selection; use one only if the original request specifies that child as the complete target.",
        )
    };
}
pub(super) use pointer_failure;

impl IndexError {
    pub(super) fn message(&self) -> String {
        match self {
            Self::Parser(error) => format!(pointer_failure!("JSON parser rejected the snapshot: {}"), error),
            Self::DepthLimit => format!(pointer_failure!("JSON address traversal exceeded depth {}"), MAX_DEPTH),
            Self::Cancelled => "JSON address traversal was cancelled.".into(),
            Self::AddressBudget => format!(
                pointer_failure!(target, "JSON address index exceeded its {}-entry or {}-byte budget"),
                MAX_POINTER_ENTRIES, MAX_POINTER_BYTES,
            ),
        }
    }

    pub(super) fn is_target_specific(&self) -> bool {
        matches!(self, Self::AddressBudget | Self::DepthLimit)
    }
}

pub(super) fn validate(bytes: &[u8]) -> Result<(), IndexError> {
    validated_text(bytes, None).map(|_| ())
}

fn check_cancelled(cancelled: Option<&dyn Fn() -> bool>) -> Result<(), IndexError> {
    if cancelled.is_some_and(|cancelled| cancelled()) { Err(IndexError::Cancelled) } else { Ok(()) }
}

fn validated_text<'a>(bytes: &'a [u8], cancelled: Option<&dyn Fn() -> bool>) -> Result<&'a str, IndexError> {
    check_cancelled(cancelled)?;
    let text = std::str::from_utf8(bytes).map_err(|error| IndexError::Parser(error.to_string()))?;
    let text = if let Some(cancelled) = cancelled {
        // RawValue and IgnoredAny both use serde_json's lexical skip-value
        // parser. The buffered reader adds polling without owning the value.
        let input = std::io::BufReader::with_capacity(Cursor::POLL_BYTES, JsonSyntaxReader {
            input: bytes,
            cancelled,
        });
        let parsed = serde_json::from_reader::<_, serde::de::IgnoredAny>(input);
        check_cancelled(Some(cancelled))?;
        parsed.map_err(|error| IndexError::Parser(error.to_string()))?;
        text.trim_matches([' ', '\n', '\r', '\t'])
    } else {
        let raw: &serde_json::value::RawValue =
            serde_json::from_str(text).map_err(|error| IndexError::Parser(error.to_string()))?;
        raw.get()
    };
    check_cancelled(cancelled)?;
    // RawValue's grammar check intentionally permits unpaired UTF-16
    // surrogates. Semantic JSON uses Unicode strings, even in skipped branches.
    if text.as_bytes().contains(&b'\\') {
        let mut cursor = Cursor::new(text.as_bytes(), cancelled);
        while !cursor.remaining().is_empty() {
            let scan = cursor.remaining();
            let scan = &scan[..scan.len().min(Cursor::POLL_BYTES)];
            if let Some(offset) = scan.iter().position(|&byte| byte == b'"') {
                cursor.pos += offset;
                cursor.string()?;
            } else {
                cursor.pos += scan.len();
                cursor.poll()?;
            }
        }
    }
    Ok(text)
}

struct JsonSyntaxReader<'a> {
    input: &'a [u8],
    cancelled: &'a dyn Fn() -> bool,
}

impl std::io::Read for JsonSyntaxReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if (self.cancelled)() {
            return Err(std::io::Error::other("JSON validation cancelled"));
        }
        let limit = output.len().min(Cursor::POLL_BYTES);
        std::io::Read::read(&mut self.input, &mut output[..limit])
    }
}

type Index = RawJsonPointerIndex;

fn empty_index() -> Index {
    Index { pointers: BTreeMap::new(), ambiguous: BTreeSet::new() }
}

pub(super) fn index(bytes: &[u8], targets: &[String]) -> Result<Index, IndexError> {
    index_cancellable(bytes, targets, None)
}

pub(super) fn index_cancellable(
    bytes: &[u8], targets: &[String], cancelled: Option<&dyn Fn() -> bool>,
) -> Result<Index, IndexError> {
    let text = validated_text(bytes, cancelled)?;
    let offset = text.as_ptr() as usize - bytes.as_ptr() as usize;
    index_bytes(text.as_bytes(), offset, targets, MAX_POINTER_ENTRIES, MAX_POINTER_BYTES, cancelled)
}

fn index_bytes(
    text: &[u8], base: usize, targets: &[String], entries: usize, bytes: usize,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<Index, IndexError> {
    let mut cursor = Cursor::new(text, cancelled);
    let mut walker = Walker {
        targets, base, index: empty_index(), budget: Budget::new(entries, bytes),
    };
    walker.visit(&mut cursor, Some(""), 0, false)?;
    Ok(walker.index)
}

/// Pure syntax of one immutable authenticated observation. Keep the cache
/// with its owning bytes, not a path, pointer request, or caller assertion.
/// The cached range excludes outer JSON whitespace, not source coordinates.
#[derive(Default)]
pub(super) struct SnapshotJsonSyntax(
    std::sync::OnceLock<Result<std::ops::Range<usize>, IndexError>>,
);

fn validated_range(
    bytes: &[u8], cancelled: Option<&dyn Fn() -> bool>,
) -> Result<std::ops::Range<usize>, IndexError> {
    let text = validated_text(bytes, cancelled)?;
    let start = text.as_ptr() as usize - bytes.as_ptr() as usize;
    Ok(start..start + text.len())
}

impl SnapshotJsonSyntax {
    fn range(
        &self, bytes: &[u8], cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<std::ops::Range<usize>, IndexError> {
        check_cancelled(cancelled)?;
        if let Some(result) = self.0.get() {
            return result.clone();
        }
        let result = validated_range(bytes, cancelled);
        check_cancelled(cancelled)?;
        if matches!(result, Err(IndexError::Cancelled)) {
            return result;
        }
        // Concurrent cold targets can independently validate, but are never
        // blocked behind another caller's cancellation or validation scan.
        self.0.get_or_init(|| result).clone()
    }
}

/// When supplied, syntax must belong to exactly these immutable bytes.
pub(super) fn index_with_cached_syntax(
    bytes: &[u8], targets: &[String], cancelled: Option<&dyn Fn() -> bool>,
    syntax: Option<&SnapshotJsonSyntax>,
) -> Result<(Index, BTreeMap<String, IndexError>), IndexError> {
    let range = match syntax {
        Some(syntax) => syntax.range(bytes, cancelled)?,
        None => validated_range(bytes, cancelled)?,
    };
    let base = range.start;
    let text = &bytes[range];
    let original_error = match index_bytes(text, base, targets, MAX_POINTER_ENTRIES, MAX_POINTER_BYTES, cancelled) {
        Ok(index) => return Ok((index, BTreeMap::new())),
        Err(error) if error.is_target_specific() && targets.len() > 1 => error,
        Err(error) => return Err(error),
    };
    let mut combined = empty_index();
    let mut failed = BTreeMap::new();
    let mut used = Budget::new(MAX_POINTER_ENTRIES, MAX_POINTER_BYTES);
    let mut unique_targets = targets.iter().collect::<Vec<_>>();
    unique_targets.sort_unstable();
    unique_targets.dedup();
    for target in unique_targets {
        check_cancelled(cancelled)?;
        let selected = match index_bytes(
            text, base, std::slice::from_ref(target),
            MAX_POINTER_ENTRIES - used.entries, MAX_POINTER_BYTES - used.bytes, cancelled,
        ) {
            Ok(selected) => selected,
            Err(error) if error.is_target_specific() => {
                failed.insert(target.clone(), error);
                continue;
            }
            Err(error) => return Err(error),
        };
        for (pointer, entry) in selected.pointers {
            if let std::collections::btree_map::Entry::Vacant(slot) = combined.pointers.entry(pointer) {
                used.address(slot.key())?;
                slot.insert(entry);
            }
        }
        for pointer in selected.ambiguous {
            if !combined.ambiguous.contains(&pointer) {
                used.address(&pointer)?;
                combined.ambiguous.insert(pointer);
            }
        }
    }
    if combined.pointers.is_empty() {
        Err(original_error)
    } else {
        Ok((combined, failed))
    }
}

struct Budget {
    entries: usize,
    bytes: usize,
    working: usize,
    max_entries: usize,
    max_bytes: usize,
}
impl Budget {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self { entries: 0, bytes: 0, working: 0, max_entries, max_bytes }
    }

    fn check(&self, entries: usize, bytes: usize, working: usize) -> Result<(), IndexError> {
        if entries.saturating_add(working.div_ceil(ENTRY_BYTES)) > self.max_entries
            || bytes.saturating_add(working) > self.max_bytes
        {
            return Err(IndexError::AddressBudget);
        }
        Ok(())
    }

    fn address(&mut self, pointer: &str) -> Result<(), IndexError> {
        let entries = self.entries.saturating_add(1);
        let bytes = self.bytes.saturating_add(pointer.len().saturating_mul(3).saturating_add(ENTRY_BYTES));
        self.check(entries, bytes, self.working)?;
        self.entries = entries;
        self.bytes = bytes;
        Ok(())
    }

    fn can_keep_name(&self, bytes: usize) -> Result<(), IndexError> {
        self.check(self.entries, self.bytes, self.working.saturating_add(bytes))
    }

    fn keep_name(&mut self, bytes: usize) -> Result<(), IndexError> {
        self.can_keep_name(bytes)?;
        self.working += bytes;
        Ok(())
    }
}

/// Only addressed ancestors and targets consume directory entries. Maps inside
/// a selected value still need exact duplicate checking; charge their active
/// name sets in entry-sized blocks and release that storage on leaving each map.
struct Walker<'a> {
    targets: &'a [String],
    base: usize,
    index: Index,
    budget: Budget,
}
impl Walker<'_> {
    fn needed(&self, path: &str) -> bool {
        self.targets.iter().any(|target| {
            target == path || target.strip_prefix(path).is_some_and(|tail| tail.starts_with('/'))
        })
    }

    fn has_descendants(&self, parent: &str) -> bool {
        self.targets.iter().any(|target| {
            target.strip_prefix(parent).is_some_and(|tail| tail.starts_with('/'))
        })
    }

    fn may_need_key(&self, parent: &str, decoded_bytes: usize) -> bool {
        self.targets.iter().any(|target| {
            target.strip_prefix(parent).and_then(|tail| tail.strip_prefix('/'))
                .and_then(|tail| tail.split('/').next())
                .is_some_and(|component| component.len() >= decoded_bytes)
        })
    }

    fn mark(&mut self, pointer: &str) -> Result<(), IndexError> {
        if !self.index.ambiguous.contains(pointer) {
            self.budget.address(pointer)?;
            self.index.ambiguous.insert(pointer.to_owned());
        }
        Ok(())
    }

    // A true result represents a duplicate in an unaddressed subtree. The
    // nearest indexed parent records its unaddressed branch, not its own
    // pointer: independently selected siblings must not become ambiguous.
    fn visit(
        &mut self, cursor: &mut Cursor<'_>, pointer: Option<&str>, depth: usize, check_subtree: bool,
    ) -> Result<bool, IndexError> {
        cursor.poll()?;
        if pointer.is_none() && !check_subtree {
            cursor.skip_value()?;
            return Ok(false);
        }
        if depth > MAX_DEPTH {
            return Err(IndexError::DepthLimit);
        }
        let start = cursor.pos;
        if let Some(pointer) = pointer {
            self.budget.address(pointer)?;
        }
        let check_subtree = check_subtree || pointer.is_some_and(|path| self.targets.iter().any(|target| target == path));
        let mut duplicate = false;
        match cursor.peek() {
            b'{' => {
                let working = self.budget.working;
                duplicate = self.object(cursor, pointer, depth, check_subtree)?;
                self.budget.working = working;
            }
            b'[' => {
                cursor.open()?;
                let mut position = 0;
                let addressed_children = pointer.filter(|path| self.has_descendants(path));
                while cursor.peek() != b']' {
                    let child = addressed_children.map(|path| format!("{path}/{position}"));
                    let target = child.as_deref().filter(|child| self.needed(child));
                    if self.visit(cursor, target, depth + 1, check_subtree && (!duplicate || pointer.is_some()))? {
                        if let Some(parent) = pointer {
                            let child = child.unwrap_or_else(|| format!("{parent}/{position}"));
                            self.mark(&child)?;
                        } else {
                            duplicate = true;
                        }
                    }
                    position += 1;
                    cursor.separator()?;
                }
                cursor.close();
            }
            _ => cursor.scalar()?,
        }
        if let Some(pointer) = pointer {
            let len = cursor.pos - start;
            let start = self.base + start;
            self.index.pointers.insert(pointer.to_owned(), CanonicalJsonPointer {
                range: CanonicalByteRange::new(start as u64, (start + len) as u64),
                exact_bytes: len as u64,
                direct_children: Vec::new(),
                recovery_chunk_bytes: None,
            });
        }
        Ok(duplicate)
    }

    fn object(
        &mut self, cursor: &mut Cursor<'_>, pointer: Option<&str>, depth: usize, check_subtree: bool,
    ) -> Result<bool, IndexError> {
        let mut names = BTreeSet::new();
        let mut duplicate = false;
        cursor.open()?;
        while cursor.peek() != b'}' {
            let start = cursor.pos;
            let (len, _) = cursor.string()?;
            let end = cursor.pos;
            cursor.separator()?; // the colon
            let check = check_subtree && (!duplicate || pointer.is_some());
            let possible_parent = pointer.filter(|path| self.may_need_key(path, len));
            if !check && possible_parent.is_none() {
                cursor.skip_value()?;
                cursor.separator()?;
                continue;
            }
            // Charge conservatively before decoding (including serde's scratch
            // copy for escapes), plus a B-tree node allowance for the first key.
            let cost = len.saturating_mul(2).saturating_add(96)
                .saturating_add(if names.is_empty() { 512 } else { 0 });
            self.budget.can_keep_name(cost)?;
            let key = key_text(&cursor.text[start..end])?;
            let child = possible_parent.map(|path| child_pointer(path, &key));
            let target = child.as_deref().filter(|child| self.needed(child));
            let repeated = (check || target.is_some()) && names.contains(key.as_ref());
            let duplicate_branch = if repeated {
                cursor.skip_value()?;
                true
            } else {
                if check || target.is_some() {
                    self.budget.keep_name(cost)?;
                    // Borrowed names (the ordinary case) do not copy key bytes.
                    names.insert(key.clone());
                }
                self.visit(cursor, target, depth + 1, check)?
            };
            if duplicate_branch {
                if let Some(parent) = pointer {
                    let child = child.unwrap_or_else(|| child_pointer(parent, &key));
                    self.mark(&child)?;
                } else {
                    duplicate = true;
                }
            }
            cursor.separator()?;
        }
        cursor.close();
        Ok(duplicate)
    }
}

fn key_text(quoted: &[u8]) -> Result<std::borrow::Cow<'_, str>, IndexError> {
    // The source is valid UTF-8. Convert only the keys actually consumed
    // instead of re-validating the entire document for each target walk.
    let quoted = std::str::from_utf8(quoted).map_err(|error| IndexError::Parser(error.to_string()))?;
    let content = &quoted[1..quoted.len() - 1];
    if content.as_bytes().contains(&b'\\') {
        serde_json::from_str(quoted).map(std::borrow::Cow::Owned)
            .map_err(|error| IndexError::Parser(error.to_string()))
    } else {
        Ok(std::borrow::Cow::Borrowed(content))
    }
}

pub(super) fn child_pointer(parent: &str, key: &str) -> String {
    format!("{parent}/{}", key.replace('~', "~0").replace('/', "~1"))
}

/// Lexical walking only after borrowed serde grammar validation. String
/// decoding is needed for map keys but not for skipped values or sizing.
struct Cursor<'a> {
    text: &'a [u8],
    pos: usize,
    cancelled: Option<&'a dyn Fn() -> bool>,
    poll_at: usize,
}
impl<'a> Cursor<'a> {
    const POLL_BYTES: usize = 16 * 1024;

    fn new(text: &'a [u8], cancelled: Option<&'a dyn Fn() -> bool>) -> Self {
        Self { text, pos: 0, cancelled, poll_at: 0 }
    }

    fn poll(&mut self) -> Result<(), IndexError> {
        if self.cancelled.is_some() && self.pos >= self.poll_at {
            check_cancelled(self.cancelled)?;
            self.poll_at = self.pos.saturating_add(Self::POLL_BYTES);
        }
        Ok(())
    }
    fn remaining(&self) -> &'a [u8] { &self.text[self.pos..] }
    fn peek(&self) -> u8 { self.remaining().first().copied().unwrap_or_default() }
    fn ws(&mut self) -> Result<(), IndexError> {
        while matches!(self.peek(), b' ' | b'\n' | b'\r' | b'\t') {
            self.pos += 1;
            self.poll()?;
        }
        Ok(())
    }
    fn open(&mut self) -> Result<(), IndexError> {
        self.pos += 1;
        self.ws()
    }
    fn close(&mut self) { self.pos += 1; }
    fn separator(&mut self) -> Result<(), IndexError> {
        self.ws()?;
        if matches!(self.peek(), b',' | b':') {
            self.open()?;
        }
        Ok(())
    }

    fn scalar(&mut self) -> Result<(), IndexError> {
        if self.peek() == b'"' {
            self.string()?;
        } else {
            while matches!(self.peek(), b'a'..=b'z' | b'E' | b'0'..=b'9' | b'+' | b'-' | b'.') {
                self.pos += 1;
                self.poll()?;
            }
        }
        Ok(())
    }

    fn skip_value(&mut self) -> Result<(), IndexError> {
        if !matches!(self.peek(), b'{' | b'[') {
            return self.scalar();
        }
        let mut nesting = 0;
        loop {
            self.poll()?;
            match self.peek() {
                b'{' | b'[' => { nesting += 1; self.pos += 1; }
                b'}' | b']' => {
                    nesting -= 1;
                    self.pos += 1;
                    if nesting == 0 { return Ok(()); }
                }
                b'"' => { self.string()?; }
                0 => return Err(IndexError::Parser("unexpected end of JSON".into())),
                _ => self.pos += 1,
            }
        }
    }

    // Returns decoded UTF-8 bytes and compactly JSON-encoded bytes.
    fn string(&mut self) -> Result<(usize, usize), IndexError> {
        self.string_until(usize::MAX)
    }

    // A sizing pass needs no more of this string once it exceeds its budget.
    fn string_until(&mut self, limit: usize) -> Result<(usize, usize), IndexError> {
        let invalid = || IndexError::Parser("invalid Unicode escape in JSON string".into());
        let mut decoded: usize = 0;
        let mut encoded: usize = 2;
        self.pos += 1;
        loop {
            self.poll()?;
            if encoded > limit {
                return Ok((decoded, encoded));
            }
            let remainder = self.remaining();
            if remainder.is_empty() { return Err(invalid()); }
            let scan = &remainder[..remainder.len().min(Self::POLL_BYTES)];
            let Some(chunk) = scan.iter().position(|&byte| matches!(byte, b'"' | b'\\')) else {
                self.pos += scan.len();
                decoded += scan.len();
                encoded += scan.len();
                continue;
            };
            decoded += chunk;
            encoded += chunk;
            self.pos += chunk + 1;
            if self.text[self.pos - 1] == b'"' {
                return Ok((decoded, encoded));
            }
            let escape = self.peek();
            self.pos += 1;
            match escape {
                b'u' => {
                    let first = self.hex().ok_or_else(invalid)?;
                    let point = if (0xd800..=0xdbff).contains(&first) {
                        if !self.remaining().starts_with(b"\\u") { return Err(invalid()); }
                        self.pos += 2;
                        let second = self.hex().filter(|code| (0xdc00..=0xdfff).contains(code))
                            .ok_or_else(invalid)?;
                        0x10000 + (u32::from(first - 0xd800) << 10) + u32::from(second - 0xdc00)
                    } else { u32::from(first) };
                    let character = char::from_u32(point).ok_or_else(invalid)?;
                    let width = character.len_utf8();
                    decoded += width;
                    encoded += match character {
                        '\u{08}' | '\t' | '\n' | '\u{0c}' | '\r' | '"' | '\\' => 2,
                        '\0'..='\u{1f}' => 6,
                        _ => width,
                    };
                }
                b'/' => { decoded += 1; encoded += 1; }
                _ => { decoded += 1; encoded += 2; }
            }
        }
    }

    fn hex(&mut self) -> Option<u16> {
        let digits = self.text.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    }
}

/// Walk a validated object's keys or array positions without accumulating
/// children. The caller may stop early (for a bounded optional directory).
pub(super) fn for_each_child(
    bytes: &[u8],
    max_name_bytes: usize,
    cancelled: Option<&dyn Fn() -> bool>,
    mut child: impl FnMut(&str) -> bool,
) -> Result<bool, IndexError> {
    let text = std::str::from_utf8(bytes).map_err(|error| IndexError::Parser(error.to_string()))?;
    let mut cursor = Cursor::new(text.as_bytes(), cancelled);
    cursor.poll()?;
    match cursor.peek() {
        b'{' => {
            cursor.open()?;
            while cursor.peek() != b'}' {
                let start = cursor.pos;
                let (len, _) = cursor.string()?;
                if len > max_name_bytes || !child(&key_text(&cursor.text[start..cursor.pos])?) {
                    return Ok(false);
                }
                cursor.separator()?;
                cursor.skip_value()?;
                cursor.separator()?;
            }
        }
        b'[' => {
            cursor.open()?;
            let mut position = 0;
            while cursor.peek() != b']' {
                if !child(&position.to_string()) { return Ok(false); }
                cursor.skip_value()?;
                cursor.separator()?;
                position += 1;
            }
        }
        _ => {}
    }
    Ok(true)
}

/// Compact UTF-8 lower bound, without constructing a Value or a response.
/// Return unknown for serde_json's special map tokens, which can change shape.
pub(super) fn semantic_bytes_exceed(
    bytes: &[u8], limit: usize, cancelled: Option<&dyn Fn() -> bool>,
) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else { return false };
    // This fallback keeps serde_json's legacy interpretation of its private
    // map keys. Search the decoded keys as well as literal spellings.
    if text.starts_with(['{', '['])
        && (text.contains("$serde_json::private::") || text.as_bytes().contains(&b'\\'))
        && has_private_key(text, cancelled).unwrap_or(true)
    {
        return false;
    }
    let mut cursor = Cursor::new(text.as_bytes(), cancelled);
    let mut size = 0usize;
    while cursor.pos < text.len() {
        if cursor.poll().and_then(|()| cursor.ws()).is_err() { return false; }
        match cursor.peek() {
            0 => break,
            b'"' => match cursor.string_until(limit.saturating_sub(size)) {
                Ok((_, encoded)) => size = size.saturating_add(encoded),
                Err(_) => return false,
            },
            b'{' | b'}' | b'[' | b']' | b':' | b',' => {
                cursor.pos += 1;
                size = size.saturating_add(1);
            }
            _ => {
                let start = cursor.pos;
                if cursor.scalar().is_err() || cursor.pos == start { return false; }
                let literal = &text.as_bytes()[start..cursor.pos];
                // Arbitrary precision preserves fractions and exponent digits;
                // signed integer zero may serialize without its minus sign.
                size = size.saturating_add(literal.len() - usize::from(literal == b"-0"));
            }
        }
        if size > limit { return true; }
    }
    false
}

fn has_private_key(text: &str, cancelled: Option<&dyn Fn() -> bool>) -> Result<bool, IndexError> {
    let mut cursor = Cursor::new(text.as_bytes(), cancelled);
    while !cursor.remaining().is_empty() {
        cursor.poll()?;
        let scan = cursor.remaining();
        let scan = &scan[..scan.len().min(Cursor::POLL_BYTES)];
        let Some(offset) = scan.iter().position(|&byte| byte == b'"') else {
            cursor.pos += scan.len();
            continue;
        };
        cursor.pos += offset;
        let start = cursor.pos;
        let (decoded, _) = cursor.string()?;
        let end = cursor.pos;
        cursor.ws()?;
        let preceding = text.as_bytes()[..start].iter().copied()
            .rev().find(|byte| !byte.is_ascii_whitespace());
        if preceding == Some(b'{') && cursor.peek() == b':'
            && (decoded == "$serde_json::private::RawValue".len() || decoded == "$serde_json::private::Number".len())
            && key_text(&text.as_bytes()[start..end]).is_ok_and(|key| matches!(key.as_ref(),
                "$serde_json::private::RawValue" | "$serde_json::private::Number"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}
