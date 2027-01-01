//! How reports spell source paths: `file:` URLs, drive letters and either kind of slash.

/// Equal for spellings of one path. Windows paths ignore case, so those with a drive do here.
pub(super) fn key(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.strip_prefix("./").unwrap_or(&path);
    if has_drive(path) {
        path.to_lowercase()
    } else {
        path.to_owned()
    }
}

pub(super) fn has_drive(path: &str) -> bool {
    matches!(path.as_bytes(), [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic())
}

pub(super) fn is_absolute(path: &str) -> bool {
    path.starts_with(['/', '\\']) || has_drive(path)
}

/// The native path of a `file:` URL; `None` for every other URL.
pub(super) fn from_file_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    // Module loaders add `?query` to load a file again; a real `?` or `#` is percent-encoded.
    let path = percent_decode(rest.split(['?', '#']).next().unwrap_or(rest));
    if let Some(local) = path.strip_prefix('/') {
        return Some(if has_drive(local) {
            local.replace('/', "\\")
        } else {
            path
        });
    }
    Some(format!("\\\\{}", path.replace('/', "\\")))
}

fn percent_decode(text: &str) -> String {
    let mut decoded = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        rest = tail;
        if *first == b'%'
            && let [high, low, after @ ..] = tail
            && let (Some(high), Some(low)) = (hex(*high), hex(*low))
        {
            decoded.push(high * 16 + low);
            rest = after;
        } else {
            decoded.push(*first);
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}
