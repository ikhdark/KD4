use std::borrow::Cow;
use url::Url;

use super::BAD_PATH_URI_PREFIX;
use super::PathConvention;
use super::PathUri;

impl PathUri {
    /// Returns true when this URI is lexically equal to or below `base`.
    ///
    /// Containment is computed using URI authority and path-segment boundaries,
    /// without consulting the host filesystem. Percent-encoded native path
    /// separators fail closed because native path conversion may interpret them
    /// as segment boundaries. Opaque fallback URIs created by
    /// [`Self::from_abs_path`] only contain themselves, except for validated
    /// native hierarchy. UNC share and path components compare exactly; mixed
    /// ordinary/opaque UNC comparisons use the URI's canonical authority.
    pub fn starts_with(&self, base: &Self) -> bool {
        if self == base && self.as_str().starts_with(BAD_PATH_URI_PREFIX) {
            // Validated fallback URIs retain exact identity even without a
            // native interpretation. A payload need not be decoded for this.
            return true;
        }
        let path = self.decode_opaque_path();
        let base_path = base.decode_opaque_path();
        match (path.as_ref(), base_path.as_ref()) {
            (Some(path), Some(base_path)) => {
                if let (Some(path), Some(base)) =
                    (path.posix_drive_components(), base_path.posix_drive_components())
                {
                    return components_start_with(path.map(Some), base.map(Some), |part, prefix| {
                        part == prefix
                    });
                }
                let (Some(path), Some(base)) = (path.unc_components(), base_path.unc_components())
                else {
                    return false;
                };
                components_start_with(path.map(Some), base.map(Some), |part, prefix| part == prefix)
            }
            (Some(path), None) => {
                if let Some(path) = path.posix_drive_components() {
                    return base.ordinary_path_convention() == PathConvention::Posix
                        && components_start_with(
                            path.map(Some),
                            containment_path_segments(&base.0, PathConvention::Posix),
                            |part, prefix| part.as_bytes() == prefix.as_ref(),
                        );
                }
                let (Some(mut path), Some((base_host, base))) =
                    (path.unc_components(), ordinary_unc_components(&base.0))
                else {
                    return false;
                };
                path.next().is_some_and(|host| unc_authority_eq(host, base_host))
                    && components_start_with(path.map(Some), base, utf16_component_eq)
            }
            (None, Some(base_path)) => {
                if let Some(base) = base_path.posix_drive_components() {
                    return self.ordinary_path_convention() == PathConvention::Posix
                        && components_start_with(
                            containment_path_segments(&self.0, PathConvention::Posix),
                            base.map(Some),
                            |part, prefix| part.as_ref() == prefix.as_bytes(),
                        );
                }
                let (Some((host, path)), Some(mut base)) =
                    (ordinary_unc_components(&self.0), base_path.unc_components())
                else {
                    return false;
                };
                base.next().is_some_and(|base_host| unc_authority_eq(base_host, host))
                    && components_start_with(path, base.map(Some), |part, prefix| {
                        utf16_component_eq(prefix, part)
                    })
            }
            (None, None) => self.0.host_str() == base.0.host_str()
                && components_start_with(
                    containment_path_segments(&self.0, self.ordinary_path_convention()),
                    containment_path_segments(&base.0, base.ordinary_path_convention()),
                    |part, prefix| part == prefix,
                ),
        }
    }
}

fn containment_path_segments(
    url: &Url,
    convention: PathConvention,
) -> impl Iterator<Item = Option<Cow<'_, [u8]>>> {
    url.path_segments()
        .into_iter()
        .flatten()
        .filter(|segment| !segment.is_empty())
        .map(move |segment| containment_segment(segment, convention))
}

fn containment_segment(segment: &str, convention: PathConvention) -> Option<Cow<'_, [u8]>> {
    let decoded = urlencoding::decode_binary(segment.as_bytes());
    (!decoded
        .iter()
        .any(|byte| *byte == b'/' || (convention == PathConvention::Windows && *byte == b'\\')))
    .then_some(decoded)
}

fn components_start_with<P, B>(
    mut path: impl Iterator<Item = Option<P>>,
    base: impl Iterator<Item = Option<B>>,
    mut same: impl FnMut(P, B) -> bool,
) -> bool {
    for prefix in base {
        let (Some(part), Some(prefix)) = (path.next().flatten(), prefix) else {
            return false;
        };
        if !same(part, prefix) {
            return false;
        }
    }
    // A matching prefix is not sufficient: a separator hidden in any
    // remaining URI component must still reject containment.
    path.all(|part| part.is_some())
}

fn ordinary_unc_components(
    url: &Url,
) -> Option<(&str, impl Iterator<Item = Option<Cow<'_, str>>>)> {
    let host = url.host_str()?;
    let mut segments = url.path_segments()?;
    let share = segments.next().filter(|part| !part.is_empty())?;
    let components = std::iter::once(share)
        .chain(segments.filter(|part| !part.is_empty()))
        .map(|part| match containment_segment(part, PathConvention::Windows)? {
            Cow::Borrowed(bytes) => std::str::from_utf8(bytes).ok().map(Cow::Borrowed),
            Cow::Owned(bytes) => String::from_utf8(bytes).ok().map(Cow::Owned),
        });
    Some((host, components))
}

fn unc_authority_eq(wide: &[u16], authority: &str) -> bool {
    if wide.iter().copied().eq(authority.encode_utf16()) {
        return true;
    }
    // Use the same canonical authority as the ordinary URI producer, without
    // changing the exact spelling used for opaque-to-opaque comparisons.
    String::from_utf16(wide)
        .ok()
        .and_then(|host| url::Host::parse(&host).ok())
        .is_some_and(|host| match host {
            url::Host::Domain(host) => host == authority,
            host => host.to_string() == authority,
        })
}

fn utf16_component_eq(wide: &[u16], utf8: Cow<'_, str>) -> bool {
    wide.iter().copied().eq(utf8.encode_utf16())
}
