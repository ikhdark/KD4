//! Classifies which image URLs the harness accepts.

const REMOTE_IMAGE_URL: &str =
    "remote image URLs are not supported; use an inline data URL instead";
const UNSUPPORTED_IMAGE_URL: &str =
    "unsupported image representation; use an inline base64 data URL instead";

/// Image input supports embedded bytes only; this classifier never fetches URLs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageUrlKind {
    InlineData,
    Remote,
    Unsupported,
}

pub fn classify_image_url(url: &str) -> ImageUrlKind {
    if url
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        ImageUrlKind::InlineData
    } else if url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        ImageUrlKind::Remote
    } else {
        ImageUrlKind::Unsupported
    }
}

pub fn image_url_error(image_url: &str) -> Option<&'static str> {
    match classify_image_url(image_url) {
        ImageUrlKind::InlineData => None,
        ImageUrlKind::Remote => Some(REMOTE_IMAGE_URL),
        ImageUrlKind::Unsupported => {
            Some(UNSUPPORTED_IMAGE_URL)
        }
    }
}
