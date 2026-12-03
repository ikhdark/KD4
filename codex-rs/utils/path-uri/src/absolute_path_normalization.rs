use crate::PathConvention;
use crate::PathUri;
use crate::is_posix_drive_like;
use url::Url;

pub(super) fn path_uri_from_segments<'a>(
    convention: PathConvention,
    host: Option<&str>,
    segments: impl Iterator<Item = &'a str>,
) -> Option<PathUri> {
    let mut url = Url::parse("file:///").ok()?;
    if let Some(host) = host {
        url.set_host(Some(host)).ok()?;
    }
    let anchor_depth = usize::from(convention == PathConvention::Windows);
    let mut depth = 0;
    let mut normalized_segments = Vec::new();
    let mut has_trailing_separator = false;
    for segment in segments {
        match segment {
            "" => has_trailing_separator = true,
            "." => has_trailing_separator = false,
            ".." => {
                has_trailing_separator = false;
                if depth > anchor_depth {
                    normalized_segments.pop();
                    depth -= 1;
                }
            }
            segment => {
                normalized_segments.push(segment);
                depth += 1;
                has_trailing_separator = false;
            }
        }
    }
    if convention == PathConvention::Posix
        && normalized_segments
            .first()
            .is_some_and(|segment| is_posix_drive_like(segment.as_bytes()))
    {
        // The first component is now final: a preceding component may have
        // been removed by lexical normalization. Match the checked native
        // producer's canonical absolute spelling (no trailing separator).
        let mut native = String::new();
        for segment in normalized_segments {
            native.push('/');
            native.push_str(segment);
        }
        return Some(PathUri::from_opaque_path_bytes(native.as_bytes()));
    }
    if has_trailing_separator
        || (convention == PathConvention::Windows && host.is_none() && depth == anchor_depth)
    {
        normalized_segments.push("");
    }
    let mut encoded = String::new();
    for segment in normalized_segments {
        push_native_segment(&mut encoded, segment);
    }
    url.set_path(if encoded.is_empty() { "/" } else { &encoded });
    PathUri::try_from(url).ok()
}

/// Encodes a native component for a special URL path. The URL parser ignores
/// raw TAB/CR/LF, so these must be escaped before passing it the complete path.
pub(super) fn push_native_segment(path: &mut String, segment: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    path.push('/');
    for byte in segment.bytes() {
        if matches!(byte, 0..=b' ' | 0x7f..=0xff | b'"' | b'#' | b'%' | b'/'
            | b'<' | b'>' | b'?' | b'\\' | b'^' | b'`' | b'{' | b'}')
        {
            path.push('%');
            path.push(char::from(HEX[usize::from(byte >> 4)]));
            path.push(char::from(HEX[usize::from(byte & 0xf)]));
        } else {
            path.push(char::from(byte));
        }
    }
}
